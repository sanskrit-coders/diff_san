//! GitHub REST + GraphQL client. Rust port of `pull_requests_san/client.py`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use base64::Engine;
use diff_san_shared::diff::{
    build_full_file_hunk, build_unified_patch_from_texts, extract_three_way_conflicts,
    parse_full_diff_by_file, parse_patch_hunks, VALID_DIFF_MODES, VALID_NORMALIZATIONS,
};
use serde_json::{json, Value};

use crate::auth::{normalize_owner, resolve_github_token, DEFAULT_OWNER};
use crate::models::{
    count_unresolved_comments_in_threads, PullRequestCommit, PullRequestDetail, PullRequestFileDiff,
    PullRequestSummary, ReviewComment, ReviewThread,
};
use crate::transport::{Transport, TransportRequest, TransportResponse};

pub const DEFAULT_API_BASE: &str = "https://api.github.com";
pub const DEFAULT_LOCAL_ORG_DIR: &str = "~/gitland/vishvAsa";
pub const VALID_REVIEW_EVENTS: [&str; 3] = ["COMMENT", "APPROVE", "REQUEST_CHANGES"];
pub const VALID_MERGE_METHODS: [&str; 3] = ["merge", "squash", "rebase"];
pub const DEFAULT_OPEN_PR_LIMIT: i64 = 100;
pub const DEFAULT_PAST_PR_LIMIT: i64 = 10;
pub const RECENT_MERGED_LOOKBACK_DAYS: i64 = 14;

pub fn default_pr_list_limit(state: &str) -> i64 {
    let lowered = state.trim().to_lowercase();
    let s: &str = if lowered.is_empty() { "pend_comm" } else { &lowered };
    if s == "open" || s == "pend_comm" {
        DEFAULT_OPEN_PR_LIMIT
    } else {
        DEFAULT_PAST_PR_LIMIT
    }
}

#[derive(Debug, Clone)]
pub enum ClientError {
    Api { message: String, status: i64, details: Value },
    Invalid(String),
    Network(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Api { message, .. } => write!(f, "{}", message),
            ClientError::Invalid(m) | ClientError::Network(m) => write!(f, "{}", m),
        }
    }
}

impl std::error::Error for ClientError {}

pub type ClientResult<T> = Result<T, ClientError>;

