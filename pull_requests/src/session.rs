//! In-memory PR review session caching, refresh, and draft batching.
//! Rust port of `pull_requests_san/session.py`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;

use crate::auth::normalize_owner;
use crate::client::{default_pr_list_limit, validate_comment_line_args, ClientError, CommitFilesEntry, GitHubClient};
use crate::models::{PullRequestDetail, PullRequestFileDiff, PullRequestSummary};

#[derive(Debug, Clone)]
pub enum SessionError {
    Api(ClientError),
    NotFound(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Api(e) => write!(f, "{}", e),
            SessionError::NotFound(m) => write!(f, "{}", m),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<ClientError> for SessionError {
    fn from(e: ClientError) -> Self {
        SessionError::Api(e)
    }
}

pub type SessionResult<T> = Result<T, SessionError>;

fn invalid(msg: String) -> SessionError {
    SessionError::Api(ClientError::Invalid(msg))
}

type PrKey = (String, String, i64);
type ListKey = (String, String, String, i64);
type CommitKey = (String, String, i64, String);

struct SessionInner {
    pr_list_cache: HashMap<ListKey, Vec<PullRequestSummary>>,
    pr_detail_cache: HashMap<PrKey, PullRequestDetail>,
    commit_cache: HashMap<CommitKey, CommitFilesEntry>,
    pending_drafts: HashMap<PrKey, Vec<Value>>,
    next_draft_id: i64,
    drafts_file: Option<PathBuf>,
}

fn is_one_pending_review_422(status: i64, message: &str) -> bool {
    status == 422 && message.to_ascii_lowercase().contains("only have one pending review")
}

fn default_drafts_file() -> Option<PathBuf> {
    #[cfg(test)]
    {
        return None;
    }
    #[cfg(not(test))]
    {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
        base.map(|b| b.join("diff_san").join("pr_pending_drafts.json"))
    }
}

fn parse_pr_key_str(s: &str) -> Option<PrKey> {
    let (owner_repo, num_s) = s.rsplit_once('#')?;
    let (owner, repo) = owner_repo.split_once('/')?;
    let number = num_s.parse::<i64>().ok()?;
    Some((owner.to_string(), repo.to_string(), number))
}

fn load_drafts_from_disk(path: &PathBuf) -> (HashMap<PrKey, Vec<Value>>, i64) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (HashMap::new(), 1);
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return (HashMap::new(), 1);
    };
    let mut map: HashMap<PrKey, Vec<Value>> = HashMap::new();
    let mut max_id = 0i64;
    if let Some(obj) = v.get("drafts").and_then(|x| x.as_object()) {
        for (k_str, arr_val) in obj {
            let Some(k) = parse_pr_key_str(k_str) else { continue };
            let Some(arr) = arr_val.as_array() else { continue };
            if arr.is_empty() {
                continue;
            }
            for item in arr {
                if let Some(did) = item.get("draft_id").and_then(|x| x.as_str()) {
                    if let Some(num) = did.strip_prefix("draft_").and_then(|s| s.parse::<i64>().ok()) {
                        max_id = max_id.max(num);
                    }
                }
            }
            map.insert(k, arr.clone());
        }
    }
    let next_id = v
        .get("next_draft_id")
        .and_then(|x| x.as_i64())
        .unwrap_or(1)
        .max(max_id + 1);
    (map, next_id)
}

