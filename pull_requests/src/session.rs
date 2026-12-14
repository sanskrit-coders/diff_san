//! In-memory PR review session caching, refresh, and draft batching.
//! Rust port of `pull_requests_san/session.py`.

use std::collections::HashMap;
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
        PRReviewSession {
            client,
            default_owner: normalize_owner(default_owner),
            inner: Mutex::new(SessionInner {
                pr_list_cache: HashMap::new(),
                pr_detail_cache: HashMap::new(),
                commit_cache: HashMap::new(),
                pending_drafts: HashMap::new(),
                next_draft_id: 1,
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
        let norm_clean = {
            let n = normalize.trim().to_lowercase();
            if n.is_empty() { "none".to_string() } else { n }
        };
        if !refresh {
            let inner = self.inner.lock().unwrap();
            if let Some(cached) = inner.pr_detail_cache.get(&key) {
                if cached.char_diff_mode == char_diff_mode && cached.normalize == norm_clean && cached.ignore_punct == ignore_punct {
                    return Ok(cached.clone());
                }
            }
        }
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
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
        let clean_sha = sha.trim().to_string();
        let norm_clean = {
            let n = normalize.trim().to_lowercase();
            if n.is_empty() { "none".to_string() } else { n }
        };
        let detail = self.get_pr(owner, repo, number, false, char_diff_mode, &norm_clean, ignore_punct).await?;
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
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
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
                .get_changelist(owner, repo, number, &clean_sha, false, char_diff_mode, normalize, ignore_punct)
                .await?;
            let detail = self.get_pr(owner, repo, number, false, char_diff_mode, normalize, ignore_punct).await?;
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
        let mut detail = self.get_pr(owner, repo, number, false, char_diff_mode, normalize, ignore_punct).await?;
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
        Ok(draft)
    }

    pub fn delete_draft(&self, owner: &str, repo: &str, number: i64, draft_id: &str) -> bool {
        let key = (owner.to_string(), repo.to_string(), number);
        let mut inner = self.inner.lock().unwrap();
        let Some(drafts) = inner.pending_drafts.get_mut(&key) else { return false };
        let before = drafts.len();
        drafts.retain(|d| d.get("draft_id").and_then(|v| v.as_str()) != Some(draft_id));
        drafts.len() != before
    }

    pub fn update_draft(&self, owner: &str, repo: &str, number: i64, draft_id: &str, body: &str) -> SessionResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(invalid("Draft comment body cannot be empty".to_string()));
        }
        let key = (owner.to_string(), repo.to_string(), number);
        let mut inner = self.inner.lock().unwrap();
        if let Some(drafts) = inner.pending_drafts.get_mut(&key) {
            for d in drafts.iter_mut() {
                if d.get("draft_id").and_then(|v| v.as_str()) == Some(draft_id) {
                    d.as_object_mut().unwrap().insert("body".to_string(), json!(text));
                    return Ok(d.clone());
                }
            }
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
        let mut detail = self.get_pr(owner, repo, number, true, char_diff_mode, normalize, ignore_punct).await?;
        self.sync_list_cache_summary(&mut detail.summary);
        Ok(detail)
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
        let created = self
            .client
            .create_inline_comment(owner, repo, number, path, line, side, body, effective_commit.as_deref(), start_line, start_side)
            .await?;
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
        body: &str,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> SessionResult<(Value, PullRequestDetail)> {
        let key: PrKey = (owner.to_string(), repo.to_string(), number);
        let lock = self.pr_lock(&key);
        let _guard = lock.lock().await;
        let created = self.client.reply_to_review_comment(owner, repo, number, comment_id, body).await?;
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
        let updated = self.client.update_review_comment(owner, repo, comment_id, body).await?;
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
        let deleted = self.client.delete_review_comment(owner, repo, comment_id).await?;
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
        let created = self
            .client
            .submit_review(owner, repo, number, event, body, Some(&combined), commit_id.as_deref())
            .await?;
        if include_drafts {
            let mut inner = self.inner.lock().unwrap();
            inner.pending_drafts.insert(key.clone(), Vec::new());
        }
        let detail = self.refresh_after_mutation(owner, repo, number, char_diff_mode, normalize, ignore_punct).await?;
        Ok((created, detail))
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