pub fn py_repr_str(s: &str) -> String {
    let mut out = String::from("'");
    for ch in s.chars() {
        match ch {
            '\'' => out.push_str("\\'"),
            '\\' => out.push_str("\\\\"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

fn percent_encode(s: &str, safe_slash: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || (safe_slash && b == b'/');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn safe_segment(val: &str, label: &str) -> ClientResult<String> {
    let cleaned = val.trim();
    if cleaned.is_empty() || cleaned.contains('/') || cleaned.contains('\\') || cleaned == "." || cleaned == ".." {
        return Err(ClientError::Invalid(format!("Invalid {}: {}", label, py_repr_str(val))));
    }
    Ok(percent_encode(cleaned, false))
}

fn split_repo_full_name(full_name: &str, fallback_owner: &str, fallback_repo: &str) -> (String, String) {
    if !full_name.is_empty() && full_name.contains('/') {
        let (o, r) = full_name.split_once('/').unwrap();
        if !o.is_empty() && !r.is_empty() {
            return (o.to_string(), r.to_string());
        }
    }
    (fallback_owner.to_string(), fallback_repo.to_string())
}

fn resolve_local_repo_file(local_org_dir: Option<&str>, owner: &str, repo: &str, filename: &str) -> Option<String> {
    let org = local_org_dir?;
    let root = diff_san_shared::helpers::canonical_or_lexical(&diff_san_shared::helpers::expand_user_path(org));
    let root_name = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if !owner.eq_ignore_ascii_case(&root_name) && !owner.eq_ignore_ascii_case(DEFAULT_OWNER) {
        return None;
    }
    if repo.is_empty() || repo.contains('/') || repo.contains('\\') || repo == "." || repo == ".." || filename.is_empty() {
        return None;
    }
    if std::path::Path::new(filename).is_absolute() {
        return None;
    }
    let repo_root = diff_san_shared::helpers::canonical_or_lexical(&root.join(repo));
    if !repo_root.starts_with(&root) {
        return None;
    }
    let cand = diff_san_shared::helpers::canonical_or_lexical(&repo_root.join(filename));
    if cand.starts_with(&repo_root) && cand.is_file() {
        return Some(cand.to_string_lossy().to_string());
    }
    None
}

fn jstr(obj: &Value, key: &str) -> String {
    obj.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn jstr_or(obj: &Value, key: &str, default: &str) -> String {
    let s = jstr(obj, key);
    if s.is_empty() { default.to_string() } else { s }
}

fn ji64(obj: &Value, key: &str) -> i64 {
    match obj.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(n.as_f64().map(|f| f as i64).unwrap_or(0)),
        Some(Value::Bool(b)) => {
            if *b { 1 } else { 0 }
        }
        _ => 0,
    }
}

fn jbool(obj: &Value, key: &str) -> bool {
    obj.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn jobj<'a>(obj: &'a Value, key: &str) -> &'a Value {
    match obj.get(key) {
        Some(v @ Value::Object(_)) => v,
        _ => &Value::Null,
    }
}

fn parse_graphql_thread_node(th: &Value) -> ReviewThread {
    let comments: Vec<ReviewComment> = jobj(th, "comments")
        .get("nodes")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|c| c.is_object())
                .map(|c| {
                    let rev_state = jstr(&jobj(c, "pullRequestReview"), "state");
                    ReviewComment {
                        id: ji64(c, "databaseId"),
                        author: jstr_or(&jobj(c, "author"), "login", "ghost"),
                        body: jstr(c, "body"),
                        created_at: jstr(c, "createdAt"),
                        updated_at: jstr(c, "updatedAt"),
                        url: jstr(c, "url"),
                        in_reply_to_id: jobj(c, "replyTo").get("databaseId").and_then(|v| v.as_i64()),
                        is_pending: rev_state.eq_ignore_ascii_case("PENDING"),
                        node_id: c
                            .get("id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string()),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let is_pending = comments.iter().any(|c| c.is_pending);
    ReviewThread {
        id: jstr(th, "id"),
        path: jstr(th, "path"),
        line: th.get("line").and_then(|v| v.as_i64()),
        original_line: th.get("originalLine").and_then(|v| v.as_i64()),
        side: jstr_or(th, "diffSide", "RIGHT").to_uppercase(),
        is_resolved: jbool(th, "isResolved"),
        is_outdated: jbool(th, "isOutdated"),
        is_pending,
        comments,
    }
}

fn parse_gql_mergeable(val: &Value) -> Option<bool> {
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        Value::String(s) => {
            let up = s.trim().to_uppercase();
            if up == "MERGEABLE" {
                Some(true)
            } else if up == "CONFLICTING" {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn normalize_mergeable_state(val: &Value) -> String {
    match val {
        Value::String(s) => s.trim().to_lowercase(),
        _ => String::new(),
    }
}

fn parse_graphql_pr_summary(node: &Value, clean_owner: &str) -> PullRequestSummary {
    let repo_info = jobj(node, "repository").clone();
    let repo_full = jstr(&repo_info, "nameWithOwner");
    let repo_owner = if repo_full.contains('/') {
        repo_full.split('/').next().unwrap_or(clean_owner).to_string()
    } else {
        clean_owner.to_string()
    };
    let repo_name = {
        let n = jstr(&repo_info, "name");
        if !n.is_empty() {
            n
        } else if repo_full.contains('/') {
            repo_full.rsplit('/').next().unwrap_or("").to_string()
        } else {
            String::new()
        }
    };
    let head_repo = {
        let h = jstr(&jobj(node, "headRepository"), "nameWithOwner");
        if h.is_empty() { repo_full.clone() } else { h }
    };
    let state_norm = jstr_or(node, "state", "OPEN").to_lowercase();
    let merged_flag = jbool(node, "merged") || state_norm == "merged";
    let rt_obj = jobj(node, "reviewThreads").clone();
    let unresolved_count = match rt_obj.get("nodes").and_then(|v| v.as_array()) {
        Some(nodes) => nodes
            .iter()
            .filter(|th| th.is_object() && !jbool(th, "isResolved"))
            .map(|th| ji64(&jobj(th, "comments"), "totalCount"))
            .sum(),
        None => ji64(&rt_obj, "totalCount"),
    };
    let repo_full_name = if repo_full.is_empty() {
        format!("{}/{}", repo_owner, repo_name)
    } else {
        repo_full
    };
    let github_pending_comment_count: i64 = jobj(node, "reviews")
        .get("nodes")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|r| r.is_object() && jstr(r, "state").eq_ignore_ascii_case("PENDING"))
                .map(|r| ji64(&jobj(r, "comments"), "totalCount"))
                .sum()
        })
        .unwrap_or(0);
    PullRequestSummary {
        owner: repo_owner,
        repo: repo_name.clone(),
        repo_full_name,
        number: ji64(node, "number"),
        title: jstr(node, "title"),
        url: jstr(node, "url"),
        state: state_norm,
        is_draft: jbool(node, "isDraft"),
        author: jstr_or(&jobj(node, "author"), "login", "ghost"),
        created_at: jstr(node, "createdAt"),
        updated_at: jstr(node, "updatedAt"),
        base_ref: jstr(node, "baseRefName"),
        base_sha: jstr(node, "baseRefOid"),
        head_ref: jstr(node, "headRefName"),
        head_sha: jstr(node, "headRefOid"),
        head_repo_full_name: head_repo,
        additions: ji64(node, "additions"),
        deletions: ji64(node, "deletions"),
        changed_files: ji64(node, "changedFiles"),
        review_decision: node.get("reviewDecision").and_then(|v| v.as_str()).map(|s| s.to_string()),
        merged: merged_flag,
        mergeable: parse_gql_mergeable(node.get("mergeable").unwrap_or(&Value::Null)),
        mergeable_state: normalize_mergeable_state(node.get("mergeStateStatus").unwrap_or(&Value::Null)),
        comment_count: ji64(&jobj(node, "comments"), "totalCount"),
        thread_count: ji64(&rt_obj, "totalCount"),
        unresolved_comment_count: unresolved_count,
        github_pending_comment_count,
    }
}

pub fn validate_comment_line_args(
    line: i64,
    side: &str,
    start_line: Option<i64>,
    start_side: Option<&str>,
) -> Result<(i64, String, Option<i64>, Option<String>), ClientError> {
    if line < 1 {
        return Err(ClientError::Invalid(format!("Line number must be >= 1, got {}", line)));
    }
    let side_norm = {
        let s = if side.trim().is_empty() { "RIGHT" } else { side };
        s.to_uppercase()
    };
    if side_norm != "LEFT" && side_norm != "RIGHT" {
        return Err(ClientError::Invalid(format!(
            "Invalid diff side {}; expected 'LEFT' or 'RIGHT'",
            py_repr_str(side)
        )));
    }
    let Some(start) = start_line else {
        return Ok((line, side_norm, None, None));
    };
    if start < 1 || start >= line {
        return Err(ClientError::Invalid(format!(
            "start_line ({}) must be >= 1 and < line ({})",
            start, line
        )));
    }
    let start_side_norm = {
        let s = match start_side {
            Some(v) if !v.trim().is_empty() => v,
            _ => side_norm.as_str(),
        };
        s.to_uppercase()
    };
    if start_side_norm != "LEFT" && start_side_norm != "RIGHT" {
        return Err(ClientError::Invalid(format!(
            "Invalid start_side {}; expected 'LEFT' or 'RIGHT'",
            py_repr_str(start_side.unwrap_or(""))
        )));
    }
    Ok((line, side_norm, Some(start), Some(start_side_norm)))
}

const PR_SEARCH_GQL: &str = r#"
query($q: String!, $first: Int!, $after: String) {
  search(query: $q, type: ISSUE, first: $first, after: $after) {
    pageInfo { hasNextPage endCursor }
    nodes {
      ... on PullRequest {
        number title url state isDraft merged mergeable mergeStateStatus createdAt updatedAt
        additions deletions changedFiles reviewDecision
        baseRefName baseRefOid headRefName headRefOid
        headRepository { nameWithOwner }
        author { login }
        repository { name nameWithOwner }
        comments { totalCount }
        reviews(last: 20, states: [PENDING]) {
          nodes {
            state
            comments { totalCount }
          }
        }
        reviewThreads(first: 100) {
          totalCount
          nodes {
            isResolved
            comments { totalCount }
          }
        }
      }
    }
  }
}
"#;

const PR_THREADS_GQL: &str = r#"
query($owner: String!, $repo: String!, $number: Int!, $threadsAfter: String) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      merged mergeable mergeStateStatus reviewDecision
      reviews(last: 100) {
        nodes {
          id databaseId state body submittedAt url
          author { login }
        }
      }
      reviewThreads(first: 100, after: $threadsAfter) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id isResolved isOutdated path line originalLine diffSide
          comments(first: 100) {
            nodes {
              id databaseId body createdAt updatedAt url
              author { login }
              replyTo { databaseId }
              pullRequestReview { databaseId state }
            }
          }
        }
      }
    }
  }
}
"#;

#[derive(Debug, Clone)]
pub struct CommitFilesEntry {
    pub sha: String,
    pub parent_sha: String,
    pub commit: Option<PullRequestCommit>,
    pub char_diff_mode: String,
    pub normalize: String,
    pub ignore_punct: bool,
    pub files: Vec<PullRequestFileDiff>,
}

impl CommitFilesEntry {
    pub fn to_value(&self) -> Value {
        json!({
            "sha": self.sha,
            "parent_sha": self.parent_sha,
            "commit": self.commit,
            "char_diff_mode": self.char_diff_mode,
            "normalize": self.normalize,
            "ignore_punct": self.ignore_punct,
            "files": self.files.iter().map(|f| f.to_value()).collect::<Vec<_>>(),
        })
    }
}

pub struct GitHubClient {
    pub token: Option<String>,
    pub api_base: String,
    timeout_secs: u64,
    transport: Arc<dyn Transport>,
    pub local_org_dir: Option<String>,
    auth_user: std::sync::Mutex<Option<Option<Value>>>,
}

impl GitHubClient {
    pub fn new(
        token: Option<&str>,
        api_base: &str,
        timeout_secs: u64,
        transport: Arc<dyn Transport>,
        cred_path: Option<&std::path::Path>,
        local_org_dir: Option<String>,
    ) -> Self {
        GitHubClient {
            token: resolve_github_token(token, cred_path, true),
            api_base: api_base.trim_end_matches('/').to_string(),
            timeout_secs,
            transport,
            local_org_dir,
            auth_user: Mutex::new(None),
        }
    }

    pub fn with_transport(token: Option<String>, transport: Arc<dyn Transport>) -> Self {
        GitHubClient {
            token,
            api_base: DEFAULT_API_BASE.to_string(),
            timeout_secs: 30,
            transport,
            local_org_dir: Some(expand_home(DEFAULT_LOCAL_ORG_DIR)),
            auth_user: Mutex::new(None),
        }
    }

    fn headers(&self, accept: Option<&str>) -> Vec<(String, String)> {
        let mut h = vec![
            ("Accept".to_string(), accept.unwrap_or("application/vnd.github+json").to_string()),
            ("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string()),
            ("User-Agent".to_string(), "pull_requests_san-github-pr-review".to_string()),
        ];
        if let Some(t) = &self.token {
            h.push(("Authorization".to_string(), format!("Bearer {}", t)));
        }
        h
    }

    fn raise_for_response(&self, resp: &TransportResponse) -> Result<(), ClientError> {
        if resp.status < 400 {
            return Ok(());
        }
        let mut msg = format!("GitHub API HTTP {}", resp.status);
        let mut details = Value::Null;
        if let Ok(parsed) = serde_json::from_str::<Value>(&resp.text) {
            details = parsed.clone();
            if let Value::Object(_) = parsed {
                if let Some(m) = parsed.get("message").and_then(|v| v.as_str()) {
                    if !m.is_empty() {
                        msg = format!("{}: {}", msg, m);
                        if let Some(errors) = parsed.get("errors") {
                            if !errors.is_null() {
                                msg = format!("{} ({})", msg, errors);
                            }
                        }
                    }
                }
            }
        } else if !resp.text.is_empty() {
            let snippet: String = resp.text.chars().take(300).collect();
            msg = format!("{}: {}", msg, snippet);
        }
        Err(ClientError::Api { message: msg, status: resp.status as i64, details })
    }

    pub async fn rest_get(
        &self,
        path_or_url: &str,
        params: Vec<(String, String)>,
        accept: Option<&str>,
    ) -> ClientResult<TransportResponse> {
        let url = if path_or_url.starts_with("http") {
            if !path_or_url.starts_with(&format!("{}/", self.api_base)) {
                return Err(ClientError::Api {
                    message: format!("Refusing cross-origin API request to '{}'", path_or_url),
                    status: 400,
                    details: Value::Null,
                });
            }
            path_or_url.to_string()
        } else {
            format!("{}/{}", self.api_base, path_or_url.trim_start_matches('/'))
        };
        let resp = self
            .transport
            .execute(TransportRequest {
                method: "GET".to_string(),
                url,
                headers: self.headers(accept),
                query: params,
                body: None,
            })
            .await
            .map_err(ClientError::Network)?;
        self.raise_for_response(&resp)?;
        Ok(resp)
    }

    pub async fn rest_get_json(
        &self,
        path_or_url: &str,
        params: Vec<(String, String)>,
        accept: Option<&str>,
    ) -> ClientResult<Value> {
        let resp = self.rest_get(path_or_url, params, accept).await?;
        resp.json_value().map_err(ClientError::Invalid)
    }

    pub async fn rest_get_paginated(
        &self,
        path: &str,
        params: Vec<(String, String)>,
        max_pages: usize,
    ) -> ClientResult<Vec<Value>> {
        let mut params = params;
        if !params.iter().any(|(k, _)| k == "per_page") {
            params.push(("per_page".to_string(), "100".to_string()));
        }
        let mut out: Vec<Value> = Vec::new();
        let mut next: Option<String> = None;
        for page in 0..max_pages {
            let (url, q): (String, Vec<(String, String)>) = match &next {
                Some(u) => (u.clone(), Vec::new()),
                None => (path.to_string(), if page == 0 { params.clone() } else { Vec::new() }),
            };
            let resp = self.rest_get(&url, q, None).await?;
            let parsed: Value = resp.json_value().map_err(ClientError::Invalid)?;
            if let Value::Array(items) = &parsed {
                out.extend(items.iter().cloned());
            } else {
                break;
            }
            next = parse_next_link(resp.header("Link"));
            if next.is_none() {
                break;
            }
        }
        Ok(out)
    }

    async fn rest_mutate(&self, method: &str, path: &str, body: &Value) -> ClientResult<Value> {
        if self.token.is_none() {
            return Err(ClientError::Api {
                message: "GitHub authentication token is required to modify PRs, comments, or reviews.".to_string(),
                status: 401,
                details: Value::Null,
            });
        }
        let url = format!("{}/{}", self.api_base, path.trim_start_matches('/'));
        let resp = self
            .transport
            .execute(TransportRequest {
                method: method.to_string(),
                url,
                headers: self.headers(None),
                query: Vec::new(),
                body: Some(body.clone()),
            })
            .await
            .map_err(ClientError::Network)?;
        self.raise_for_response(&resp)?;
        if resp.text.is_empty() {
            return Ok(json!({}));
        }
        resp.json_value().map_err(ClientError::Invalid)
    }

    pub async fn rest_post(&self, path: &str, body: &Value) -> ClientResult<Value> {
        self.rest_mutate("POST", path, body).await
    }
    pub async fn rest_patch(&self, path: &str, body: &Value) -> ClientResult<Value> {
        self.rest_mutate("PATCH", path, body).await
    }
    pub async fn rest_put(&self, path: &str, body: &Value) -> ClientResult<Value> {
        self.rest_mutate("PUT", path, body).await
    }
    pub async fn rest_delete(&self, path: &str) -> ClientResult<Value> {
        if self.token.is_none() {
            return Err(ClientError::Api {
                message: "GitHub authentication token is required to modify PRs, comments, or reviews.".to_string(),
                status: 401,
                details: Value::Null,
            });
        }
        let url = format!("{}/{}", self.api_base, path.trim_start_matches('/'));
        let resp = self
            .transport
            .execute(TransportRequest {
                method: "DELETE".to_string(),
                url,
                headers: self.headers(None),
                query: Vec::new(),
                body: None,
            })
            .await
            .map_err(ClientError::Network)?;
        self.raise_for_response(&resp)?;
        if resp.text.is_empty() {
            return Ok(json!({}));
        }
        resp.json_value().map_err(ClientError::Invalid)
    }

    pub async fn graphql(&self, query: &str, variables: &Value) -> ClientResult<Value> {
        if self.token.is_none() {
            return Err(ClientError::Api {
                message: "GitHub authentication token is required for GraphQL API.".to_string(),
                status: 401,
                details: Value::Null,
            });
        }
        let url = format!("{}/graphql", self.api_base);
        let body = json!({"query": query, "variables": variables});
        let resp = self
            .transport
            .execute(TransportRequest {
                method: "POST".to_string(),
                url,
                headers: self.headers(None),
                query: Vec::new(),
                body: Some(body),
            })
            .await
            .map_err(ClientError::Network)?;
        self.raise_for_response(&resp)?;
        let payload: Value = resp.json_value().map_err(ClientError::Invalid)?;
        if let Some(errors) = payload.get("errors") {
            if !errors.is_null() {
                return Err(ClientError::Api {
                    message: format!("GitHub GraphQL error: {}", errors),
                    status: resp.status as i64,
                    details: errors.clone(),
                });
            }
        }
        Ok(payload.get("data").cloned().unwrap_or(json!({})))
    }

    pub async fn get_authenticated_user(&self) -> Option<Value> {
        {
            let cache = self.auth_user.lock().unwrap();
            if let Some(v) = cache.as_ref() {
                return v.clone();
            }
        }
        let result = match self.rest_get_json("/user", Vec::new(), None).await {
            Ok(data) => Some(json!({
                "login": data.get("login").cloned().unwrap_or(Value::Null),
                "name": data.get("name").cloned().unwrap_or(Value::Null),
                "avatar_url": data.get("avatar_url").cloned().unwrap_or(Value::Null),
            })),
            Err(ClientError::Api { .. }) => None,
            Err(_) => None,
        };
        *self.auth_user.lock().unwrap() = Some(result.clone());
        result
    }

    async fn search_org_prs(
        &self,
        clean_owner: &str,
        scope_term: &str,
        extra_terms: &[String],
        limit: i64,
    ) -> ClientResult<Vec<PullRequestSummary>> {
        let mut parts: Vec<String> = vec![scope_term.to_string(), "is:pr".to_string()];
        parts.extend(extra_terms.iter().filter(|t| !t.is_empty()).cloned());
        parts.push("sort:updated-desc".to_string());
        let search_q = parts.join(" ");
        if self.token.is_some() {
            self.list_prs_graphql(clean_owner, &search_q, limit).await
        } else {
            self.list_prs_rest_search(clean_owner, &search_q, limit).await
        }
    }

    pub async fn list_org_pull_requests(
        &self,
        owner: &str,
        state: &str,
        repo: Option<&str>,
        limit: Option<i64>,
    ) -> ClientResult<Vec<PullRequestSummary>> {
        let clean_owner = normalize_owner(owner);
        let state_norm_raw = state.trim().to_lowercase();
        let state_norm = if state_norm_raw.is_empty() { "pend_comm".to_string() } else { state_norm_raw };
        let state_terms: std::collections::HashMap<&str, &str> = [
            ("open", "is:open"),
            ("closed", "is:closed"),
            ("merged", "is:merged"),
            ("all", ""),
        ]
        .into_iter()
        .collect();
        if state_norm != "pend_comm" && !state_terms.contains_key(state_norm.as_str()) {
            return Err(ClientError::Invalid(format!(
                "Unsupported PR state {}; expected one of ('pend_comm', 'open', 'closed', 'merged', 'all')",
                py_repr_str(state)
            )));
        }
        let resolved_limit = limit.unwrap_or_else(|| default_pr_list_limit(&state_norm));
        let clean_repo: String = repo.unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect::<String>().trim_matches('/').split('/').last().unwrap_or("").to_string();
        let scope_term = if !clean_repo.is_empty() {
            format!("repo:{}/{}", clean_owner, clean_repo)
        } else {
            format!("user:{}", clean_owner)
        };
        if state_norm == "pend_comm" {
            let cutoff = (chrono::Utc::now().date_naive() - chrono::Duration::days(RECENT_MERGED_LOOKBACK_DAYS)).format("%Y-%m-%d").to_string();
            let open_prs = self.search_org_prs(&clean_owner, &scope_term, &["is:open".to_string()], resolved_limit).await?;
            let recent_merged = self
                .search_org_prs(&clean_owner, &scope_term, &["is:merged".to_string(), format!("merged:>={}", cutoff)], resolved_limit)
                .await?;
            let mut by_key: std::collections::HashMap<(String, String, i64), PullRequestSummary> = std::collections::HashMap::new();
            for pr in open_prs {
                if pr.state.to_lowercase() == "open" {
                    by_key.insert((pr.owner.to_lowercase(), pr.repo.to_lowercase(), pr.number), pr);
                }
            }
            for pr in recent_merged {
                if pr.merged && pr.unresolved_comment_count > 0 {
                    by_key.entry((pr.owner.to_lowercase(), pr.repo.to_lowercase(), pr.number)).or_insert(pr);
                }
            }
            let mut combined: Vec<PullRequestSummary> = by_key.into_values().collect();
            combined.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(b.number.cmp(&a.number)));
            combined.truncate(resolved_limit.max(0) as usize);
            return Ok(combined);
        }
        let term = state_terms[state_norm.as_str()];
        let extra: Vec<String> = if term.is_empty() { Vec::new() } else { vec![term.to_string()] };
        self.search_org_prs(&clean_owner, &scope_term, &extra, resolved_limit).await
    }

    async fn list_prs_graphql(&self, clean_owner: &str, search_q: &str, limit: i64) -> ClientResult<Vec<PullRequestSummary>> {
        let mut results: Vec<PullRequestSummary> = Vec::new();
        let mut after: Option<String> = None;
        while (results.len() as i64) < limit {
            let batch = (limit - results.len() as i64).min(100);
            let vars = json!({"q": search_q, "first": batch, "after": after});
            let data = self.graphql(PR_SEARCH_GQL, &vars).await?;
            let search_block = data.get("search").cloned().unwrap_or(json!({}));
            let nodes = search_block.get("nodes").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            for node in &nodes {
                if node.is_object() && node.get("number").is_some() {
                    results.push(parse_graphql_pr_summary(node, clean_owner));
                }
            }
            let page_info = search_block.get("pageInfo").cloned().unwrap_or(json!({}));
            let has_next = page_info.get("hasNextPage").and_then(|v| v.as_bool()).unwrap_or(false);
            if !has_next || nodes.is_empty() {
                break;
            }
            after = page_info.get("endCursor").and_then(|v| v.as_str()).map(|s| s.to_string());
        }
        results.truncate(limit.max(0) as usize);
        Ok(results)
    }

    async fn list_prs_rest_search(&self, clean_owner: &str, search_q: &str, limit: i64) -> ClientResult<Vec<PullRequestSummary>> {
        let per_page = limit.min(100);
        let max_pages = ((limit + 99) / 100).max(1) as usize;
        let items = self
            .rest_get_paginated(
                "/search/issues",
                vec![("q".to_string(), search_q.to_string()), ("per_page".to_string(), per_page.to_string())],
                max_pages,
            )
            .await?;
        let mut results = Vec::new();
        for item in items {
            let repo_url = jstr(&item, "repository_url");
            let parts: Vec<&str> = repo_url.trim_end_matches('/').split('/').collect();
            let repo_owner = if parts.len() >= 2 { parts[parts.len() - 2].to_string() } else { clean_owner.to_string() };
            let repo_name = parts.last().unwrap_or(&"").to_string();
            results.push(PullRequestSummary {
                owner: repo_owner.clone(),
                repo: repo_name.clone(),
                repo_full_name: format!("{}/{}", repo_owner, repo_name),
                number: ji64(&item, "number"),
                title: jstr(&item, "title"),
                url: jstr(&item, "html_url"),
                state: jstr_or(&item, "state", "open").to_lowercase(),
                is_draft: jbool(&item, "draft"),
                author: jstr_or(&jobj(&item, "user"), "login", "ghost"),
                created_at: jstr(&item, "created_at"),
                updated_at: jstr(&item, "updated_at"),
                merged: item.get("pull_request").map(|pr| !jstr(pr, "merged_at").is_empty()).unwrap_or(false),
                comment_count: ji64(&item, "comments"),
                ..Default::default()
            });
        }
        results.truncate(limit.max(0) as usize);
        Ok(results)
    }

    async fn fetch_file_text_at_ref(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        ref_: &str,
        blob_sha: Option<&str>,
        fallback_owner_repo: Option<(&str, &str)>,
    ) -> ClientResult<Option<String>> {
        let o_seg = safe_segment(owner, "owner")?;
        let r_seg = safe_segment(repo, "repo")?;
        if let Some(blob_sha) = blob_sha {
            if !blob_sha.is_empty() {
                let blob_seg = safe_segment(blob_sha, "blob_sha")?;
                let mut targets = vec![(o_seg.clone(), r_seg.clone())];
                if let Some((fo, fr)) = fallback_owner_repo {
                    targets.push((safe_segment(fo, "owner")?, safe_segment(fr, "repo")?));
                }
                for (bo, br) in targets {
                    match self.rest_get_json(&format!("/repos/{}/{}/git/blobs/{}", bo, br, blob_seg), Vec::new(), None).await {
                        Ok(blob) => {
                            if jstr(&blob, "encoding") == "base64" {
                                if let Some(content) = blob.get("content").and_then(|v| v.as_str()) {
                                    if let Some(decoded) = decode_base64_utf8_lossy(content) {
                                        return Ok(Some(decoded));
                                    }
                                }
                            }
                        }
                        Err(ClientError::Api { .. }) => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        let quoted_path = percent_encode(path.trim_start_matches('/'), true);
        let mut targets = vec![(o_seg, r_seg)];
        if let Some((fo, fr)) = fallback_owner_repo {
            targets.push((safe_segment(fo, "owner")?, safe_segment(fr, "repo")?));
        }
        for (to, tr) in targets {
            match self
                .rest_get(
                    &format!("/repos/{}/{}/contents/{}", to, tr, quoted_path),
                    vec![("ref".to_string(), ref_.to_string())],
                    Some("application/vnd.github.raw"),
                )
                .await
            {
                Ok(resp) => return Ok(Some(resp.text)),
                Err(ClientError::Api { status: 404, .. }) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    async fn fetch_reviews_threads_and_merge(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> ClientResult<(Vec<Value>, Vec<ReviewThread>, Option<String>, Value)> {
        if self.token.is_some() {
            match self.fetch_reviews_and_threads_graphql(owner, repo, number).await {
                Ok(v) => return Ok(v),
                Err(ClientError::Api { message, .. }) => {
                    eprintln!("GraphQL reviewThread fetch failed for {}/{}#{} ({}); falling back to REST", owner, repo, number, message);
                }
                Err(e) => return Err(e),
            }
        }
        let (reviews, threads) = self.fetch_reviews_and_threads_rest(owner, repo, number).await?;
        Ok((reviews, threads, None, json!({})))
    }

    async fn fetch_reviews_and_threads_graphql(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> ClientResult<(Vec<Value>, Vec<ReviewThread>, Option<String>, Value)> {
        let mut reviews: Vec<Value> = Vec::new();
        let mut threads: Vec<ReviewThread> = Vec::new();
        let mut review_decision: Option<String> = None;
        let mut merge_meta = json!({});
        let mut after: Option<String> = None;
        let mut first_page = true;
        loop {
            let vars = json!({"owner": owner, "repo": repo, "number": number, "threadsAfter": after});
            let data = self.graphql(PR_THREADS_GQL, &vars).await?;
            let pr_node = data.get("repository").and_then(|r| r.get("pullRequest")).cloned().unwrap_or(json!({}));
            if first_page {
                review_decision = pr_node.get("reviewDecision").and_then(|v| v.as_str()).map(|s| s.to_string());
                merge_meta = json!({
                    "merged": pr_node.get("merged").cloned().unwrap_or(Value::Null),
                    "mergeable": parse_gql_mergeable(pr_node.get("mergeable").unwrap_or(&Value::Null)),
                    "mergeable_state": normalize_mergeable_state(pr_node.get("mergeStateStatus").unwrap_or(&Value::Null)),
                });
                if let Some(nodes) = pr_node.get("reviews").and_then(|r| r.get("nodes")).and_then(|v| v.as_array()) {
                    for rev in nodes.iter().filter(|r| r.is_object()) {
                        reviews.push(json!({
                            "id": rev.get("databaseId").cloned().unwrap_or(Value::Null),
                            "node_id": rev.get("id").cloned().unwrap_or(Value::Null),
                            "author": jstr_or(&jobj(rev, "author"), "login", "ghost"),
                            "state": jstr(rev, "state"),
                            "body": jstr(rev, "body"),
                            "submitted_at": jstr(rev, "submittedAt"),
                            "url": jstr(rev, "url"),
                        }));
                    }
                }
                first_page = false;
            }
            let rt_block = pr_node.get("reviewThreads").cloned().unwrap_or(json!({}));
            if let Some(nodes) = rt_block.get("nodes").and_then(|v| v.as_array()) {
                for th in nodes.iter().filter(|t| t.is_object()) {
                    threads.push(parse_graphql_thread_node(th));
                }
            }
            let page_info = rt_block.get("pageInfo").cloned().unwrap_or(json!({}));
            if !page_info.get("hasNextPage").and_then(|v| v.as_bool()).unwrap_or(false) {
                break;
            }
            after = page_info.get("endCursor").and_then(|v| v.as_str()).map(|s| s.to_string());
        }
        Ok((reviews, threads, review_decision, merge_meta))
    }

    async fn fetch_reviews_and_threads_rest(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
    ) -> ClientResult<(Vec<Value>, Vec<ReviewThread>)> {
        let o_seg = safe_segment(owner, "owner")?;
        let r_seg = safe_segment(repo, "repo")?;
        let raw_reviews = self
            .rest_get_paginated(&format!("/repos/{}/{}/pulls/{}/reviews", o_seg, r_seg, number), Vec::new(), 20)
            .await?;
        let reviews: Vec<Value> = raw_reviews
            .iter()
            .map(|r| {
                json!({
                    "id": r.get("id").cloned().unwrap_or(Value::Null),
                    "author": jstr_or(&jobj(r, "user"), "login", "ghost"),
                    "state": jstr(r, "state"),
                    "body": jstr(r, "body"),
                    "submitted_at": jstr(r, "submitted_at"),
                    "url": jstr(r, "html_url"),
                })
            })
            .collect();
        let raw_comments = self
            .rest_get_paginated(&format!("/repos/{}/{}/pulls/{}/comments", o_seg, r_seg, number), Vec::new(), 20)
            .await?;
        let mut by_root: std::collections::HashMap<i64, Vec<Value>> = std::collections::HashMap::new();
        let mut root_order: Vec<i64> = Vec::new();
        for c in &raw_comments {
            let root_id = c.get("in_reply_to_id").and_then(|v| v.as_i64()).unwrap_or_else(|| ji64(c, "id"));
            if !by_root.contains_key(&root_id) {
                root_order.push(root_id);
            }
            by_root.entry(root_id).or_default().push(c.clone());
        }
        let mut threads = Vec::new();
        for root_id in root_order {
            let mut group = by_root.remove(&root_id).unwrap_or_default();
            group.sort_by(|a, b| {
                jstr(a, "created_at").cmp(&jstr(b, "created_at")).then(ji64(a, "id").cmp(&ji64(b, "id")))
            });
            let Some(first) = group.first() else { continue };
            threads.push(ReviewThread {
                id: root_id.to_string(),
                path: jstr(first, "path"),
                line: first.get("line").and_then(|v| v.as_i64()),
                original_line: first.get("original_line").and_then(|v| v.as_i64()),
                side: jstr_or(first, "side", "RIGHT").to_uppercase(),
                is_resolved: false,
                is_outdated: first.get("line").map_or(true, |v| v.is_null()) && first.get("original_line").map_or(false, |v| !v.is_null()),
                is_pending: false,
                comments: group
                    .iter()
                    .map(|c| ReviewComment {
                        id: ji64(c, "id"),
                        author: jstr_or(&jobj(c, "user"), "login", "ghost"),
                        body: jstr(c, "body"),
                        created_at: jstr(c, "created_at"),
                        updated_at: jstr(c, "updated_at"),
                        url: jstr(c, "html_url"),
                        in_reply_to_id: c.get("in_reply_to_id").and_then(|v| v.as_i64()),
                        is_pending: false,
                        node_id: c.get("node_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string()),
                    })
                    .collect(),
            });
        }
        Ok((reviews, threads))
    }

    async fn load_fallback_patches(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        files_raw: &[Value],
    ) -> std::collections::HashMap<String, String> {
        let needs = files_raw.iter().any(|f| f.get("patch").map(|p| p.is_null()).unwrap_or(true) && ji64(f, "changes") > 0);
        if !needs {
            return std::collections::HashMap::new();
        }
        let (o_seg, r_seg) = match (safe_segment(owner, "owner"), safe_segment(repo, "repo")) {
            (Ok(o), Ok(r)) => (o, r),
            _ => return std::collections::HashMap::new(),
        };
        match self
            .rest_get(
                &format!("/repos/{}/{}/pulls/{}", o_seg, r_seg, number),
                Vec::new(),
                Some("application/vnd.github.v3.diff"),
            )
            .await
        {
            Ok(resp) => parse_full_diff_by_file(&resp.text),
            Err(_) => std::collections::HashMap::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_pair_texts(
        &self,
        owner: &str,
        repo: &str,
        filename: &str,
        previous_filename: Option<&str>,
        status: &str,
        base_sha: &str,
        head_sha: &str,
        head_repo_full_name: &str,
        blob_sha: Option<&str>,
    ) -> ClientResult<(Option<String>, Option<String>)> {
        let (head_owner, head_repo) = split_repo_full_name(head_repo_full_name, owner, repo);
        let base_txt = if status == "added" {
            None
        } else {
            self.fetch_file_text_at_ref(owner, repo, previous_filename.unwrap_or(filename), base_sha, None, None).await?
        };
        let head_txt = if status == "removed" {
            None
        } else {
            let fb = if (head_owner.as_str(), head_repo.as_str()) != (owner, repo) {
                Some((owner, repo))
            } else {
                None
            };
            self.fetch_file_text_at_ref(&head_owner, &head_repo, filename, head_sha, blob_sha, fb).await?
        };
        Ok((base_txt, head_txt))
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_file_diff(
        &self,
        owner: &str,
        repo: &str,
        file_raw: &Value,
        base_sha: &str,
        head_sha: &str,
        head_repo_full_name: &str,
        fallback_patches: &std::collections::HashMap<String, String>,
        char_diff_mode: &str,
        include_full_files: bool,
        normalize: &str,
        ignore_punct: bool,
    ) -> ClientResult<PullRequestFileDiff> {
        let filename = jstr(file_raw, "filename");
        let prev_filename = file_raw.get("previous_filename").and_then(|v| v.as_str()).map(|s| s.to_string());
        let status = jstr_or(file_raw, "status", "modified");
        let mut patch: Option<String> = file_raw
            .get("patch")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| fallback_patches.get(&filename).cloned())
            .or_else(|| prev_filename.as_ref().and_then(|p| fallback_patches.get(p).cloned()));
        let mut is_binary = false;
        let mut is_full = false;
        let mut hunks: Vec<diff_san_shared::models::DiffHunk> = Vec::new();
        if include_full_files {
            let (base_txt, head_txt) = self
                .fetch_pair_texts(
                    owner,
                    repo,
                    &filename,
                    prev_filename.as_deref(),
                    &status,
                    base_sha,
                    head_sha,
                    head_repo_full_name,
                    file_raw.get("sha").and_then(|v| v.as_str()),
                )
                .await?;
            if base_txt.is_some() || head_txt.is_some() {
                hunks = vec![build_full_file_hunk(
                    base_txt.as_deref(),
                    head_txt.as_deref(),
                    patch.as_deref(),
                    char_diff_mode,
                    normalize,
                    ignore_punct,
                )];
                is_full = true;
            }
        }
        if !is_full {
            if let Some(p) = &patch {
                hunks = parse_patch_hunks(p, char_diff_mode, normalize, ignore_punct);
            } else if ["added", "modified", "removed", "renamed"].contains(&status.as_str()) && ji64(file_raw, "changes") > 0 {
                let (base_txt, head_txt) = self
                    .fetch_pair_texts(
                        owner,
                        repo,
                        &filename,
                        prev_filename.as_deref(),
                        &status,
                        base_sha,
                        head_sha,
                        head_repo_full_name,
                        file_raw.get("sha").and_then(|v| v.as_str()),
                    )
                    .await?;
                if base_txt.is_some() || head_txt.is_some() {
                    let built = build_unified_patch_from_texts(
                        base_txt.as_deref(),
                        head_txt.as_deref(),
                        &filename,
                        prev_filename.as_deref(),
                        3,
                    );
                    hunks = parse_patch_hunks(&built, char_diff_mode, normalize, ignore_punct);
                    patch = Some(built);
                } else {
                    is_binary = true;
                }
            } else if ji64(file_raw, "changes") == 0 && status != "renamed" {
                is_binary = true;
            }
        }
        let local_file_path = resolve_local_repo_file(self.local_org_dir.as_deref(), owner, repo, &filename);
        Ok(PullRequestFileDiff {
            filename,
            status,
            additions: ji64(file_raw, "additions"),
            deletions: ji64(file_raw, "deletions"),
            changes: ji64(file_raw, "changes"),
            previous_filename: prev_filename,
            sha: jstr(file_raw, "sha"),
            patch,
            is_binary,
            is_full_file: is_full,
            local_file_path,
            hunks,
        })
    }

    async fn fetch_blobs_batch_graphql(&self, owner: &str, repo: &str, oids: &[String]) -> std::collections::HashMap<String, String> {
        if self.token.is_none() {
            return std::collections::HashMap::new();
        }
        let mut valid: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for oid in oids {
            if !oid.is_empty() && is_hex_sha(oid) && seen.insert(oid.clone()) {
                valid.push(oid.clone());
            }
        }
        if valid.is_empty() {
            return std::collections::HashMap::new();
        }
        let mut texts: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for chunk in valid.chunks(25) {
            let fields = chunk
                .iter()
                .enumerate()
                .map(|(i, oid)| format!(r#"b{}: object(oid: "{}") {{ ... on Blob {{ isBinary text }} }}"#, i, oid))
                .collect::<Vec<_>>()
                .join(" ");
            let query = format!(
                "query($owner: String!, $repo: String!) {{ repository(owner: $owner, name: $repo) {{ {} }} }}",
                fields
            );
            let data = match self.graphql(&query, &json!({"owner": owner, "repo": repo})).await {
                Ok(d) => d,
                Err(_) => break,
            };
            let repo_node = data.get("repository").cloned().unwrap_or(json!({}));
            for (i, oid) in chunk.iter().enumerate() {
                let blob = repo_node.get(format!("b{}", i)).cloned().unwrap_or(json!({}));
                if blob.is_object() && !jbool(&blob, "isBinary") {
                    if let Some(t) = blob.get("text").and_then(|v| v.as_str()) {
                        texts.insert(oid.clone(), t.to_string());
                    }
                }
            }
        }
        texts
    }

    async fn fetch_tree_blob_map(&self, owner: &str, repo: &str, sha: &str) -> Option<std::collections::HashMap<String, String>> {
        let o_seg = safe_segment(owner, "owner").ok()?;
        let r_seg = safe_segment(repo, "repo").ok()?;
        let sha_seg = safe_segment(sha, "sha").ok()?;
        let data = self
            .rest_get_json(
                &format!("/repos/{}/{}/git/trees/{}", o_seg, r_seg, sha_seg),
                vec![("recursive".to_string(), "1".to_string())],
                None,
            )
            .await
            .ok()?;
        if jbool(&data, "truncated") {
            return None;
        }
        let tree = data.get("tree")?.as_array()?;
        let mut map = std::collections::HashMap::new();
        for e in tree.iter().filter(|e| e.is_object()) {
            if jstr(e, "type") == "blob" && !jstr(e, "path").is_empty() {
                map.insert(jstr(e, "path"), jstr(e, "sha"));
            }
        }
        Some(map)
    }

    #[allow(clippy::too_many_arguments)]
    async fn detect_merge_conflicts(
        &self,
        owner: &str,
        repo: &str,
        state: &str,
        base_ref: &str,
        base_sha: &str,
        head_sha: &str,
        head_repo_full_name: &str,
        mergeable: Option<bool>,
        mergeable_state: &str,
        file_diffs: &[PullRequestFileDiff],
        char_diff_mode: &str,
    ) -> ClientResult<(Option<i64>, Option<i64>, Vec<Value>)> {
        if state != "open" || base_ref.is_empty() || head_sha.is_empty() {
            return Ok((None, None, Vec::new()));
        }
        let should_compare = mergeable == Some(false)
            || matches!(mergeable_state, "dirty" | "behind" | "blocked" | "unknown");
        if !should_compare {
            return Ok((None, None, Vec::new()));
        }
        let o_seg = safe_segment(owner, "owner")?;
        let r_seg = safe_segment(repo, "repo")?;
        let comp_url = format!(
            "/repos/{}/{}/compare/{}...{}",
            o_seg,
            r_seg,
            percent_encode(base_ref, true),
            percent_encode(head_sha, false)
        );
        let comp = match self.rest_get_json(&comp_url, Vec::new(), None).await {
            Ok(c) => c,
            Err(ClientError::Api { .. }) => return Ok((None, None, Vec::new())),
            Err(e) => return Err(e),
        };
        let ahead_by = comp.get("ahead_by").and_then(|v| v.as_i64());
        let behind_by = comp.get("behind_by").and_then(|v| v.as_i64());
        let base_tip_sha = jstr(&jobj(&comp, "base_commit"), "sha");
        let merge_base_sha = {
            let mb = jstr(&jobj(&comp, "merge_base_commit"), "sha");
            if mb.is_empty() { base_sha.to_string() } else { mb }
        };
        if !(mergeable == Some(false) || mergeable_state == "dirty") {
            return Ok((ahead_by, behind_by, Vec::new()));
        }
        if base_tip_sha.is_empty() || merge_base_sha.is_empty() || base_tip_sha == merge_base_sha || file_diffs.is_empty() {
            return Ok((ahead_by, behind_by, Vec::new()));
        }
        let mb_map = self.fetch_tree_blob_map(owner, repo, &merge_base_sha).await;
        let bt_map = if mb_map.is_some() {
            self.fetch_tree_blob_map(owner, repo, &base_tip_sha).await
        } else {
            None
        };
        let mut base_compare_files: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
        if mb_map.is_none() || bt_map.is_none() {
            let comp_base_url = format!(
                "/repos/{}/{}/compare/{}...{}",
                o_seg,
                r_seg,
                percent_encode(&merge_base_sha, false),
                percent_encode(&base_tip_sha, false)
            );
            match self.rest_get_json(&comp_base_url, Vec::new(), None).await {
                Ok(comp_base) => {
                    if let Some(files) = comp_base.get("files").and_then(|v| v.as_array()) {
                        for cf in files.iter().filter(|f| f.is_object()) {
                            if !jstr(cf, "filename").is_empty() {
                                base_compare_files.insert(jstr(cf, "filename"), cf.clone());
                            }
                            if !jstr(cf, "previous_filename").is_empty() {
                                base_compare_files.insert(jstr(cf, "previous_filename"), cf.clone());
                            }
                        }
                    }
                }
                Err(ClientError::Api { .. }) => return Ok((ahead_by, behind_by, Vec::new())),
                Err(e) => return Err(e),
            }
        }
        struct Candidate<'a> {
            f: &'a PullRequestFileDiff,
            mb_blob: Option<String>,
            bt_blob: Option<String>,
            base_status: String,
        }
        let mut candidates: Vec<Candidate> = Vec::new();
        for f in file_diffs {
            if let (Some(mb), Some(bt)) = (&mb_map, &bt_map) {
                let key_path = f.previous_filename.as_deref().unwrap_or(&f.filename);
                let mb_blob = mb.get(key_path).cloned();
                let bt_blob = bt.get(&f.filename).cloned();
                if f.previous_filename.is_some() && mb_blob != bt.get(f.previous_filename.as_deref().unwrap()).cloned() {
                    let prev = f.previous_filename.as_deref().unwrap();
                    let base_status = if bt.get(prev).is_none() { "removed" } else { "modified" }.to_string();
                    candidates.push(Candidate { f, mb_blob, bt_blob: bt.get(prev).cloned(), base_status });
                } else if mb.get(&f.filename).cloned() != bt_blob {
                    let base_status = if !mb.contains_key(&f.filename) {
                        "added"
                    } else if bt_blob.is_none() {
                        "removed"
                    } else {
                        "modified"
                    }
                    .to_string();
                    candidates.push(Candidate { f, mb_blob: mb.get(&f.filename).cloned(), bt_blob, base_status });
                }
            } else {
                let cf = base_compare_files
                    .get(&f.filename)
                    .or_else(|| f.previous_filename.as_ref().and_then(|p| base_compare_files.get(p)));
                if let Some(cf) = cf {
                    let sha = cf.get("sha").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string());
                    let st = {
                        let s = jstr(cf, "status");
                        if s.is_empty() { "modified".to_string() } else { s }
                    };
                    candidates.push(Candidate { f, mb_blob: None, bt_blob: sha, base_status: st });
                }
            }
        }
        if candidates.is_empty() {
            return Ok((ahead_by, behind_by, Vec::new()));
        }
        let mut needed_oids: Vec<String> = Vec::new();
        for cand in candidates.iter().take(25) {
            if let Some(b) = &cand.mb_blob {
                needed_oids.push(b.clone());
            }
            if let Some(b) = &cand.bt_blob {
                needed_oids.push(b.clone());
            }
            if !cand.f.sha.is_empty() && cand.f.status != "removed" {
                needed_oids.push(cand.f.sha.clone());
            }
        }
        let blob_cache = self.fetch_blobs_batch_graphql(owner, repo, &needed_oids).await;
        let (head_owner, head_repo) = split_repo_full_name(head_repo_full_name, owner, repo);
        let fallback_or = if (head_owner.as_str(), head_repo.as_str()) != (owner, repo) {
            Some((owner, repo))
        } else {
            None
        };
        let mut conflicts: Vec<Value> = Vec::new();
        let mut fallback_overlaps: Vec<Value> = Vec::new();
        for cand in candidates.iter().take(25) {
            let f = cand.f;
            if f.status == "removed" && cand.base_status != "removed" {
                conflicts.push(json!({"filename": f.filename, "reason": "delete_modify", "base_status": cand.base_status, "pr_status": f.status, "hunks": []}));
                continue;
            }
            if f.status != "added" && cand.base_status == "removed" {
                conflicts.push(json!({"filename": f.filename, "reason": "modify_delete", "base_status": cand.base_status, "pr_status": f.status, "hunks": []}));
                continue;
            }
            let mut bt_txt = cand.bt_blob.as_ref().and_then(|b| blob_cache.get(b).cloned());
            if bt_txt.is_none() {
                bt_txt = self
                    .fetch_file_text_at_ref(owner, repo, &f.filename, &base_tip_sha, cand.bt_blob.as_deref(), None)
                    .await?;
            }
            let anc_txt: Option<String> = if f.status == "added" {
                Some(String::new())
            } else {
                let mut t = cand.mb_blob.as_ref().and_then(|b| blob_cache.get(b).cloned());
                if t.is_none() {
                    t = self
                        .fetch_file_text_at_ref(owner, repo, f.previous_filename.as_deref().unwrap_or(&f.filename), &merge_base_sha, cand.mb_blob.as_deref(), None)
                        .await?;
                }
                t
            };
            let mut hd_txt = if f.sha.is_empty() { None } else { blob_cache.get(&f.sha).cloned() };
            if hd_txt.is_none() {
                hd_txt = self
                    .fetch_file_text_at_ref(
                        &head_owner,
                        &head_repo,
                        &f.filename,
                        head_sha,
                        if f.sha.is_empty() { None } else { Some(f.sha.as_str()) },
                        fallback_or,
                    )
                    .await?;
            }
            let (Some(bt), Some(anc), Some(hd)) = (bt_txt, anc_txt, hd_txt) else {
                fallback_overlaps.push(json!({"filename": f.filename, "reason": "both_modified", "base_status": cand.base_status, "pr_status": f.status, "hunks": []}));
                continue;
            };
            let hunks = extract_three_way_conflicts(&bt, &anc, &hd, char_diff_mode, 8);
            if !hunks.is_empty() {
                let reason = if f.status == "added" { "both_added" } else { "content_conflict" };
                conflicts.push(json!({"filename": f.filename, "reason": reason, "base_status": cand.base_status, "pr_status": f.status, "hunks": hunks}));
            } else {
                fallback_overlaps.push(json!({"filename": f.filename, "reason": "both_modified", "base_status": cand.base_status, "pr_status": f.status, "hunks": []}));
            }
        }
        if conflicts.is_empty() && !fallback_overlaps.is_empty() {
            conflicts = fallback_overlaps;
        }
        Ok((ahead_by, behind_by, conflicts))
    }

    pub async fn get_pull_request_detail(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        char_diff_mode: &str,
        include_full_files: bool,
        normalize: &str,
        ignore_punct: bool,
    ) -> ClientResult<PullRequestDetail> {
        if !VALID_DIFF_MODES.contains(&char_diff_mode) {
            return Err(ClientError::Invalid(format!("Unsupported diff mode {}", py_repr_str(char_diff_mode))));
        }
        let norm_clean = {
            let n = normalize.trim().to_lowercase();
            if n.is_empty() { "none".to_string() } else { n }
        };
        if !VALID_NORMALIZATIONS.contains(&norm_clean.as_str()) {
            return Err(ClientError::Invalid(format!("Unsupported normalization {}", py_repr_str(normalize))));
        }
        let o_seg = safe_segment(owner, "owner")?;
        let r_seg = safe_segment(repo, "repo")?;
        let pr_raw = self.rest_get_json(&format!("/repos/{}/{}/pulls/{}", o_seg, r_seg, number), Vec::new(), None).await?;
        let base_info = jobj(&pr_raw, "base").clone();
        let head_info = jobj(&pr_raw, "head").clone();
        let base_sha = jstr(&base_info, "sha");
        let head_sha = jstr(&head_info, "sha");
        let head_repo_full = {
            let h = jstr(&jobj(&head_info, "repo"), "full_name");
            if h.is_empty() { format!("{}/{}", owner, repo) } else { h }
        };
        let files_raw = self
            .rest_get_paginated(&format!("/repos/{}/{}/pulls/{}/files", o_seg, r_seg, number), Vec::new(), 20)
            .await?;
        let fallback_patches = self.load_fallback_patches(owner, repo, number, &files_raw).await;
        let mut file_diffs: Vec<PullRequestFileDiff> = Vec::new();
        for f in &files_raw {
            file_diffs.push(
                self.build_file_diff(
                    owner,
                    repo,
                    f,
                    &base_sha,
                    &head_sha,
                    &head_repo_full,
                    &fallback_patches,
                    char_diff_mode,
                    include_full_files,
                    &norm_clean,
                    ignore_punct,
                )
                .await?,
            );
        }
        let raw_issue_comments = self
            .rest_get_paginated(&format!("/repos/{}/{}/issues/{}/comments", o_seg, r_seg, number), Vec::new(), 20)
            .await?;
        let issue_comments: Vec<ReviewComment> = raw_issue_comments
            .iter()
            .map(|c| ReviewComment {
                id: ji64(c, "id"),
                author: jstr_or(&jobj(c, "user"), "login", "ghost"),
                body: jstr(c, "body"),
                created_at: jstr(c, "created_at"),
                updated_at: jstr(c, "updated_at"),
                url: jstr(c, "html_url"),
                in_reply_to_id: None,
                is_pending: false,
                node_id: c.get("node_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string()),
            })
            .collect();
        let commits = self.fetch_pull_request_commits(owner, repo, number).await?;
        let (reviews, threads, review_decision, gql_merge) = self.fetch_reviews_threads_and_merge(owner, repo, number).await?;
        let pr_state = jstr_or(&pr_raw, "state", "open").to_lowercase();
        let merged_flag = jbool(&pr_raw, "merged")
            || !jstr(&pr_raw, "merged_at").is_empty()
            || gql_merge.get("merged").and_then(|v| v.as_bool()).unwrap_or(false)
            || pr_state == "merged";
        let mut mergeable_val: Option<bool> = pr_raw.get("mergeable").and_then(|v| v.as_bool());
        if mergeable_val.is_none() && pr_state == "open" {
            mergeable_val = gql_merge.get("mergeable").and_then(|v| v.as_bool());
        }
        let mut mergeable_state_val = normalize_mergeable_state(pr_raw.get("mergeable_state").unwrap_or(&Value::Null));
        if (mergeable_state_val.is_empty() || mergeable_state_val == "unknown")
            && gql_merge.get("mergeable_state").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false)
        {
            mergeable_state_val = gql_merge.get("mergeable_state").unwrap().as_str().unwrap().to_string();
        }
        let base_ref = jstr(&base_info, "ref");
        let (ahead_by, behind_by, conflicts) = self
            .detect_merge_conflicts(
                owner,
                repo,
                &pr_state,
                &base_ref,
                &base_sha,
                &head_sha,
                &head_repo_full,
                mergeable_val,
                &mergeable_state_val,
                &file_diffs,
                char_diff_mode,
            )
            .await?;
        let summary = PullRequestSummary {
            owner: owner.to_string(),
            repo: repo.to_string(),
            repo_full_name: format!("{}/{}", owner, repo),
            number: {
                let n = ji64(&pr_raw, "number");
                if n == 0 { number } else { n }
            },
            title: jstr(&pr_raw, "title"),
            url: jstr(&pr_raw, "html_url"),
            state: pr_state.clone(),
            is_draft: jbool(&pr_raw, "draft"),
            author: jstr_or(&jobj(&pr_raw, "user"), "login", "ghost"),
            created_at: jstr(&pr_raw, "created_at"),
            updated_at: jstr(&pr_raw, "updated_at"),
            base_ref: base_ref.clone(),
            base_sha: base_sha.clone(),
            head_ref: jstr(&head_info, "ref"),
            head_sha: head_sha.clone(),
            head_repo_full_name: head_repo_full.clone(),
            additions: ji64(&pr_raw, "additions"),
            deletions: ji64(&pr_raw, "deletions"),
            changed_files: {
                let cf = ji64(&pr_raw, "changed_files");
                if cf == 0 { file_diffs.len() as i64 } else { cf }
            },
            review_decision,
            merged: merged_flag,
            mergeable: mergeable_val,
            mergeable_state: mergeable_state_val.clone(),
            comment_count: issue_comments.len() as i64,
            thread_count: threads.len() as i64,
            unresolved_comment_count: count_unresolved_comments_in_threads(&threads),
            github_pending_comment_count: threads
                .iter()
                .flat_map(|t| t.comments.iter())
                .filter(|c| c.is_pending)
                .count() as i64,
        };
        Ok(PullRequestDetail {
            summary,
            body: jstr(&pr_raw, "body"),
            commits_count: ji64(&pr_raw, "commits"),
            merged: merged_flag,
            mergeable: mergeable_val,
            mergeable_state: mergeable_state_val,
            rebaseable: pr_raw.get("rebaseable").and_then(|v| v.as_bool()),
            behind_by,
            ahead_by,
            conflicts,
            char_diff_mode: char_diff_mode.to_string(),
            normalize: norm_clean,
            ignore_punct,
            commits,
            files: file_diffs,
            issue_comments,
            reviews,
            review_threads: threads,
        })
    }

    fn commit_from_raw(c: &Value) -> PullRequestCommit {
        let sha = jstr(c, "sha").trim().to_string();
        let commit_obj = jobj(c, "commit").clone();
        let msg = jstr(&commit_obj, "message");
        let title = if !msg.trim().is_empty() {
            msg.lines().next().unwrap_or("").trim().to_string()
        } else {
            sha.chars().take(7).collect()
        };
        let author_info = jobj(&commit_obj, "author").clone();
        let committer_info = jobj(&commit_obj, "committer").clone();
        let login = {
            let v = jstr(&jobj(c, "author"), "login");
            if !v.is_empty() {
                v
            } else if !jstr(&author_info, "name").is_empty() {
                jstr(&author_info, "name")
            } else if !jstr(&committer_info, "name").is_empty() {
                jstr(&committer_info, "name")
            } else {
                "ghost".to_string()
            }
        };
        let committed_at = {
            let d = jstr(&author_info, "date");
            if !d.is_empty() { d } else { jstr(&committer_info, "date") }
        };
        let parents = c
            .get("parents")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|p| p.is_object() && !jstr(p, "sha").is_empty())
                    .map(|p| jstr(p, "sha"))
                    .collect()
            })
            .unwrap_or_default();
        PullRequestCommit {
            sha: sha.clone(),
            short_sha: sha.chars().take(7).collect(),
            title,
            message: msg,
            author: login.to_string(),
            committed_at,
            url: jstr(c, "html_url"),
            parents,
        }
    }

    async fn fetch_pull_request_commits(&self, owner: &str, repo: &str, number: i64) -> ClientResult<Vec<PullRequestCommit>> {
        let (o_seg, r_seg) = match (safe_segment(owner, "owner"), safe_segment(repo, "repo")) {
            (Ok(o), Ok(r)) => (o, r),
            (Err(e), _) | (_, Err(e)) => return Err(e),
        };
        let raw = match self
            .rest_get_paginated(&format!("/repos/{}/{}/pulls/{}/commits", o_seg, r_seg, number), Vec::new(), 20)
            .await
        {
            Ok(v) => v,
            Err(ClientError::Api { .. }) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(raw
            .iter()
            .filter(|c| c.is_object() && !jstr(c, "sha").is_empty())
            .map(|c| Self::commit_from_raw(c))
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_commit_files(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
        head_repo_full_name: &str,
        char_diff_mode: &str,
        include_full_files: bool,
        normalize: &str,
        ignore_punct: bool,
    ) -> ClientResult<CommitFilesEntry> {
        let clean_sha = sha.trim().to_string();
        if clean_sha.len() < 4 || clean_sha.len() > 64 || !clean_sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ClientError::Invalid(format!("Invalid commit SHA {}", py_repr_str(sha))));
        }
        if !VALID_DIFF_MODES.contains(&char_diff_mode) {
            return Err(ClientError::Invalid(format!(
                "Unsupported diff mode {}",
                py_repr_str(char_diff_mode)
            )));
        }
        let norm_clean = {
            let n = normalize.trim().to_lowercase();
            if n.is_empty() { "none".to_string() } else { n }
        };
        if !VALID_NORMALIZATIONS.contains(&norm_clean.as_str()) {
            return Err(ClientError::Invalid(format!(
                "Unsupported normalization {}",
                py_repr_str(normalize)
            )));
        }
        let o_seg = safe_segment(owner, "owner")?;
        let r_seg = safe_segment(repo, "repo")?;
        let mut commit_raw: Option<Value> = None;
        match self.rest_get_json(&format!("/repos/{}/{}/commits/{}", o_seg, r_seg, clean_sha), Vec::new(), None).await {
            Ok(v) => commit_raw = Some(v),
            Err(e @ ClientError::Api { status: 404, .. }) => {
                let (head_owner, head_repo) = split_repo_full_name(head_repo_full_name, owner, repo);
                if (head_owner.as_str(), head_repo.as_str()) != (owner, repo) {
                    let ho = safe_segment(&head_owner, "head_owner")?;
                    let hr = safe_segment(&head_repo, "head_repo")?;
                    commit_raw = Some(
                        self.rest_get_json(&format!("/repos/{}/{}/commits/{}", ho, hr, clean_sha), Vec::new(), None)
                            .await?,
                    );
                } else {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
        let commit_raw = commit_raw.unwrap_or(json!({"sha": clean_sha.clone()}));
        let commit_obj = Self::commit_from_raw(&commit_raw);
        let parent_sha = commit_obj.parents.first().cloned().unwrap_or_default();
        let files_raw = commit_raw.get("files").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let effective_head_repo = if head_repo_full_name.is_empty() {
            format!("{}/{}", owner, repo)
        } else {
            head_repo_full_name.to_string()
        };
        let mut file_diffs = Vec::new();
        for f in files_raw.iter().filter(|f| f.is_object()) {
            file_diffs.push(
                self.build_file_diff(
                    owner,
                    repo,
                    f,
                    &parent_sha,
                    if commit_obj.sha.is_empty() { &clean_sha } else { &commit_obj.sha },
                    &effective_head_repo,
                    &std::collections::HashMap::new(),
                    char_diff_mode,
                    include_full_files,
                    &norm_clean,
                    ignore_punct,
                )
                .await?,
            );
        }
        Ok(CommitFilesEntry {
            sha: if commit_obj.sha.is_empty() { clean_sha.clone() } else { commit_obj.sha.clone() },
            parent_sha,
            commit: Some(commit_obj),
            char_diff_mode: char_diff_mode.to_string(),
            normalize: norm_clean,
            ignore_punct,
            files: file_diffs,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn get_file_full_diff(
        &self,
        owner: &str,
        repo: &str,
        file_diff: &PullRequestFileDiff,
        base_sha: &str,
        head_sha: &str,
        head_repo_full_name: &str,
        char_diff_mode: &str,
        normalize: &str,
        ignore_punct: bool,
    ) -> ClientResult<PullRequestFileDiff> {
        let effective_head = if head_repo_full_name.is_empty() {
            format!("{}/{}", owner, repo)
        } else {
            head_repo_full_name.to_string()
        };
        let (base_txt, head_txt) = self
            .fetch_pair_texts(
                owner,
                repo,
                &file_diff.filename,
                file_diff.previous_filename.as_deref(),
                &file_diff.status,
                base_sha,
                head_sha,
                &effective_head,
                if file_diff.sha.is_empty() { None } else { Some(file_diff.sha.as_str()) },
            )
            .await?;
        let full_hunk = build_full_file_hunk(
            base_txt.as_deref(),
            head_txt.as_deref(),
            file_diff.patch.as_deref(),
            char_diff_mode,
            normalize,
            ignore_punct,
        );
        Ok(PullRequestFileDiff {
            filename: file_diff.filename.clone(),
            status: file_diff.status.clone(),
            additions: file_diff.additions,
            deletions: file_diff.deletions,
            changes: file_diff.changes,
            previous_filename: file_diff.previous_filename.clone(),
            sha: file_diff.sha.clone(),
            patch: file_diff.patch.clone(),
            is_binary: file_diff.is_binary,
            is_full_file: true,
            local_file_path: file_diff.local_file_path.clone(),
            hunks: vec![full_hunk],
        })
    }

    pub async fn create_issue_comment(&self, owner: &str, repo: &str, number: i64, body: &str) -> ClientResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Comment body cannot be empty".to_string()));
        }
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_post(&format!("/repos/{}/{}/issues/{}/comments", o, r, number), &json!({"body": text})).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_inline_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        path: &str,
        line: i64,
        side: &str,
        body: &str,
        commit_id: Option<&str>,
        start_line: Option<i64>,
        start_side: Option<&str>,
    ) -> ClientResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Comment body cannot be empty".to_string()));
        }
        if path.trim().is_empty() {
            return Err(ClientError::Invalid("Comment file path cannot be empty".to_string()));
        }
        let (line_int, side_norm, start_int, start_side_norm) = validate_comment_line_args(line, side, start_line, start_side)?;
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        let mut commit = commit_id.unwrap_or("").to_string();
        if commit.is_empty() {
            let pr_raw = self.rest_get_json(&format!("/repos/{}/{}/pulls/{}", o, r, number), Vec::new(), None).await?;
            commit = jstr(&jobj(&pr_raw, "head"), "sha");
        }
        let mut payload = json!({
            "body": text,
            "commit_id": commit,
            "path": path,
            "line": line_int,
            "side": side_norm,
        });
        if let (Some(si), Some(ss)) = (start_int, &start_side_norm) {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("start_line".to_string(), json!(si));
                obj.insert("start_side".to_string(), json!(ss));
            }
        }
        self.rest_post(&format!("/repos/{}/{}/pulls/{}/comments", o, r, number), &payload).await
    }

    pub async fn reply_to_review_comment(&self, owner: &str, repo: &str, number: i64, comment_id: i64, body: &str) -> ClientResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Reply body cannot be empty".to_string()));
        }
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_post(
            &format!("/repos/{}/{}/pulls/{}/comments/{}/replies", o, r, number, comment_id),
            &json!({"body": text}),
        )
        .await
    }

    pub async fn reply_to_review_thread_graphql(
        &self,
        thread_id: &str,
        body: &str,
        review_id: Option<&str>,
    ) -> ClientResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Reply body cannot be empty".to_string()));
        }
        let tid = thread_id.trim();
        if tid.is_empty() || tid.chars().all(|c| c.is_ascii_digit()) {
            return Err(ClientError::Invalid("GraphQL thread node ID is required to reply".to_string()));
        }
        let mut input = json!({
            "pullRequestReviewThreadId": tid,
            "body": text,
        });
        if let Some(rid) = review_id.map(str::trim).filter(|s| !s.is_empty()) {
            input.as_object_mut().unwrap().insert("pullRequestReviewId".to_string(), json!(rid));
        }
        let gql = r#"
        mutation($input: AddPullRequestReviewThreadReplyInput!) {
          addPullRequestReviewThreadReply(input: $input) {
            comment {
              id databaseId body createdAt updatedAt url
              author { login }
              replyTo { databaseId }
              pullRequestReview { databaseId state }
            }
          }
        }
        "#;
        let data = self.graphql(gql, &json!({"input": input})).await?;
        let mut comment = data
            .get("addPullRequestReviewThreadReply")
            .and_then(|v| v.get("comment"))
            .cloned()
            .unwrap_or(json!({}));
        if let Some(obj) = comment.as_object_mut() {
            let is_pend = obj
                .get("pullRequestReview")
                .and_then(|v| v.get("state"))
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("PENDING"))
                .unwrap_or(false);
            obj.insert("is_pending".to_string(), json!(is_pend));
        }
        Ok(comment)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_review_thread_graphql(
        &self,
        review_node_id: &str,
        path: &str,
        line: i64,
        side: &str,
        body: &str,
        start_line: Option<i64>,
        start_side: Option<&str>,
    ) -> ClientResult<Value> {
        let rid = review_node_id.trim();
        if rid.is_empty() {
            return Err(ClientError::Invalid("GraphQL review node ID is required".to_string()));
        }
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Comment body cannot be empty".to_string()));
        }
        if path.trim().is_empty() {
            return Err(ClientError::Invalid("Comment file path cannot be empty".to_string()));
        }
        let (line_int, side_norm, start_int, start_side_norm) = validate_comment_line_args(line, side, start_line, start_side)?;
        let mut input = json!({
            "pullRequestReviewId": rid,
            "path": path,
            "line": line_int,
            "side": side_norm,
            "body": text,
        });
        if let (Some(si), Some(ss)) = (start_int, &start_side_norm) {
            if let Some(obj) = input.as_object_mut() {
                obj.insert("startLine".to_string(), json!(si));
                obj.insert("startSide".to_string(), json!(ss));
            }
        }
        let gql = r#"
        mutation($input: AddPullRequestReviewThreadInput!) {
          addPullRequestReviewThread(input: $input) {
            thread {
              id
              comments(first: 1) {
                nodes {
                  id databaseId body createdAt updatedAt url
                  author { login }
                  pullRequestReview { databaseId state }
                }
              }
            }
          }
        }
        "#;
        let data = self.graphql(gql, &json!({"input": input})).await?;
        let mut comment = data
            .get("addPullRequestReviewThread")
            .and_then(|v| v.get("thread"))
            .and_then(|v| v.get("comments"))
            .and_then(|v| v.get("nodes"))
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(json!({}));
        if let Some(obj) = comment.as_object_mut() {
            let is_pend = obj
                .get("pullRequestReview")
                .and_then(|v| v.get("state"))
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("PENDING"))
                .unwrap_or(true);
            obj.insert("is_pending".to_string(), json!(is_pend));
        }
        Ok(comment)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_pending_review_with_comment(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        path: &str,
        line: i64,
        side: &str,
        body: &str,
        commit_id: Option<&str>,
        start_line: Option<i64>,
        start_side: Option<&str>,
    ) -> ClientResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Comment body cannot be empty".to_string()));
        }
        if path.trim().is_empty() {
            return Err(ClientError::Invalid("Comment file path cannot be empty".to_string()));
        }
        let (line_int, side_norm, start_int, start_side_norm) = validate_comment_line_args(line, side, start_line, start_side)?;
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        let mut commit = commit_id.unwrap_or("").to_string();
        if commit.is_empty() {
            let pr_raw = self.rest_get_json(&format!("/repos/{}/{}/pulls/{}", o, r, number), Vec::new(), None).await?;
            commit = jstr(&jobj(&pr_raw, "head"), "sha");
        }
        let mut comment_entry = json!({
            "path": path,
            "line": line_int,
            "side": side_norm,
            "body": text,
        });
        if let (Some(si), Some(ss)) = (start_int, &start_side_norm) {
            if let Some(obj) = comment_entry.as_object_mut() {
                obj.insert("start_line".to_string(), json!(si));
                obj.insert("start_side".to_string(), json!(ss));
            }
        }
        let mut payload = json!({
            "comments": [comment_entry],
        });
        if !commit.is_empty() {
            payload.as_object_mut().unwrap().insert("commit_id".to_string(), json!(commit));
        }
        let mut res = self.rest_post(&format!("/repos/{}/{}/pulls/{}/reviews", o, r, number), &payload).await?;
        if let Some(obj) = res.as_object_mut() {
            obj.insert("is_pending".to_string(), json!(true));
        }
        Ok(res)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit_review(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        event: &str,
        body: &str,
        comments: Option<&[Value]>,
        commit_id: Option<&str>,
    ) -> ClientResult<Value> {
        let ev = event.trim().to_uppercase();
        if !VALID_REVIEW_EVENTS.contains(&ev.as_str()) {
            return Err(ClientError::Invalid(format!(
                "Invalid review event {}; expected one of ('COMMENT', 'APPROVE', 'REQUEST_CHANGES')",
                py_repr_str(event)
            )));
        }
        let text = body.trim().to_string();
        let mut formatted: Vec<Value> = Vec::new();
        for c in comments.unwrap_or(&[]) {
            let c_path = c.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let c_line = c.get("line").and_then(|v| v.as_i64());
            if c_path.trim().is_empty() || c_line.is_none() {
                return Err(ClientError::Invalid("Each review comment requires 'path' and 'line'".to_string()));
            }
            let c_body = c.get("body").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if c_body.is_empty() {
                continue;
            }
            let c_side = c.get("side").and_then(|v| v.as_str()).unwrap_or("RIGHT");
            let (cl, cs, csi, css) = validate_comment_line_args(
                c_line.unwrap(),
                c_side,
                c.get("start_line").and_then(|v| v.as_i64()),
                c.get("start_side").and_then(|v| v.as_str()),
            )?;
            let mut entry = json!({"path": c_path, "line": cl, "side": cs, "body": c_body});
            if let (Some(si), Some(ss)) = (csi, &css) {
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("start_line".to_string(), json!(si));
                    obj.insert("start_side".to_string(), json!(ss));
                }
            }
            formatted.push(entry);
        }
        if (ev == "COMMENT" || ev == "REQUEST_CHANGES") && text.is_empty() && formatted.is_empty() {
            return Err(ClientError::Invalid("Review body or at least one inline comment is required for COMMENT / REQUEST_CHANGES".to_string()));
        }
        let mut payload = json!({"event": ev});
        if !text.is_empty() {
            payload.as_object_mut().unwrap().insert("body".to_string(), json!(text));
        }
        if let Some(cid) = commit_id {
            if !cid.is_empty() {
                payload.as_object_mut().unwrap().insert("commit_id".to_string(), json!(cid));
            }
        }
        if !formatted.is_empty() {
            payload.as_object_mut().unwrap().insert("comments".to_string(), json!(formatted));
        }
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_post(&format!("/repos/{}/{}/pulls/{}/reviews", o, r, number), &payload).await
    }

    pub async fn submit_pending_review(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        review_id: i64,
        event: &str,
        body: &str,
    ) -> ClientResult<Value> {
        let ev = event.trim().to_uppercase();
        if !VALID_REVIEW_EVENTS.contains(&ev.as_str()) {
            return Err(ClientError::Invalid(format!(
                "Invalid review event {}; expected one of ('COMMENT', 'APPROVE', 'REQUEST_CHANGES')",
                py_repr_str(event)
            )));
        }
        let text = body.trim();
        let mut payload = json!({"event": ev});
        if !text.is_empty() {
            payload.as_object_mut().unwrap().insert("body".to_string(), json!(text));
        }
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_post(&format!("/repos/{}/{}/pulls/{}/reviews/{}/events", o, r, number, review_id), &payload)
            .await
    }

    pub async fn update_review_comment(&self, owner: &str, repo: &str, comment_id: i64, body: &str) -> ClientResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Comment body cannot be empty".to_string()));
        }
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_patch(&format!("/repos/{}/{}/pulls/comments/{}", o, r, comment_id), &json!({"body": text})).await
    }

    pub async fn update_review_comment_graphql(&self, comment_node_id: &str, body: &str) -> ClientResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Comment body cannot be empty".to_string()));
        }
        if comment_node_id.trim().is_empty() {
            return Err(ClientError::Invalid("GraphQL comment node ID is required".to_string()));
        }
        let gql = r#"
        mutation($id: ID!, $body: String!) {
          updatePullRequestReviewComment(input: { pullRequestReviewCommentId: $id, body: $body }) {
            pullRequestReviewComment { id databaseId body updatedAt }
          }
        }
        "#;
        let data = self.graphql(gql, &json!({"id": comment_node_id, "body": text})).await?;
        Ok(data
            .get("updatePullRequestReviewComment")
            .and_then(|v| v.get("pullRequestReviewComment"))
            .cloned()
            .unwrap_or(json!({})))
    }

    pub async fn delete_review_comment_graphql(&self, comment_node_id: &str) -> ClientResult<Value> {
        if comment_node_id.trim().is_empty() {
            return Err(ClientError::Invalid("GraphQL comment node ID is required".to_string()));
        }
        let gql = r#"
        mutation($id: ID!) {
          deletePullRequestReviewComment(input: { id: $id }) {
            pullRequestReviewComment { id databaseId }
          }
        }
        "#;
        let data = self.graphql(gql, &json!({"id": comment_node_id})).await?;
        Ok(data
            .get("deletePullRequestReviewComment")
            .and_then(|v| v.get("pullRequestReviewComment"))
            .cloned()
            .unwrap_or(json!({})))
    }

    pub async fn update_issue_comment(&self, owner: &str, repo: &str, comment_id: i64, body: &str) -> ClientResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Comment body cannot be empty".to_string()));
        }
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_patch(&format!("/repos/{}/{}/issues/comments/{}", o, r, comment_id), &json!({"body": text})).await
    }

    pub async fn delete_review_comment(&self, owner: &str, repo: &str, comment_id: i64) -> ClientResult<Value> {
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_delete(&format!("/repos/{}/{}/pulls/comments/{}", o, r, comment_id)).await
    }

    pub async fn delete_issue_comment(&self, owner: &str, repo: &str, comment_id: i64) -> ClientResult<Value> {
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_delete(&format!("/repos/{}/{}/issues/comments/{}", o, r, comment_id)).await
    }

    pub async fn update_review_summary(&self, owner: &str, repo: &str, number: i64, review_id: i64, body: &str) -> ClientResult<Value> {
        let text = body.trim();
        if text.is_empty() {
            return Err(ClientError::Invalid("Comment body cannot be empty".to_string()));
        }
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_put(&format!("/repos/{}/{}/pulls/{}/reviews/{}", o, r, number, review_id), &json!({"body": text})).await
    }

    pub async fn resolve_review_thread(&self, thread_id: &str, resolve: bool) -> ClientResult<Value> {
        if thread_id.is_empty() || thread_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(ClientError::Invalid("GraphQL thread node ID is required to resolve/unresolve a thread".to_string()));
        }
        let mutation_name = if resolve { "resolveReviewThread" } else { "unresolveReviewThread" };
        let gql = format!(
            "\n    mutation($threadId: ID!) {{\n      {}(input: {{ threadId: $threadId }}) {{\n        thread {{ id isResolved }}\n      }}\n    }}\n    ",
            mutation_name
        );
        let data = self.graphql(&gql, &json!({"threadId": thread_id})).await?;
        Ok(data.get(mutation_name).and_then(|v| v.get("thread")).cloned().unwrap_or(json!({})))
    }

    pub async fn update_pull_request_state(&self, owner: &str, repo: &str, number: i64, state: &str) -> ClientResult<Value> {
        let state_norm = state.trim().to_lowercase();
        if state_norm != "closed" && state_norm != "open" {
            return Err(ClientError::Invalid(format!(
                "Unsupported PR target state {}; expected 'closed' or 'open'",
                py_repr_str(state)
            )));
        }
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_patch(&format!("/repos/{}/{}/pulls/{}", o, r, number), &json!({"state": state_norm})).await
    }

    pub async fn merge_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: i64,
        merge_method: &str,
        commit_title: &str,
        commit_message: &str,
        sha: Option<&str>,
    ) -> ClientResult<Value> {
        let method_norm = {
            let t = merge_method.trim().to_lowercase();
            if t.is_empty() { "merge".to_string() } else { t }
        };
        if !VALID_MERGE_METHODS.contains(&method_norm.as_str()) {
            return Err(ClientError::Invalid(format!(
                "Unsupported merge method {}; expected one of ('merge', 'squash', 'rebase')",
                py_repr_str(merge_method)
            )));
        }
        let mut payload = json!({"merge_method": method_norm});
        if !commit_title.trim().is_empty() {
            payload.as_object_mut().unwrap().insert("commit_title".to_string(), json!(commit_title.trim()));
        }
        if !commit_message.trim().is_empty() {
            payload.as_object_mut().unwrap().insert("commit_message".to_string(), json!(commit_message.trim()));
        }
        if let Some(s) = sha {
            if !s.is_empty() {
                payload.as_object_mut().unwrap().insert("sha".to_string(), json!(s));
            }
        }
        let o = safe_segment(owner, "owner")?;
        let r = safe_segment(repo, "repo")?;
        self.rest_put(&format!("/repos/{}/{}/pulls/{}/merge", o, r, number), &payload).await
    }
}