fn save_drafts_to_disk_locked(inner: &SessionInner) {
    let Some(path) = &inner.drafts_file else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut drafts_obj = serde_json::Map::new();
    for ((owner, repo, number), list) in &inner.pending_drafts {
        if list.is_empty() {
            continue;
        }
        drafts_obj.insert(format!("{}/{}#{}", owner, repo, number), Value::Array(list.clone()));
    }
    let payload = json!({
        "next_draft_id": inner.next_draft_id,
        "drafts": drafts_obj,
    });
    let tmp = path.with_extension("json.tmp");
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

pub struct PRReviewSession {
    pub client: Arc<GitHubClient>,
    pub default_owner: String,
    inner: Mutex<SessionInner>,
    pr_locks_guard: Mutex<()>,
    pr_locks: Mutex<HashMap<PrKey, Arc<AsyncMutex<()>>>>,
}

impl PRReviewSession {
    pub fn new(client: Arc<GitHubClient>, default_owner: &str) -> Self {
        Self::with_drafts_file(client, default_owner, default_drafts_file())
    }

    pub fn with_drafts_file(client: Arc<GitHubClient>, default_owner: &str, drafts_file: Option<PathBuf>) -> Self {
        let (pending_drafts, next_draft_id) = drafts_file
            .as_ref()
            .map(load_drafts_from_disk)
            .unwrap_or_else(|| (HashMap::new(), 1));
        PRReviewSession {
            client,
            default_owner: normalize_owner(default_owner),
            inner: Mutex::new(SessionInner {
                pr_list_cache: HashMap::new(),
                pr_detail_cache: HashMap::new(),
                commit_cache: HashMap::new(),
                pending_drafts,
                next_draft_id,
                drafts_file,
            }),
            pr_locks_guard: Mutex::new(()),
            pr_locks: Mutex::new(HashMap::new()),
        }
    }

    fn pr_lock(&self, key: &PrKey) -> Arc<AsyncMutex<()>> {
        let _g = self.pr_locks_guard.lock().unwrap();
        let mut locks = self.pr_locks.lock().unwrap();
        locks.entry(key.clone()).or_insert_with(|| Arc::new(AsyncMutex::new(()))).clone()
    }

    pub async fn list_prs(
        &self,
        owner: Option<&str>,
        state: &str,
        repo: &str,
        refresh: bool,
        limit: Option<i64>,
    ) -> SessionResult<Vec<PullRequestSummary>> {
        let norm_owner = normalize_owner(owner.unwrap_or(&self.default_owner));
        let norm_state = {
            let s = state.trim().to_lowercase();
            if s.is_empty() { "pend_comm".to_string() } else { s }
        };
        let norm_repo = repo.trim().trim_matches('/').to_string();
        let resolved_limit = limit.unwrap_or_else(|| default_pr_list_limit(&norm_state));
        let key: ListKey = (norm_owner.clone(), norm_state.clone(), norm_repo.clone(), resolved_limit);
        if !refresh {
            let inner = self.inner.lock().unwrap();
            if let Some(cached) = inner.pr_list_cache.get(&key) {
                return Ok(cached.clone());
            }
        }
        let fetched = self
            .client
            .list_org_pull_requests(&norm_owner, &norm_state, if norm_repo.is_empty() { None } else { Some(&norm_repo) }, Some(resolved_limit))
            .await?;
        let mut inner = self.inner.lock().unwrap();
        inner.pr_list_cache.insert(key, fetched.clone());
        Ok(fetched)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_pr(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        refresh: bool,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<PullRequestDetail> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        self.get_pr_locked(owner, repo, number, refresh, char_diff_mode, normalize, ignore_punct)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn get_pr_locked(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        refresh: bool,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<PullRequestDetail> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let norm_clean = {
            let n = normalize.trim().to_lowercase();
            if n.is_empty() { "none".to_string() } else { n }
        };
        let cached_opt = {
            let inner = self.inner.lock().unwrap();
            inner.pr_detail_cache.get(&key).cloned()
        };
        let prev_decision = cached_opt.as_ref().and_then(|c| c.summary.review_decision.clone());
        if refresh || cached_opt.is_none() {
            {
                let mut inner = self.inner.lock().unwrap();
                let stale: Vec<CommitKey> = inner.commit_cache.keys().filter(|k| k.0 == key.0 && k.1 == key.1 && k.2 == key.2).cloned().collect();
                for k in stale {
                    inner.commit_cache.remove(&k);
                }
            }
            let mut detail = self
                .client
                .get_pull_request_detail(owner, repo, number, char_diff_mode, false, &norm_clean, ignore_punct)
                .await?;
            if detail.summary.review_decision.is_none() {
                detail.summary.review_decision = prev_decision.or_else(|| self.lookup_cached_review_decision(owner, repo, number));
            }
            {
                let mut inner = self.inner.lock().unwrap();
                inner.pr_detail_cache.insert(key.clone(), detail.clone());
            }
            self.sync_list_cache_summary(&mut detail.summary);
            // Re-store after potential review_decision backfill from list cache.
            {
                let mut inner = self.inner.lock().unwrap();
                inner.pr_detail_cache.insert(key.clone(), detail.clone());
            }
            Ok(detail)
        } else {
            let mut detail = cached_opt.unwrap();
            if detail.char_diff_mode != char_diff_mode || detail.normalize != norm_clean || detail.ignore_punct != ignore_punct {
                detail.recompute_diff_mode(char_diff_mode, &norm_clean, ignore_punct);
                let mut inner = self.inner.lock().unwrap();
                inner.pr_detail_cache.insert(key.clone(), detail.clone());
            }
            Ok(detail)
        }
    }

    fn sync_list_cache_summary(&self, s: &mut PullRequestSummary) {
        let mut inner = self.inner.lock().unwrap();
        for lst in inner.pr_list_cache.values_mut() {
            for i in 0..lst.len() {
                if lst[i].owner == s.owner && lst[i].repo == s.repo && lst[i].number == s.number {
                    if s.review_decision.is_none() && lst[i].review_decision.is_some() {
                        s.review_decision = lst[i].review_decision.clone();
                    }
                    lst[i] = s.clone();
                }
            }
        }
    }

    fn lookup_cached_review_decision(&self, owner: &str, repo: &str, number: i64) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        for lst in inner.pr_list_cache.values() {
            for item in lst {
                if item.owner == owner && item.repo == repo && item.number == number {
                    return item.review_decision.clone();
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn refresh_all(
        &self,
        owner: Option<&str>,
        state: &str,
        repo: &str,
        active_pr: Option<(&str, &str, i64)>,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
        limit: Option<i64>,
    ) -> SessionResult<(Vec<PullRequestSummary>, Option<PullRequestDetail>)> {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.pr_list_cache.clear();
            inner.pr_detail_cache.clear();
            inner.commit_cache.clear();
        }
        let prs = self.list_prs(owner, state, repo, true, limit).await?;
        let active_detail = match active_pr {
            Some((a_owner, a_repo, a_num)) => {
                Some(
                    self.get_pr(a_owner, a_repo, a_num, true, char_diff_mode, normalize, ignore_punct)
                        .await?,
                )
            }
            None => None,
        };
        Ok((prs, active_detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_changelist(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        sha: &str,
        refresh: bool,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<CommitFilesEntry> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        self.get_changelist_locked(owner, repo, number, sha, refresh, char_diff_mode, normalize, ignore_punct)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn get_changelist_locked(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        sha: &str,
        refresh: bool,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<CommitFilesEntry> {
        let clean_sha = sha.trim().to_string();
        let norm_clean = {
            let n = normalize.trim().to_lowercase();
            if n.is_empty() { "none".to_string() } else { n }
        };
        let detail = self.get_pr_locked(owner, repo, number, false, char_diff_mode, &norm_clean, ignore_punct).await?;
        if clean_sha.is_empty() {
            return Ok(CommitFilesEntry {
                sha: String::new(),
                parent_sha: detail.summary.base_sha.clone(),
                commit: None,
                char_diff_mode: detail.char_diff_mode.clone(),
                normalize: detail.normalize.clone(),
                ignore_punct: detail.ignore_punct,
                files: detail.files.clone(),
            });
        }
        let ck: CommitKey = (owner.to_string(), repo.to_string(), number, clean_sha.clone());
        let cached_opt = {
            let inner = self.inner.lock().unwrap();
            inner.commit_cache.get(&ck).cloned()
        };
        if refresh || cached_opt.is_none() {
            let entry = self
                .client
                .get_commit_files(
                    owner,
                    repo,
                    &clean_sha,
                    &detail.summary.head_repo_full_name,
                    char_diff_mode,
                    false,
                    &norm_clean,
                    ignore_punct,
                )
                .await?;
            let mut inner = self.inner.lock().unwrap();
            inner.commit_cache.insert(ck, entry.clone());
            return Ok(entry);
        }
        let mut entry = cached_opt.unwrap();
        if entry.char_diff_mode != char_diff_mode || entry.normalize != norm_clean || entry.ignore_punct != ignore_punct {
            for f in entry.files.iter_mut() {
                f.recompute_diff_mode(char_diff_mode, &norm_clean, ignore_punct);
            }
            entry.char_diff_mode = char_diff_mode.to_string();
            entry.normalize = norm_clean.clone();
            entry.ignore_punct = ignore_punct;
            let mut inner = self.inner.lock().unwrap();
            inner.commit_cache.insert(ck, entry.clone());
        }
        Ok(entry)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_full_file(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        filename: &str,
        commit_sha: &str,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<PullRequestFileDiff> {
        let clean_sha = commit_sha.trim().to_string();
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        if !clean_sha.is_empty() {
            let mut cl = self
                .get_changelist_locked(owner, repo, number, &clean_sha, false, char_diff_mode, normalize, ignore_punct)
                .await?;
            let detail = self.get_pr_locked(owner, repo, number, false, char_diff_mode, normalize, ignore_punct).await?;
            for idx in 0..cl.files.len() {
                if cl.files[idx].filename == filename {
                    let f = cl.files[idx].clone();
                    let full_f = self
                        .client
                        .get_file_full_diff(
                            owner,
                            repo,
                            &f,
                            &cl.parent_sha,
                            if cl.sha.is_empty() { &clean_sha } else { &cl.sha },
                            &detail.summary.head_repo_full_name,
                            char_diff_mode,
                            normalize,
                            ignore_punct,
                        )
                        .await?;
                    cl.files[idx] = full_f.clone();
                    {
                        let mut inner = self.inner.lock().unwrap();
                        inner
                            .commit_cache
                            .insert((owner.to_string(), repo.to_string(), number, clean_sha.clone()), cl);
                    }
                    return Ok(full_f);
                }
            }
            let short: String = clean_sha.chars().take(7).collect();
            return Err(SessionError::NotFound(format!(
                "File {} not found in changelist {} of {}/{}#{}",
                crate::client::py_repr_str(filename),
                short,
                owner,
                repo,
                number
            )));
        }
        let mut detail = self.get_pr_locked(owner, repo, number, false, char_diff_mode, normalize, ignore_punct).await?;
        for idx in 0..detail.files.len() {
            if detail.files[idx].filename == filename {
                let f = detail.files[idx].clone();
                let full_f = self
                    .client
                    .get_file_full_diff(
                        owner,
                        repo,
                        &f,
                        &detail.summary.base_sha.clone(),
                        &detail.summary.head_sha.clone(),
                        &detail.summary.head_repo_full_name.clone(),
                        char_diff_mode,
                        normalize,
                        ignore_punct,
                    )
                    .await?;
                detail.files[idx] = full_f.clone();
                {
                    let mut inner = self.inner.lock().unwrap();
                    inner.pr_detail_cache.insert(key.clone(), detail);
                }
                return Ok(full_f);
            }
        }
        Err(SessionError::NotFound(format!(
            "File {} not found in {}/{}#{}",
            crate::client::py_repr_str(filename),
            owner,
            repo,
            number
        )))
    }

    pub fn get_drafts(&self, owner: &str, repo: &str, number: i64) -> Vec<Value> {
        let inner = self.inner.lock().unwrap();
        inner.pending_drafts.get(&(owner.to_string(), repo.to_string(), number)).cloned().unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_draft(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        path: &str,
        line: i64,
        side: &str,
        body: &str,
        start_line: Option<i64>,
        start_side: Option<&str>,
    ) -> SessionResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(invalid("Draft comment body cannot be empty".to_string()));
        }
        if path.trim().is_empty() {
            return Err(invalid("Draft file path cannot be empty".to_string()));
        }
        let (line_int, side_norm, start_int, start_side_norm) =
            validate_comment_line_args(line, side, start_line, start_side).map_err(SessionError::Api)?;
        let mut inner = self.inner.lock().unwrap();
        let draft = json!({
            "draft_id": format!("draft_{}", inner.next_draft_id),
            "path": path,
            "line": line_int,
            "side": side_norm,
            "body": text,
            "start_line": start_int,
            "start_side": start_side_norm,
        });
        inner.next_draft_id += 1;
        inner
            .pending_drafts
            .entry((owner.to_string(), repo.to_string(), number))
            .or_default()
            .push(draft.clone());
        save_drafts_to_disk_locked(&inner);
        Ok(draft)
    }

    pub fn delete_draft(&self, owner: &str, repo: &str, number: i64, draft_id: &str) -> bool {
        let key = (owner.to_string(), repo.to_string(), number);
        let mut inner = self.inner.lock().unwrap();
        let Some(drafts) = inner.pending_drafts.get_mut(&key) else { return false };
        let before = drafts.len();
        drafts.retain(|d| d.get("draft_id").and_then(|v| v.as_str()) != Some(draft_id));
        let changed = drafts.len() != before;
        if changed {
            save_drafts_to_disk_locked(&inner);
        }
        changed
    }

    pub fn update_draft(&self, owner: &str, repo: &str, number: i64, draft_id: &str, body: &str) -> SessionResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(invalid("Draft comment body cannot be empty".to_string()));
        }
        let key = (owner.to_string(), repo.to_string(), number);
        let mut inner = self.inner.lock().unwrap();
        let mut updated_draft: Option<Value> = None;
        if let Some(drafts) = inner.pending_drafts.get_mut(&key) {
            for d in drafts.iter_mut() {
                if d.get("draft_id").and_then(|v| v.as_str()) == Some(draft_id) {
                    d.as_object_mut().unwrap().insert("body".to_string(), json!(text));
                    updated_draft = Some(d.clone());
                    break;
                }
            }
        }
        if let Some(d) = updated_draft {
            save_drafts_to_disk_locked(&inner);
            return Ok(d);
        }
        Err(SessionError::NotFound(format!(
            "Draft comment {} not found",
            crate::client::py_repr_str(draft_id)
        )))
    }

    async fn refresh_after_mutation(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<PullRequestDetail> {
        let mut detail = self
            .get_pr_locked(owner, repo, number, true, char_diff_mode, normalize, ignore_punct)
            .await?;
        self.sync_list_cache_summary(&mut detail.summary);
        Ok(detail)
    }

    fn find_review_comment_node_id(&self, key: &PrKey, comment_id: i64) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        let detail = inner.pr_detail_cache.get(key)?;
        for t in &detail.review_threads {
            for c in &t.comments {
                if c.id == comment_id {
                    if let Some(nid) = &c.node_id {
                        return Some(nid.clone());
                    }
                }
            }
        }
        None
    }

    fn find_review_thread_id(&self, key: &PrKey, comment_id: i64) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        let detail = inner.pr_detail_cache.get(key)?;
        for t in &detail.review_threads {
            if t.id.is_empty() || t.id.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if t.comments.iter().any(|c| c.id == comment_id) {
                return Some(t.id.clone());
            }
        }
        None
    }

    fn find_pending_review_node_id(&self, key: &PrKey) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        let detail = inner.pr_detail_cache.get(key)?;
        for r in detail.reviews.iter().rev() {
            let state = r.get("state").and_then(|v| v.as_str()).unwrap_or("");
            if state.eq_ignore_ascii_case("PENDING") {
                if let Some(nid) = r.get("node_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    return Some(nid.to_string());
                }
            }
        }
        None
    }

    fn find_pending_review_id(&self, key: &PrKey) -> Option<i64> {
        let inner = self.inner.lock().unwrap();
        let detail = inner.pr_detail_cache.get(key)?;
        for r in detail.reviews.iter().rev() {
            let state = r.get("state").and_then(|v| v.as_str()).unwrap_or("");
            if state.eq_ignore_ascii_case("PENDING") {
                if let Some(id) = r.get("id").and_then(|v| v.as_i64()).filter(|id| *id > 0) {
                    return Some(id);
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        body: &str,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let created = self.client.create_issue_comment(owner, repo, number, body).await?;
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((created, detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit_inline_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        path: &str,
        line: i64,
        side: &str,
        body: &str,
        start_line: Option<i64>,
        start_side: Option<&str>,
        commit_id: Option<&str>,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let cached_head = {
            let inner = self.inner.lock().unwrap();
            inner.pr_detail_cache.get(&key).map(|d| d.summary.head_sha.clone())
        };
        let effective_commit = commit_id.filter(|s| !s.is_empty()).map(|s| s.to_string()).or(cached_head);
        let created = match self
            .client
            .create_inline_comment(owner, repo, number, path, line, side, body, effective_commit.as_deref(), start_line, start_side)
            .await
        {
            Ok(v) => v,
            Err(ClientError::Api { status: 422, ref message, .. })
                if is_one_pending_review_422(422, message)
                    || self.find_pending_review_node_id(&key).is_some() =>
            {
                let mut pending_node_id = self.find_pending_review_node_id(&key);
                if pending_node_id.is_none() {
                    let _ = self
                        .get_pr_locked(owner, repo, number, true, char_diff_mode, normalize, ignore_punct)
                        .await?;
                    pending_node_id = self.find_pending_review_node_id(&key);
                }
                let Some(rid) = pending_node_id else {
                    return Err(SessionError::Api(ClientError::Api {
                        message: message.clone(),
                        status: 422,
                        details: Value::Null,
                    }));
                };
                self.client
                    .add_review_thread_graphql(&rid, path, line, side, body, start_line, start_side)
                    .await?
            }
            Err(e) => return Err(e.into()),
        };
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((created, detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn reply_to_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        comment_id: i64,
        thread_id: Option<&str>,
        body: &str,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let rest_res = if comment_id > 0 {
            self.client.reply_to_review_comment(owner, repo, number, comment_id, body).await
        } else {
            Err(ClientError::Api {
                message: "GitHub API HTTP 404: Review comment ID missing".to_string(),
                status: 404,
                details: Value::Null,
            })
        };
        let created = match rest_res {
            Ok(v) => v,
            Err(ClientError::Api { status, ref message, .. })
                if status == 404
                    || is_one_pending_review_422(status, message)
                    || (status == 422 && self.find_pending_review_node_id(&key).is_some()) =>
            {
                let effective_tid = thread_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.chars().all(|c| c.is_ascii_digit()))
                    .map(|s| s.to_string())
                    .or_else(|| self.find_review_thread_id(&key, comment_id));
                let Some(tid) = effective_tid else {
                    return Err(SessionError::Api(ClientError::Api {
                        message: message.clone(),
                        status,
                        details: Value::Null,
                    }));
                };
                if let Some(pending_rid) = self.find_pending_review_node_id(&key) {
                    match self.client.reply_to_review_thread_graphql(&tid, body, Some(&pending_rid)).await {
                        Ok(v) => v,
                        Err(ClientError::Api { .. }) if status == 404 => {
                            self.client.reply_to_review_thread_graphql(&tid, body, None).await?
                        }
                        Err(e) => return Err(e.into()),
                    }
                } else {
                    self.client.reply_to_review_thread_graphql(&tid, body, None).await?
                }
            }
            Err(e) => return Err(e.into()),
        };
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((created, detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn edit_review_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        comment_id: i64,
        body: &str,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let updated = match self.client.update_review_comment(owner, repo, comment_id, body).await {
            Ok(v) => v,
            Err(ClientError::Api { status: 404, .. }) => {
                if let Some(nid) = self.find_review_comment_node_id(&key, comment_id) {
                    self.client.update_review_comment_graphql(&nid, body).await?
                } else {
                    return Err(SessionError::Api(ClientError::Api {
                        message: "GitHub API HTTP 404: Review comment not found".to_string(),
                        status: 404,
                        details: Value::Null,
                    }));
                }
            }
            Err(e) => return Err(e.into()),
        };
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((updated, detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn edit_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        comment_id: i64,
        body: &str,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let updated = self.client.update_issue_comment(owner, repo, comment_id, body).await?;
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((updated, detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn delete_review_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        comment_id: i64,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let deleted = match self.client.delete_review_comment(owner, repo, comment_id).await {
            Ok(v) => v,
            Err(ClientError::Api { status: 404, .. }) => {
                if let Some(nid) = self.find_review_comment_node_id(&key, comment_id) {
                    self.client.delete_review_comment_graphql(&nid).await?
                } else {
                    return Err(SessionError::Api(ClientError::Api {
                        message: "GitHub API HTTP 404: Review comment not found".to_string(),
                        status: 404,
                        details: Value::Null,
                    }));
                }
            }
            Err(e) => return Err(e.into()),
        };
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((deleted, detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn delete_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        comment_id: i64,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let deleted = self.client.delete_issue_comment(owner, repo, comment_id).await?;
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((deleted, detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn edit_review_summary(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        review_id: i64,
        body: &str,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let updated = self.client.update_review_summary(owner, repo, number, review_id, body).await?;
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((updated, detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit_review(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        event: &str,
        body: &str,
        include_drafts: bool,
        extra_comments: Option<&[Value]>,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let (drafts, commit_id) = {
            let inner = self.inner.lock().unwrap();
            let drafts = if include_drafts {
                inner.pending_drafts.get(&key).cloned().unwrap_or_default()
            } else {
                Vec::new()
            };
            let commit_id = inner.pr_detail_cache.get(&key).map(|d| d.summary.head_sha.clone());
            (drafts, commit_id)
        };
        let mut combined: Vec<Value> = drafts;
        if let Some(extra) = extra_comments {
            combined.extend(extra.iter().cloned());
        }
        if self.find_pending_review_id(&key).is_none() {
            let has_cache = {
                let inner = self.inner.lock().unwrap();
                inner.pr_detail_cache.contains_key(&key)
            };
            if !has_cache {
                let _ = self
                    .get_pr_locked(owner, repo, number, false, char_diff_mode, normalize, ignore_punct)
                    .await?;
            }
        }
        let created = if combined.is_empty() {
            if let Some(pending_rid) = self.find_pending_review_id(&key) {
                self.client
                    .submit_pending_review(owner, repo, number, pending_rid, event, body)
                    .await?
            } else {
                match self
                    .client
                    .submit_review(owner, repo, number, event, body, Some(&combined), commit_id.as_deref())
                    .await
                {
                    Ok(v) => v,
                    Err(ClientError::Api { status, ref message, .. })
                        if is_one_pending_review_422(status, message) =>
                    {
                        let _ = self
                            .get_pr_locked(owner, repo, number, true, char_diff_mode, normalize, ignore_punct)
                            .await?;
                        if let Some(pending_rid) = self.find_pending_review_id(&key) {
                            self.client
                                .submit_pending_review(owner, repo, number, pending_rid, event, body)
                                .await?
                        } else {
                            return Err(SessionError::Api(ClientError::Api {
                                message: message.clone(),
                                status,
                                details: Value::Null,
                            }));
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        } else if let (Some(pending_rid), Some(pending_node_id)) =
            (self.find_pending_review_id(&key), self.find_pending_review_node_id(&key))
        {
            self.attach_comments_and_submit_pending(
                owner,
                repo,
                number,
                pending_rid,
                &pending_node_id,
                event,
                body,
                &combined,
                include_drafts,
                &key,
            )
            .await?
        } else {
            match self
                .client
                .submit_review(owner, repo, number, event, body, Some(&combined), commit_id.as_deref())
                .await
            {
                Ok(v) => v,
                Err(ClientError::Api { status, ref message, .. })
                    if is_one_pending_review_422(status, message) =>
                {
                    let _ = self
                        .get_pr_locked(owner, repo, number, true, char_diff_mode, normalize, ignore_punct)
                        .await?;
                    if let (Some(pending_rid), Some(pending_node_id)) =
                        (self.find_pending_review_id(&key), self.find_pending_review_node_id(&key))
                    {
                        self.attach_comments_and_submit_pending(
                            owner,
                            repo,
                            number,
                            pending_rid,
                            &pending_node_id,
                            event,
                            body,
                            &combined,
                            include_drafts,
                            &key,
                        )
                        .await?
                    } else {
                        return Err(SessionError::Api(ClientError::Api {
                            message: message.clone(),
                            status,
                            details: Value::Null,
                        }));
                    }
                }
                Err(e) => return Err(e.into()),
            }
        };
        if include_drafts {
            let mut inner = self.inner.lock().unwrap();
            inner.pending_drafts.insert(key.clone(), Vec::new());
            save_drafts_to_disk_locked(&inner);
        }
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((created, detail))
    }

    #[allow(clippy::too_many_arguments)]
    async fn attach_comments_and_submit_pending(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        pending_rid: i64,
        pending_node_id: &str,
        event: &str,
        body: &str,
        combined: &[Value],
        include_drafts: bool,
        key: &PrKey,
    ) -> SessionResult<Value> {
        for c in combined {
            let c_body = c.get("body").and_then(|v| v.as_str()).unwrap_or("").trim();
            if c_body.is_empty() {
                continue;
            }
            let c_path = c.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let c_line = c.get("line").and_then(|v| v.as_i64()).unwrap_or(0);
            let c_side = c.get("side").and_then(|v| v.as_str()).unwrap_or("RIGHT");
            let c_start_line = c.get("start_line").and_then(|v| v.as_i64());
            let c_start_side = c.get("start_side").and_then(|v| v.as_str());
            self.client
                .add_review_thread_graphql(
                    pending_node_id,
                    c_path,
                    c_line,
                    c_side,
                    c_body,
                    c_start_line,
                    c_start_side,
                )
                .await?;
            if include_drafts {
                if let Some(did) = c.get("draft_id").and_then(|v| v.as_str()) {
                    let mut inner = self.inner.lock().unwrap();
                    if let Some(list) = inner.pending_drafts.get_mut(key) {
                        list.retain(|d| d.get("draft_id").and_then(|v| v.as_str()) != Some(did));
                    }
                    save_drafts_to_disk_locked(&inner);
                }
            }
        }
        let submitted = self
            .client
            .submit_pending_review(owner, repo, number, pending_rid, event, body)
            .await?;
        Ok(submitted)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn resolve_thread(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        thread_id: &str,
        resolve: bool,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let updated = self.client.resolve_review_thread(thread_id, resolve).await?;
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((updated, detail))
    }

    fn prune_or_update_list_caches(&self, detail: &PullRequestDetail) {
        let s = &detail.summary;
        let new_state = s.state.to_lowercase();
        let is_merged = detail.merged || s.merged;
        let mut inner = self.inner.lock().unwrap();
        for (cache_key, lst) in inner.pr_list_cache.iter_mut() {
            let list_state = cache_key.1.as_str();
            let should_remove = (list_state == "pend_comm" && !(new_state == "open" || (is_merged && s.unresolved_comment_count > 0)))
                || (list_state == "open" && new_state != "open")
                || (list_state == "closed" && new_state != "closed")
                || (list_state == "merged" && !is_merged);
            if should_remove {
                lst.retain(|p| !(p.owner == s.owner && p.repo == s.repo && p.number == s.number));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn set_pr_state(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        state: &str,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let updated = self.client.update_pull_request_state(owner, repo, number, state).await?;
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        self.prune_or_update_list_caches(&detail);
        Ok((updated, detail))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn merge_pr(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        merge_method: &str,
        commit_title: &str,
        commit_message: &str,
        sha: Option<&str>,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let head_sha = sha
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| {
                let inner = self.inner.lock().unwrap();
                inner.pr_detail_cache.get(&key).map(|d| d.summary.head_sha.clone())
            });
        let merged = self
            .client
            .merge_pull_request(owner, repo, number, merge_method, commit_title, commit_message, head_sha.as_deref())
            .await?;
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        self.prune_or_update_list_caches(&detail);
        Ok((merged, detail))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{Transport, TransportFuture, TransportRequest, TransportResponse};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct SessionMockTransport {
        issue_comments: Mutex<Vec<Value>>,
        review_body: Mutex<String>,
        thread_replies: Mutex<Vec<Value>>,
        pending_review_present: AtomicBool,
        fail_rest_patch_404: AtomicBool,
        fail_rest_reply_404: AtomicBool,
        fail_rest_reply_422_pending: AtomicBool,
        slow_issue_comment: AtomicBool,
        entered_slow_save: Option<Arc<tokio::sync::Notify>>,
        graphql_calls: Mutex<Vec<String>>,
    }

    impl SessionMockTransport {
        fn new() -> Self {
            Self {
                issue_comments: Mutex::new(Vec::new()),
                review_body: Mutex::new("initial review note".to_string()),
                thread_replies: Mutex::new(Vec::new()),
                pending_review_present: AtomicBool::new(false),
                fail_rest_patch_404: AtomicBool::new(false),
                fail_rest_reply_404: AtomicBool::new(false),
                fail_rest_reply_422_pending: AtomicBool::new(false),
                slow_issue_comment: AtomicBool::new(false),
                entered_slow_save: None,
                graphql_calls: Mutex::new(Vec::new()),
            }
        }
        fn resp(status: u16, v: Value) -> TransportResponse {
            TransportResponse {
                status,
                text: if status == 204 { String::new() } else { v.to_string() },
                headers: Vec::new(),
            }
        }
    }

    impl Transport for SessionMockTransport {
        fn execute<'a>(&'a self, req: TransportRequest) -> TransportFuture<'a> {
            Box::pin(async move {
                let url = req.url.as_str();
                let method = req.method.as_str();
                if method == "POST" && url.ends_with("/issues/1/comments") {
                    if self.slow_issue_comment.load(Ordering::SeqCst) {
                        if let Some(n) = &self.entered_slow_save {
                            n.notify_one();
                        }
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    }
                    let body = req.body.as_ref().and_then(|b| b.get("body")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let mut list = self.issue_comments.lock().unwrap();
                    let item = json!({
                        "id": 500 + list.len() as i64,
                        "user": {"login": "vvasuki"},
                        "body": body,
                        "created_at": "2026-12-15T00:00:00Z",
                        "updated_at": "2026-12-15T00:00:00Z",
                        "html_url": "https://github.com/o/r/pull/1#issuecomment-500"
                    });
                    list.push(item.clone());
                    return Ok(Self::resp(201, item));
                }
                if method == "POST" && url.ends_with("/pulls/1/reviews") {
                    if self.pending_review_present.load(Ordering::SeqCst) {
                        return Ok(Self::resp(422, json!({"message": "Validation Failed", "errors": [{"message": "User can only have one pending review per pull request"}]})));
                    }
                    return Ok(Self::resp(200, json!({"id": 78, "state": "COMMENTED"})));
                }
                if method == "POST" && url.ends_with("/pulls/1/comments") {
                    if self.pending_review_present.load(Ordering::SeqCst) {
                        return Ok(Self::resp(422, json!({"message": "Validation Failed", "errors": [{"message": "user_id can only have one pending review per pull request"}]})));
                    }
                    return Ok(Self::resp(201, json!({"id": 920, "body": "inline"})));
                }
                if method == "POST" && url.ends_with("/reviews/77/events") {
                    self.pending_review_present.store(false, Ordering::SeqCst);
                    return Ok(Self::resp(200, json!({"id": 77, "state": "COMMENTED"})));
                }
                if method == "POST" && url.contains("/replies") {
                    if self.fail_rest_reply_404.load(Ordering::SeqCst) {
                        return Ok(Self::resp(404, json!({"message": "Not Found"})));
                    }
                    if self.fail_rest_reply_422_pending.load(Ordering::SeqCst) {
                        return Ok(Self::resp(422, json!({"message": "Validation Failed", "errors": [{"code": "custom", "field": "user_id", "message": "user_id can only have one pending review per pull request", "resource": "PullRequestReview"}]})));
                    }
                    let body = req.body.as_ref().and_then(|b| b.get("body")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let mut replies = self.thread_replies.lock().unwrap();
                    let item = json!({"id": 910 + replies.len() as i64, "databaseId": 910 + replies.len() as i64, "body": body, "createdAt": "2026-12-16T00:00:00Z", "updatedAt": "", "url": "", "author": {"login": "vvasuki"}, "replyTo": {"databaseId": 901}});
                    replies.push(item.clone());
                    return Ok(Self::resp(201, item));
                }
                if method == "PATCH" && url.contains("/pulls/comments/") {
                    if self.fail_rest_patch_404.load(Ordering::SeqCst) {
                        return Ok(Self::resp(404, json!({"message": "Not Found"})));
                    }
                    let body = req.body.as_ref().and_then(|b| b.get("body")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    *self.review_body.lock().unwrap() = body.clone();
                    return Ok(Self::resp(200, json!({"id": 901, "body": body})));
                }
                if method == "POST" && url.ends_with("/graphql") {
                    let q = req.body.as_ref().and_then(|b| b.get("query")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    self.graphql_calls.lock().unwrap().push(q.clone());
                    if q.contains("updatePullRequestReviewComment") {
                        let body = req.body.as_ref().and_then(|b| b.get("variables")).and_then(|v| v.get("body")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                        *self.review_body.lock().unwrap() = body.clone();
                        return Ok(Self::resp(200, json!({"data": {"updatePullRequestReviewComment": {"pullRequestReviewComment": {"id": "PRRC_901", "databaseId": 901, "body": body, "updatedAt": "2026-12-15T00:01:00Z"}}}})));
                    }
                    if q.contains("addPullRequestReviewThread(") {
                        let input = req.body.as_ref().and_then(|b| b.get("variables")).and_then(|v| v.get("input")).cloned().unwrap_or(json!({}));
                        assert_eq!(input.get("pullRequestReviewId").and_then(|v| v.as_str()), Some("PRR_77"));
                        let body = input.get("body").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let mut replies = self.thread_replies.lock().unwrap();
                        let did = 950 + replies.len() as i64;
                        let item = json!({
                            "id": format!("PRRC_{}", did),
                            "databaseId": did,
                            "body": body,
                            "createdAt": "2026-12-16T00:00:00Z",
                            "updatedAt": "",
                            "url": "",
                            "author": {"login": "vvasuki"},
                            "pullRequestReview": {"databaseId": 77, "state": "PENDING"}
                        });
                        replies.push(item.clone());
                        return Ok(Self::resp(200, json!({"data": {"addPullRequestReviewThread": {"thread": {"id": format!("PRRT_{}", did), "comments": {"nodes": [item]}}}}})));
                    }
                    if q.contains("addPullRequestReviewThreadReply") {
                        let input = req.body.as_ref().and_then(|b| b.get("variables")).and_then(|v| v.get("input")).cloned().unwrap_or(json!({}));
                        let body = input.get("body").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        if self.fail_rest_reply_422_pending.load(Ordering::SeqCst) {
                            assert_eq!(input.get("pullRequestReviewId").and_then(|v| v.as_str()), Some("PRR_77"));
                        }
                        let mut replies = self.thread_replies.lock().unwrap();
                        let nid = format!("PRRC_{}", 910 + replies.len());
                        let did = 910 + replies.len() as i64;
                        let item = json!({"id": nid, "databaseId": did, "body": body, "createdAt": "2026-12-16T00:00:00Z", "updatedAt": "", "url": "", "author": {"login": "vvasuki"}, "replyTo": {"databaseId": 901}, "pullRequestReview": {"databaseId": 77, "state": "PENDING"}});
                        replies.push(item.clone());
                        return Ok(Self::resp(200, json!({"data": {"addPullRequestReviewThreadReply": {"comment": item}}})));
                    }
                    if q.contains("reviewThreads") {
                        let rbody = self.review_body.lock().unwrap().clone();
                        let rev_state = if self.pending_review_present.load(Ordering::SeqCst) { "PENDING" } else { "COMMENTED" };
                        let mut comments = vec![json!({"id": "PRRC_901", "databaseId": 901, "body": rbody, "createdAt": "2026-12-15T00:00:00Z", "updatedAt": "", "url": "", "author": {"login": "vvasuki"}, "replyTo": null, "pullRequestReview": {"databaseId": 77, "state": rev_state}})];
                        for mut rep in self.thread_replies.lock().unwrap().iter().cloned() {
                            if let Some(prr) = rep.get_mut("pullRequestReview").and_then(|v| v.as_object_mut()) {
                                if prr.get("databaseId").and_then(|v| v.as_i64()) == Some(77) {
                                    prr.insert("state".to_string(), json!(rev_state));
                                }
                            }
                            comments.push(rep);
                        }
                        let reviews = if self.pending_review_present.load(Ordering::SeqCst) {
                            json!([{"id": "PRR_77", "databaseId": 77, "state": "PENDING", "body": "", "submittedAt": "", "url": "", "author": {"login": "vvasuki"}}])
                        } else {
                            json!([])
                        };
                        return Ok(Self::resp(200, json!({"data": {"repository": {"pullRequest": {
                            "merged": false, "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "reviewDecision": null,
                            "reviews": {"nodes": reviews},
                            "reviewThreads": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [
                                {
                                    "id": "PRRT_1", "isResolved": false, "isOutdated": false, "path": "a.md", "line": 1, "originalLine": 1, "diffSide": "RIGHT",
                                    "comments": {"nodes": comments}
                                }
                            ]}
                        }}}})));
                    }
                    return Ok(Self::resp(200, json!({"data": {}})));
                }
                if method == "GET" && url.ends_with("/pulls/1") {
                    return Ok(Self::resp(200, json!({
                        "number": 1, "title": "PR 1", "html_url": "https://github.com/o/r/pull/1",
                        "state": "open", "draft": false, "user": {"login": "vvasuki"},
                        "created_at": "2026-12-15T00:00:00Z", "updated_at": "2026-12-15T00:00:00Z", "body": "",
                        "base": {"ref": "main", "sha": "base1"}, "head": {"ref": "feat", "sha": "head1", "repo": {"full_name": "o/r"}},
                        "additions": 1, "deletions": 0, "changed_files": 1, "commits": 0, "mergeable": true, "mergeable_state": "clean"
                    })));
                }
                if method == "GET" && url.ends_with("/pulls/1/files") {
                    return Ok(Self::resp(200, json!([
                        {"filename": "a.md", "status": "modified", "additions": 1, "deletions": 0, "changes": 1, "patch": "@@ -1,1 +1,1 @@\n-old\n+new"}
                    ])));
                }
                if method == "GET" && url.ends_with("/issues/1/comments") {
                    let list = self.issue_comments.lock().unwrap().clone();
                    return Ok(Self::resp(200, Value::Array(list)));
                }
                if method == "GET" && url.ends_with("/pulls/1/commits") {
                    return Ok(Self::resp(200, json!([])));
                }
                Ok(Self::resp(200, json!({})))
            })
        }
    }

    #[tokio::test]
    async fn mutations_do_not_deadlock_and_refresh_cache() {
        let tr = Arc::new(SessionMockTransport::new());
        let client = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr));
        let session = PRReviewSession::new(client, "o");

        let (_created, detail) = tokio::time::timeout(
            Duration::from_secs(2),
            session.submit_issue_comment("o", "r", 1, "hello from pr 1", "word", "none", false),
        )
        .await
        .expect("submit_issue_comment timed out (deadlock)")
        .unwrap();
        assert_eq!(detail.issue_comments.len(), 1);
        assert_eq!(detail.issue_comments[0].body, "hello from pr 1");

        let (_updated, edited) = tokio::time::timeout(
            Duration::from_secs(2),
            session.edit_review_comment("o", "r", 1, 901, "edited inline", "word", "none", false),
        )
        .await
        .expect("edit_review_comment timed out (deadlock)")
        .unwrap();
        assert_eq!(edited.review_threads[0].comments[0].body, "edited inline");
    }

    #[tokio::test]
    async fn concurrent_get_pr_waits_for_inflight_save_and_returns_saved_comment() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let mut mock = SessionMockTransport::new();
        mock.slow_issue_comment = AtomicBool::new(true);
        mock.entered_slow_save = Some(notify.clone());
        let tr = Arc::new(mock);
        let client = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr));
        let session = Arc::new(PRReviewSession::new(client, "o"));

        // Prime PR 1 cache before saving (as happens when viewing PR 1 in UI).
        let initial = session.get_pr("o", "r", 1, false, "word", "none", false).await.unwrap();
        assert!(initial.issue_comments.is_empty());

        let s_save = session.clone();
        let save_task = tokio::spawn(async move {
            s_save
                .submit_issue_comment("o", "r", 1, "typed before switching", "word", "none", false)
                .await
                .unwrap()
        });

        notify.notified().await;
        // User switched away and back to PR 1 (refresh=false) while saving was in progress:
        let reloaded = tokio::time::timeout(
            Duration::from_secs(2),
            session.get_pr("o", "r", 1, false, "word", "none", false),
        )
        .await
        .expect("get_pr timed out")
        .unwrap();
        assert_eq!(reloaded.issue_comments.len(), 1);
        assert_eq!(reloaded.issue_comments[0].body, "typed before switching");
        save_task.await.unwrap();
    }

    #[tokio::test]
    async fn edit_pending_review_comment_falls_back_to_graphql_on_404() {
        let mock = SessionMockTransport::new();
        mock.fail_rest_patch_404.store(true, Ordering::SeqCst);
        let tr = Arc::new(mock);
        let client = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr.clone()));
        let session = PRReviewSession::new(client, "o");

        let primed = session.get_pr("o", "r", 1, false, "word", "none", false).await.unwrap();
        assert_eq!(primed.review_threads[0].comments[0].node_id.as_deref(), Some("PRRC_901"));

        let (_upd, detail) = session
            .edit_review_comment("o", "r", 1, 901, "updated pending draft", "word", "none", false)
            .await
            .unwrap();
        assert_eq!(detail.review_threads[0].comments[0].body, "updated pending draft");
        assert!(tr.graphql_calls.lock().unwrap().iter().any(|q| q.contains("updatePullRequestReviewComment")));
    }

    #[tokio::test]
    async fn reply_to_pending_review_comment_falls_back_to_graphql_on_404() {
        let mock = SessionMockTransport::new();
        mock.fail_rest_reply_404.store(true, Ordering::SeqCst);
        mock.pending_review_present.store(true, Ordering::SeqCst);
        let tr = Arc::new(mock);
        let client = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr.clone()));
        let session = PRReviewSession::new(client, "o");

        let _ = session.get_pr("o", "r", 1, false, "word", "none", false).await.unwrap();
        let (_created, detail) = session
            .reply_to_comment("o", "r", 1, 901, Some("PRRT_1"), "pending reply", "word", "none", false)
            .await
            .unwrap();
        assert_eq!(detail.review_threads[0].comments.len(), 2);
        assert_eq!(detail.review_threads[0].comments[1].body, "pending reply");
        assert!(tr.graphql_calls.lock().unwrap().iter().any(|q| q.contains("addPullRequestReviewThreadReply")));
    }

    #[tokio::test]
    async fn reply_to_submitted_thread_with_existing_pending_review_falls_back_on_422() {
        let mock = SessionMockTransport::new();
        mock.fail_rest_reply_422_pending.store(true, Ordering::SeqCst);
        mock.pending_review_present.store(true, Ordering::SeqCst);
        let tr = Arc::new(mock);
        let client = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr.clone()));
        let session = PRReviewSession::new(client, "o");

        let _ = session.get_pr("o", "r", 1, false, "word", "none", false).await.unwrap();
        let (created, detail) = session
            .reply_to_comment("o", "r", 1, 901, Some("PRRT_1"), "reply attached to pending review", "word", "none", false)
            .await
            .unwrap();
        assert_eq!(created.get("is_pending").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(detail.review_threads[0].comments.len(), 2);
        assert_eq!(detail.review_threads[0].comments[1].body, "reply attached to pending review");
        assert!(tr.graphql_calls.lock().unwrap().iter().any(|q| q.contains("addPullRequestReviewThreadReply")));
    }

    #[tokio::test]
    async fn github_pending_review_counts_and_submit_pending_review() {
        let mock = SessionMockTransport::new();
        mock.pending_review_present.store(true, Ordering::SeqCst);
        let tr = Arc::new(mock);
        let client = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr));
        let session = PRReviewSession::new(client, "o");

        let detail = session.get_pr("o", "r", 1, false, "word", "none", false).await.unwrap();
        assert!(detail.review_threads[0].is_pending);
        assert!(detail.review_threads[0].comments[0].is_pending);
        assert_eq!(detail.summary.github_pending_comment_count, 1);

        let (_sub, after) = session
            .submit_review("o", "r", 1, "COMMENT", "", true, None, "word", "none", false)
            .await
            .unwrap();
        assert!(!after.review_threads[0].is_pending);
        assert_eq!(after.summary.github_pending_comment_count, 0);
    }

    #[test]
    fn draft_add_update_and_delete_roundtrip() {
        let tr = Arc::new(SessionMockTransport::new());
        let client = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr));
        let session = PRReviewSession::new(client, "o");
        let added = session.add_draft("o", "r", 1, "a.md", 1, "RIGHT", "first draft", None, None).unwrap();
        let did = added.get("draft_id").and_then(|v| v.as_str()).unwrap().to_string();
        let updated = session.update_draft("o", "r", 1, &did, "edited draft").unwrap();
        assert_eq!(updated.get("body").and_then(|v| v.as_str()), Some("edited draft"));
        assert_eq!(session.get_drafts("o", "r", 1)[0].get("body").and_then(|v| v.as_str()), Some("edited draft"));
        assert!(session.delete_draft("o", "r", 1, &did));
        assert!(session.get_drafts("o", "r", 1).is_empty());
    }

    #[tokio::test]
    async fn submit_inline_comment_falls_back_to_pending_review_graphql_on_422() {
        let tr = Arc::new(SessionMockTransport::new());
        tr.pending_review_present.store(true, Ordering::SeqCst);
        let client = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr.clone()));
        let session = PRReviewSession::new(client, "o");
        let (created, _detail) = session
            .submit_inline_comment("o", "r", 1, "a.md", 1, "RIGHT", "inline while pending", None, None, None, "word", "none", false)
            .await
            .unwrap();
        assert_eq!(created.get("is_pending").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(created.get("body").and_then(|v| v.as_str()), Some("inline while pending"));
        let calls = tr.graphql_calls.lock().unwrap();
        assert!(calls.iter().any(|q| q.contains("addPullRequestReviewThread(")));
    }

    #[tokio::test]
    async fn submit_review_with_local_drafts_attaches_to_existing_pending_review_and_submits() {
        let tr = Arc::new(SessionMockTransport::new());
        tr.pending_review_present.store(true, Ordering::SeqCst);
        let client = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr.clone()));
        let session = PRReviewSession::new(client, "o");
        session.add_draft("o", "r", 1, "a.md", 1, "RIGHT", "queued draft", None, None).unwrap();
        let (submitted, after) = session
            .submit_review("o", "r", 1, "COMMENT", "summary", true, None, "word", "none", false)
            .await
            .unwrap();
        assert_eq!(submitted.get("state").and_then(|v| v.as_str()), Some("COMMENTED"));
        assert_eq!(after.summary.github_pending_comment_count, 0);
        assert!(session.get_drafts("o", "r", 1).is_empty());
        let calls = tr.graphql_calls.lock().unwrap();
        assert!(calls.iter().any(|q| q.contains("addPullRequestReviewThread(")));
    }

    #[test]
    fn drafts_persist_to_disk_across_sessions() {
        let tmp = std::env::temp_dir().join(format!("diff_san_drafts_test_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let tr = Arc::new(SessionMockTransport::new());
        let client1 = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr.clone()));
        let s1 = PRReviewSession::with_drafts_file(client1, "o", Some(tmp.clone()));
        let added = s1.add_draft("o", "r", 517, "a.md", 42, "RIGHT", "persisted draft", None, None).unwrap();
        let did = added.get("draft_id").and_then(|v| v.as_str()).unwrap().to_string();

        let client2 = Arc::new(GitHubClient::with_transport(Some("tok".to_string()), tr));
        let s2 = PRReviewSession::with_drafts_file(client2, "o", Some(tmp.clone()));
        let loaded = s2.get_drafts("o", "r", 517);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].get("draft_id").and_then(|v| v.as_str()), Some(did.as_str()));
        assert_eq!(loaded[0].get("body").and_then(|v| v.as_str()), Some("persisted draft"));
        let added2 = s2.add_draft("o", "r", 517, "a.md", 43, "RIGHT", "second", None, None).unwrap();
        assert_ne!(added2.get("draft_id").and_then(|v| v.as_str()), Some(did.as_str()));
        let _ = std::fs::remove_file(&tmp);
    }
}