fn parse_next_link(header: Option<&str>) -> Option<String> {
    let header = header?;
    for part in header.split(',') {
        let part = part.trim();
        if part.contains("rel=\"next\"") || part.contains("rel=next") {
            if let Some(start) = part.find('<') {
                if let Some(end) = part[start..].find('>') {
                    return Some(part[start + 1..start + end].to_string());
                }
            }
        }
    }
    None
}

fn is_hex_sha(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn decode_base64_utf8_lossy(content: &str) -> Option<String> {
    let cleaned: Vec<u8> = content.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
}

pub fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return std::path::PathBuf::from(home).join(rest).to_string_lossy().to_string();
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{TransportFuture, TransportRequest, TransportResponse};
    use std::sync::Mutex as StdMutex;

    struct FakeTransport {
        calls: StdMutex<Vec<TransportRequest>>,
    }

    impl FakeTransport {
        fn new() -> Self {
            FakeTransport { calls: StdMutex::new(Vec::new()) }
        }
        fn respond(&self, req: &TransportRequest) -> TransportResponse {
            let url = req.url.as_str();
            let body_s = req.body.as_ref().map(|b| b.to_string()).unwrap_or_default();
            let json_resp = |status: u16, v: Value| TransportResponse {
                status,
                text: if status == 204 { String::new() } else { v.to_string() },
                headers: Vec::new(),
            };
            if req.method == "DELETE" && url.contains("/pulls/comments/") {
                return json_resp(204, json!({}));
            }
            if req.method == "DELETE" && url.contains("/issues/comments/") {
                return json_resp(204, json!({}));
            }
            if req.method == "PATCH" && url.contains("/pulls/comments/") {
                return json_resp(200, json!({"id": 1001, "body": req.body.as_ref().and_then(|b| b.get("body")).cloned().unwrap_or(Value::Null)}));
            }
            if req.method == "POST" && url.ends_with("/graphql") {
                let q = req.body.as_ref().and_then(|b| b.get("query")).and_then(|v| v.as_str()).unwrap_or("");
                if q.contains("resolveReviewThread") || q.contains("unresolveReviewThread") {
                    let name = if q.contains("resolveReviewThread") { "resolveReviewThread" } else { "unresolveReviewThread" };
                    return json_resp(200, json!({"data": {name: {"thread": {"id": "PRRT_1", "isResolved": true}}}}));
                }
                if q.contains("reviewThreads") {
                    return json_resp(200, json!({"data": {"repository": {"pullRequest": {
                        "merged": false, "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "reviewDecision": null,
                        "reviews": {"nodes": []},
                        "reviewThreads": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [
                            {"id": "PRRT_1", "isResolved": false, "isOutdated": false, "path": "01.md", "line": 1, "originalLine": 1, "diffSide": "RIGHT",
                             "comments": {"nodes": [{"databaseId": 1001, "body": "note?", "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "", "url": "", "author": {"login": "vvasuki"}, "replyTo": null}]}}
                        ]}
                    }}}}));
                }
                return json_resp(200, json!({"data": {"search": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": []}}}));
            }
            if req.method == "GET" && url.ends_with("/pulls/192") {
                return json_resp(200, json!({
                    "number": 192, "title": "t", "html_url": "https://github.com/vishvAsa/mahAbhAratam/pull/192",
                    "state": "open", "draft": false, "user": {"login": "mrunaldatar"},
                    "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z", "body": "b",
                    "base": {"ref": "content", "sha": "basesha000"}, "head": {"ref": "content", "sha": "headsha111", "repo": {"full_name": "vishvAsa/mahAbhAratam"}},
                    "additions": 1, "deletions": 1, "changed_files": 1, "commits": 1, "merged": false, "mergeable": true, "mergeable_state": "clean"
                }));
            }
            if req.method == "GET" && url.ends_with("/pulls/192/files") {
                return json_resp(200, json!([{"filename": "01.md", "status": "modified", "additions": 1, "deletions": 1, "changes": 2, "sha": "abc123", "patch": "@@ -1,2 +1,2 @@\n-old line\n+new line\n context\n"}]));
            }
            if req.method == "GET" && url.ends_with("/issues/192/comments") {
                return json_resp(200, json!([]));
            }
            if req.method == "GET" && url.ends_with("/pulls/192/commits") {
                return json_resp(200, json!([{"sha": "headsha111", "html_url": "https://github.com/x/y/commit/headsha111", "commit": {"message": "subj\n\nbody", "author": {"name": "T", "date": "2026-01-01T00:00:00Z"}}, "author": {"login": "vvasuki"}, "parents": []}]));
            }
            if req.method == "POST" && url.contains("/pulls/192/comments/1001/replies") {
                assert!(body_s.contains("reply text"));
                return json_resp(201, json!({"id": 3000}));
            }
            if req.method == "POST" && url.ends_with("/issues/192/comments") {
                return json_resp(201, json!({"id": 9001, "body": "hi"}));
            }
            if req.method == "POST" && url.ends_with("/pulls/192/reviews") {
                return json_resp(200, json!({"id": 4000, "state": "COMMENT"}));
            }
            if req.method == "POST" && url.ends_with("/pulls/192/comments") {
                return json_resp(201, json!({"id": 5000}));
            }
            if req.method == "GET" && url.ends_with("/git/blobs/abc123") {
                let encoded = base64::engine::general_purpose::STANDARD.encode(b"new line\ncontext\n");
                let wrapped = format!("{}\n{}", &encoded[..8], &encoded[8..]);
                return json_resp(200, json!({"encoding": "base64", "content": wrapped}));
            }
            if req.method == "GET" && url.contains("/contents/01.md") {
                return TransportResponse {
                    status: 200,
                    text: "old line\ncontext\n".to_string(),
                    headers: Vec::new(),
                };
            }
            json_resp(404, json!({"message": format!("unhandled {} {}", req.method, url)}))
        }
    }

    impl Transport for FakeTransport {
        fn execute(&self, req: TransportRequest) -> TransportFuture<'_> {
            let resp = self.respond(&req);
            self.calls.lock().unwrap().push(req);
            Box::pin(async move { Ok(resp) })
        }
    }

    fn fake_client() -> (GitHubClient, Arc<FakeTransport>) {
        let fake = Arc::new(FakeTransport::new());
        let client = GitHubClient::with_transport(Some("tok_test".to_string()), fake.clone());
        (client, fake)
    }

    #[tokio::test]
    async fn detail_assembly_via_graphql_threads() {
        let (client, _fake) = fake_client();
        let detail = client
            .get_pull_request_detail("vishvAsa", "mahAbhAratam", 192, "grapheme", false, "none", false)
            .await
            .unwrap();
        assert_eq!(detail.summary.number, 192);
        assert_eq!(detail.review_threads.len(), 1);
        assert_eq!(detail.review_threads[0].comments[0].body, "note?");
        assert_eq!(detail.files.len(), 1);
        assert_eq!(detail.files[0].hunks.len(), 1);
        assert_eq!(detail.summary.thread_count, 1);
        assert_eq!(detail.summary.unresolved_comment_count, 1);
    }

    #[tokio::test]
    async fn mutations_hit_expected_endpoints() {
        let (client, fake) = fake_client();
        let created = client.create_issue_comment("vishvAsa", "mahAbhAratam", 192, " hi ").await.unwrap();
        assert_eq!(created.get("id").and_then(|v| v.as_i64()), Some(9001));
        let _ = client.reply_to_review_comment("vishvAsa", "mahAbhAratam", 192, 1001, "reply text").await.unwrap();
        let updated = client.update_review_comment("vishvAsa", "mahAbhAratam", 1001, "edited").await.unwrap();
        assert_eq!(updated.get("body").and_then(|v| v.as_str()), Some("edited"));
        let deleted = client.delete_review_comment("vishvAsa", "mahAbhAratam", 1001).await.unwrap();
        assert_eq!(deleted, json!({}));
        let thread = client.resolve_review_thread("PRRT_1", true).await.unwrap();
        assert_eq!(thread.get("isResolved").and_then(|v| v.as_bool()), Some(true));
        let calls = fake.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c.method == "DELETE" && c.url.contains("/pulls/comments/1001")), "delete call missing: {:?}", calls.iter().map(|c| (&c.method, &c.url)).collect::<Vec<_>>());
        assert!(calls.iter().any(|c| c.method == "POST" && c.url.contains("/pulls/192/comments/1001/replies")));
        assert!(calls.iter().any(|c| c.method == "PATCH" && c.url.contains("/pulls/comments/1001")));
    }

    #[tokio::test]
    async fn submit_review_formats_comments() {
        let (client, fake) = fake_client();
        let comments = vec![json!({"path": "01.md", "line": 1, "side": "RIGHT", "body": "draft note", "start_line": null})];
        let created = client
            .submit_review("vishvAsa", "mahAbhAratam", 192, "COMMENT", "", Some(&comments), Some("headsha111"))
            .await
            .unwrap();
        assert_eq!(created.get("id").and_then(|v| v.as_i64()), Some(4000));
        let calls = fake.calls.lock().unwrap();
        let post = calls.iter().find(|c| c.method == "POST" && c.url.ends_with("/pulls/192/reviews")).unwrap();
        let body = post.body.as_ref().unwrap();
        let sent = body.get("comments").and_then(|v| v.as_array()).unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].get("body").and_then(|v| v.as_str()), Some("draft note"));
        assert!(sent[0].get("start_line").is_none(), "null start_line must be omitted");
    }

    #[tokio::test]
    async fn get_file_full_diff_decodes_multiline_github_blob_base64() {
        assert_eq!(decode_base64_utf8_lossy("b2xk\nIGxpbmU=\n").as_deref(), Some("old line"));
        let (client, _fake) = fake_client();
        let detail = client
            .get_pull_request_detail("vishvAsa", "mahAbhAratam", 192, "grapheme", false, "none", false)
            .await
            .unwrap();
        let full = client
            .get_file_full_diff(
                "vishvAsa",
                "mahAbhAratam",
                &detail.files[0],
                "basesha000",
                "headsha111",
                "vishvAsa/mahAbhAratam",
                "grapheme",
                "none",
                false,
            )
            .await
            .unwrap();
        assert!(full.is_full_file);
        let kinds: Vec<&str> = full.hunks[0].rows.iter().map(|r| r.kind.as_str()).collect();
        assert_eq!(kinds, vec!["modify", "context"]);
    }

    #[test]
    fn safe_segment_rejects_and_encodes() {
        assert_eq!(safe_segment("vishvAsa", "owner").unwrap(), "vishvAsa");
        assert!(safe_segment("a/b", "owner").is_err());
        assert!(safe_segment("..", "repo").is_err());
        assert_eq!(safe_segment("a b", "owner").unwrap(), "a%20b");
    }
}
