//! Axum web GUI mirroring `pr_review_gui.py` routes and error mapping.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use diff_san_shared::assets::render_html_with_shared_assets;
use diff_san_shared::diff::{VALID_DIFF_MODES, VALID_NORMALIZATIONS};
use diff_san_shared::helpers::{self, HelperError};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::client::{ClientError, VALID_MERGE_METHODS, VALID_REVIEW_EVENTS};
use crate::models::PullRequestDetail;
use crate::session::{PRReviewSession, SessionError};

pub const TEMPLATE_HTML: &str = include_str!("../templates/pr_review.html");

pub fn load_html_template(static_mode: bool) -> String {
    let flag = if static_mode { "true" } else { "false" };
    let mut raw = TEMPLATE_HTML.replace("/* {{PR_REVIEW_STATIC_FLAG}} */ false", flag);
    if !static_mode {
        raw = raw.replace("// {{PR_STATIC_ADAPTER_JS}}", "");
    }
    render_html_with_shared_assets(&raw)
}

pub fn render_static_html() -> String {
    load_html_template(true)
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiffOptions {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        DiffOptions { diff_mode: default_diff_mode(), normalize: default_normalize(), ignore_punct: false }
    }
}

fn default_diff_mode() -> String {
    "grapheme".to_string()
}
fn default_normalize() -> String {
    "none".to_string()
}
fn default_owner() -> String {
    crate::auth::DEFAULT_OWNER.to_string()
}
fn default_state() -> String {
    "pend_comm".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct RefreshRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    #[serde(default = "default_owner")]
    pub owner: String,
    #[serde(default = "default_state")]
    pub state: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub active_owner: Option<String>,
    #[serde(default)]
    pub active_repo: Option<String>,
    #[serde(default)]
    pub active_number: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IssueCommentRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    pub body: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InlineCommentRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    pub path: String,
    pub line: i64,
    #[serde(default = "default_side")]
    pub side: String,
    pub body: String,
    #[serde(default)]
    pub start_line: Option<i64>,
    #[serde(default)]
    pub start_side: Option<String>,
    #[serde(default)]
    pub commit_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReplyCommentRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    #[serde(default)]
    pub comment_id: i64,
    #[serde(default)]
    pub thread_id: Option<String>,
    pub body: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EditCommentBodyRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    pub body: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PendingCommentRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    pub path: String,
    pub line: i64,
    #[serde(default = "default_side")]
    pub side: String,
    pub body: String,
    #[serde(default)]
    pub start_line: Option<i64>,
    #[serde(default)]
    pub start_side: Option<String>,
    #[serde(default)]
    pub commit_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubmitReviewRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    #[serde(default = "default_event")]
    pub event: String,
    #[serde(default)]
    pub body: String,
    #[serde(default = "default_true")]
    pub include_drafts: bool,
    #[serde(default)]
    pub extra_comments: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResolveThreadRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    pub thread_id: String,
    #[serde(default = "default_true")]
    pub resolve: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PrStateRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    #[serde(default = "default_closed")]
    pub state: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MergePrRequest {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    #[serde(default = "default_merge_method")]
    pub merge_method: String,
    #[serde(default)]
    pub commit_title: String,
    #[serde(default)]
    pub commit_message: String,
    #[serde(default)]
    pub sha: Option<String>,
}

fn default_side() -> String {
    "RIGHT".to_string()
}
fn default_event() -> String {
    "COMMENT".to_string()
}
fn default_true() -> bool {
    true
}
fn default_closed() -> String {
    "closed".to_string()
}
fn default_merge_method() -> String {
    "merge".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenIdeaRequest {
    pub repo: String,
    pub path: String,
    #[serde(default)]
    pub line: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenGoldenDictRequest {
    pub word: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenBrowserRequest {
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PrsQuery {
    pub owner: Option<String>,
    pub state: Option<String>,
    pub repo: Option<String>,
    #[serde(default)]
    pub refresh: bool,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DetailQuery {
    #[serde(default)]
    pub refresh: bool,
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChangelistQuery {
    #[serde(default)]
    pub sha: String,
    #[serde(default)]
    pub refresh: bool,
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FileFullQuery {
    pub filename: String,
    #[serde(default)]
    pub commit_sha: String,
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeleteQuery {
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
}

#[derive(Clone)]
pub struct AppConfig {
    pub default_owner: String,
    pub default_state: String,
    pub default_repo: String,
    pub explicit_owner: bool,
    pub explicit_state: bool,
    pub explicit_repo: bool,
}

pub struct AppStore {
    pub session: Arc<PRReviewSession>,
    pub config: AppConfig,
    pub state_version: Arc<std::sync::atomic::AtomicU64>,
    pub active_sse_clients: Arc<AtomicUsize>,
    pub shutdown: Arc<AtomicBool>,
}

impl AppStore {
    pub fn new(session: Arc<PRReviewSession>, config: AppConfig) -> Self {
        let boot_ver = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1)
            .max(1);
        AppStore {
            session,
            config,
            state_version: Arc::new(std::sync::atomic::AtomicU64::new(boot_ver)),
            active_sse_clients: Arc::new(AtomicUsize::new(0)),
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

type ApiResult<T> = Result<T, Response>;

fn detail_response(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

fn map_session_error(e: SessionError) -> Response {
    match e {
        SessionError::Api(ClientError::Api { message, status, .. }) => {
            let st = if (400..600).contains(&status) {
                StatusCode::from_u16(status as u16).unwrap_or(StatusCode::BAD_GATEWAY)
            } else {
                StatusCode::BAD_GATEWAY
            };
            detail_response(st, &message)
        }
        SessionError::Api(ClientError::Invalid(m)) => detail_response(StatusCode::BAD_REQUEST, &m),
        SessionError::Api(ClientError::Network(m)) => {
            detail_response(StatusCode::BAD_GATEWAY, &format!("GitHub network error: {}", m))
        }
        SessionError::NotFound(m) => detail_response(StatusCode::NOT_FOUND, &m),
    }
}

fn map_helper_error(e: HelperError) -> Response {
    match e {
        HelperError::NotFound(m) => detail_response(StatusCode::NOT_FOUND, &m),
        HelperError::Invalid(m) => detail_response(StatusCode::BAD_REQUEST, &m),
        HelperError::Runtime(m) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, &m),
    }
}

trait IntoApiResult<T> {
    fn into_api(self) -> ApiResult<T>;
}
impl<T> IntoApiResult<T> for Result<T, SessionError> {
    fn into_api(self) -> ApiResult<T> {
        self.map_err(map_session_error)
    }
}

fn pr_detail_payload(_session: &PRReviewSession, detail: &PullRequestDetail) -> Value {
    detail.to_value()
}

fn pr_list_payload(
    _session: &PRReviewSession,
    owner: &str,
    state: &str,
    prs: &[crate::models::PullRequestSummary],
) -> Value {
    let mut repos: Vec<String> = prs.iter().map(|p| p.repo.clone()).filter(|r| !r.is_empty()).collect();
    repos.sort();
    repos.dedup();
    json!({
        "owner": crate::auth::normalize_owner(owner),
        "state": state,
        "total": prs.len(),
        "repos": repos,
        "prs": prs
            .iter()
            .map(|p| {
                let mut v = serde_json::to_value(p).unwrap_or(Value::Null);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("pending_draft_count".to_string(), json!(p.github_pending_comment_count));
                }
                v
            })
            .collect::<Vec<_>>(),
    })
}

async fn index() -> Response {
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
        ],
        load_html_template(false),
    )
        .into_response()
}

async fn api_meta(State(store): State<Arc<AppStore>>) -> Response {
    let auth_user = store.session.client.get_authenticated_user().await;
    Json(json!({
        "app": "pull_requests_san",
        "has_active_ui": store.active_sse_clients.load(Ordering::SeqCst) > 0,
        "default_owner": store.session.default_owner,
        "default_state": store.config.default_state,
        "default_repo": store.config.default_repo,
        "explicit_owner": store.config.explicit_owner,
        "explicit_state": store.config.explicit_state,
        "explicit_repo": store.config.explicit_repo,
        "has_token": store.session.client.token.is_some(),
        "auth_user": auth_user,
        "diff_modes": VALID_DIFF_MODES,
        "normalizations": VALID_NORMALIZATIONS,
        "review_events": VALID_REVIEW_EVENTS,
        "merge_methods": VALID_MERGE_METHODS,
        "local_org_dir": store.session.client.local_org_dir,
    }))
    .into_response()
}

async fn api_events(State(store): State<Arc<AppStore>>) -> Response {
    let inc_store = store.clone();
    let on_connect = move || {
        inc_store.active_sse_clients.fetch_add(1, Ordering::SeqCst);
    };
    let dec_store = store.clone();
    let on_disconnect = move || {
        dec_store.active_sse_clients.fetch_sub(1, Ordering::SeqCst);
    };
    let version_store = store.clone();
    let get_version = move || version_store.state_version.load(Ordering::SeqCst);
    let mut resp = helpers::version_sse_stream(get_version, store.shutdown.clone(), Arc::new(on_connect), Arc::new(on_disconnect), "version")
        .into_response();
    resp.headers_mut().insert("Cache-Control", "no-cache".parse().unwrap());
    resp.headers_mut().insert("X-Accel-Buffering", "no".parse().unwrap());
    resp
}

async fn api_prs(State(store): State<Arc<AppStore>>, Query(q): Query<PrsQuery>) -> Response {
    if let Some(limit) = q.limit {
        if !(1..=500).contains(&limit) {
            return detail_response(StatusCode::UNPROCESSABLE_ENTITY, "limit must be between 1 and 500");
        }
    }
    let owner = q.owner.clone().unwrap_or_else(|| store.config.default_owner.clone());
    let state = q.state.clone().unwrap_or_else(|| store.config.default_state.clone());
    let repo = q.repo.clone().unwrap_or_else(|| store.config.default_repo.clone());
    match store.session.list_prs(Some(&owner), &state, &repo, q.refresh, q.limit).await.into_api() {
        Ok(prs) => Json(pr_list_payload(&store.session, &owner, &state, &prs)).into_response(),
        Err(resp) => resp,
    }
}

async fn api_refresh(State(store): State<Arc<AppStore>>, Json(req): Json<RefreshRequest>) -> Response {
    let active_tuple = match (&req.active_owner, &req.active_repo, req.active_number) {
        (Some(o), Some(r), Some(n)) if !o.is_empty() && !r.is_empty() && n != 0 => Some((o.clone(), r.clone(), n)),
        _ => None,
    };
    let active_ref = active_tuple.as_ref().map(|(o, r, n)| (o.as_str(), r.as_str(), *n));
    match store
        .session
        .refresh_all(
            Some(&req.owner),
            &req.state,
            &req.repo,
            active_ref,
            &req.diff_mode,
            &req.normalize,
            req.ignore_punct,
            req.limit,
        )
        .await
        .into_api()
    {
        Ok((prs, active_detail)) => {
            let mut out = pr_list_payload(&store.session, &req.owner, &req.state, &prs);
            let active_val = active_detail
                .as_ref()
                .map(|d| pr_detail_payload(&store.session, d))
                .unwrap_or(Value::Null);
            out.as_object_mut().unwrap().insert("active_pr".to_string(), active_val);
            Json(out).into_response()
        }
        Err(resp) => resp,
    }
}

async fn api_pr_detail(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Query(q): Query<DetailQuery>,
) -> Response {
    match store
        .session
        .get_pr(&owner, &repo, number, q.refresh, &q.diff_mode, &q.normalize, q.ignore_punct)
        .await
        .into_api()
    {
        Ok(detail) => Json(pr_detail_payload(&store.session, &detail)).into_response(),
        Err(resp) => resp,
    }
}

async fn api_pr_changelist(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Query(q): Query<ChangelistQuery>,
) -> Response {
    match store
        .session
        .get_changelist(&owner, &repo, number, &q.sha, q.refresh, &q.diff_mode, &q.normalize, q.ignore_punct)
        .await
        .into_api()
    {
        Ok(entry) => Json(json!({
            "sha": entry.sha,
            "parent_sha": entry.parent_sha,
            "commit": entry.commit,
            "char_diff_mode": entry.char_diff_mode,
            "normalize": entry.normalize,
            "ignore_punct": entry.ignore_punct,
            "files": entry.files.iter().map(|f| f.to_value()).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(resp) => resp,
    }
}

async fn api_file_full(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Query(q): Query<FileFullQuery>,
) -> Response {
    match store
        .session
        .get_full_file(&owner, &repo, number, &q.filename, &q.commit_sha, &q.diff_mode, &q.normalize, q.ignore_punct)
        .await
        .into_api()
    {
        Ok(file) => Json(json!({"file": file.to_value()})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_issue_comment(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(req): Json<IssueCommentRequest>,
) -> Response {
    match store
        .session
        .submit_issue_comment(&owner, &repo, number, &req.body, &req.diff_mode, &req.normalize, req.ignore_punct)
        .await
        .into_api()
    {
        Ok((created, detail)) => Json(json!({"created": created, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_inline_comment(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(req): Json<InlineCommentRequest>,
) -> Response {
    match store
        .session
        .submit_inline_comment(
            &owner,
            &repo,
            number,
            &req.path,
            req.line,
            &req.side,
            &req.body,
            req.start_line,
            req.start_side.as_deref(),
            req.commit_id.as_deref(),
            &req.diff_mode,
            &req.normalize,
            req.ignore_punct,
        )
        .await
        .into_api()
    {
        Ok((created, detail)) => Json(json!({"created": created, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_reply(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(req): Json<ReplyCommentRequest>,
) -> Response {
    match store
        .session
        .reply_to_comment(
            &owner,
            &repo,
            number,
            req.comment_id,
            req.thread_id.as_deref(),
            &req.body,
            &req.diff_mode,
            &req.normalize,
            req.ignore_punct,
        )
        .await
        .into_api()
    {
        Ok((created, detail)) => Json(json!({"created": created, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_add_pending_comment(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(req): Json<PendingCommentRequest>,
) -> Response {
    match store
        .session
        .add_pending_comment(
            &owner,
            &repo,
            number,
            &req.path,
            req.line,
            &req.side,
            &req.body,
            req.start_line,
            req.start_side.as_deref(),
            req.commit_id.as_deref(),
            &req.diff_mode,
            &req.normalize,
            req.ignore_punct,
        )
        .await
        .into_api()
    {
        Ok((created, detail)) => Json(json!({"created": created, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_edit_review_comment(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number, comment_id)): Path<(String, String, i64, i64)>,
    Json(req): Json<EditCommentBodyRequest>,
) -> Response {
    match store
        .session
        .edit_review_comment(&owner, &repo, number, comment_id, &req.body, &req.diff_mode, &req.normalize, req.ignore_punct)
        .await
        .into_api()
    {
        Ok((updated, detail)) => Json(json!({"updated": updated, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_edit_issue_comment(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number, comment_id)): Path<(String, String, i64, i64)>,
    Json(req): Json<EditCommentBodyRequest>,
) -> Response {
    match store
        .session
        .edit_issue_comment(&owner, &repo, number, comment_id, &req.body, &req.diff_mode, &req.normalize, req.ignore_punct)
        .await
        .into_api()
    {
        Ok((updated, detail)) => Json(json!({"updated": updated, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_delete_review_comment(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number, comment_id)): Path<(String, String, i64, i64)>,
    Query(q): Query<DeleteQuery>,
) -> Response {
    match store
        .session
        .delete_review_comment(&owner, &repo, number, comment_id, &q.diff_mode, &q.normalize, q.ignore_punct)
        .await
        .into_api()
    {
        Ok((deleted, detail)) => Json(json!({"deleted": deleted, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_delete_issue_comment(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number, comment_id)): Path<(String, String, i64, i64)>,
    Query(q): Query<DeleteQuery>,
) -> Response {
    match store
        .session
        .delete_issue_comment(&owner, &repo, number, comment_id, &q.diff_mode, &q.normalize, q.ignore_punct)
        .await
        .into_api()
    {
        Ok((deleted, detail)) => Json(json!({"deleted": deleted, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_edit_review_summary(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number, review_id)): Path<(String, String, i64, i64)>,
    Json(req): Json<EditCommentBodyRequest>,
) -> Response {
    match store
        .session
        .edit_review_summary(&owner, &repo, number, review_id, &req.body, &req.diff_mode, &req.normalize, req.ignore_punct)
        .await
        .into_api()
    {
        Ok((updated, detail)) => Json(json!({"updated": updated, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_submit_review(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(req): Json<SubmitReviewRequest>,
) -> Response {
    match store
        .session
        .submit_review(
            &owner,
            &repo,
            number,
            &req.event,
            &req.body,
            req.include_drafts,
            req.extra_comments.as_deref(),
            &req.diff_mode,
            &req.normalize,
            req.ignore_punct,
        )
        .await
        .into_api()
    {
        Ok((created, detail)) => Json(json!({"created": created, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_resolve_thread(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(req): Json<ResolveThreadRequest>,
) -> Response {
    match store
        .session
        .resolve_thread(&owner, &repo, number, &req.thread_id, req.resolve, &req.diff_mode, &req.normalize, req.ignore_punct)
        .await
        .into_api()
    {
        Ok((thread, detail)) => Json(json!({"thread": thread, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_pr_state(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(req): Json<PrStateRequest>,
) -> Response {
    match store
        .session
        .set_pr_state(&owner, &repo, number, &req.state, &req.diff_mode, &req.normalize, req.ignore_punct)
        .await
        .into_api()
    {
        Ok((updated, detail)) => Json(json!({"updated": updated, "pr": pr_detail_payload(&store.session, &detail)})).into_response(),
        Err(resp) => resp,
    }
}

async fn api_merge_pr(
    State(store): State<Arc<AppStore>>,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(req): Json<MergePrRequest>,
) -> Response {
    match store
        .session
        .merge_pr(
            &owner,
            &repo,
            number,
            &req.merge_method,
            &req.commit_title,
            &req.commit_message,
            req.sha.as_deref(),
            &req.diff_mode,
            &req.normalize,
            req.ignore_punct,
        )
        .await
        .into_api()
    {
        Ok((merged, detail)) => {
            let did_merge = merged.get("merged").and_then(|v| v.as_bool()).unwrap_or(false);
            let local_org_dir = store.session.client.local_org_dir.clone();
            let scheduled = did_merge
                && helpers::schedule_local_git_pull(local_org_dir.as_deref(), &owner, &repo, helpers::LOCAL_PULL_DELAY_SECONDS);
            Json(json!({
                "merged": merged,
                "pr": pr_detail_payload(&store.session, &detail),
                "local_pull_scheduled": scheduled,
            }))
            .into_response()
        }
        Err(resp) => resp,
    }
}

async fn api_open_in_idea(
    State(store): State<Arc<AppStore>>,
    Json(req): Json<OpenIdeaRequest>,
) -> Response {
    let Some(org_dir) = store.session.client.local_org_dir.clone() else {
        return detail_response(StatusCode::BAD_REQUEST, "Local org directory is not configured");
    };
    match helpers::open_local_file_in_intellij(&org_dir, &req.repo, &req.path, req.line) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_helper_error(e),
    }
}

async fn api_open_in_goldendict(Json(req): Json<OpenGoldenDictRequest>) -> Response {
    match helpers::open_in_goldendict(&req.word) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_helper_error(e),
    }
}

async fn api_open_in_browser(Json(req): Json<OpenBrowserRequest>) -> Response {
    match helpers::open_url_in_browser(&req.url) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_helper_error(e),
    }
}

pub fn create_router(store: Arc<AppStore>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/meta", get(api_meta))
        .route("/api/events", get(api_events))
        .route("/api/prs", get(api_prs))
        .route("/api/refresh", post(api_refresh))
        .route("/api/pr/{owner}/{repo}/{number}", get(api_pr_detail))
        .route("/api/pr/{owner}/{repo}/{number}/changelist", get(api_pr_changelist))
        .route("/api/pr/{owner}/{repo}/{number}/file_full", get(api_file_full))
        .route("/api/pr/{owner}/{repo}/{number}/issue_comment", post(api_issue_comment))
        .route("/api/pr/{owner}/{repo}/{number}/inline_comment", post(api_inline_comment))
        .route("/api/pr/{owner}/{repo}/{number}/pending_comment", post(api_add_pending_comment))
        .route("/api/pr/{owner}/{repo}/{number}/reply", post(api_reply))
        .route("/api/pr/{owner}/{repo}/{number}/review_comment/{comment_id}", patch(api_edit_review_comment))
        .route("/api/pr/{owner}/{repo}/{number}/review_comment/{comment_id}", delete(api_delete_review_comment))
        .route("/api/pr/{owner}/{repo}/{number}/issue_comment/{comment_id}", patch(api_edit_issue_comment))
        .route("/api/pr/{owner}/{repo}/{number}/issue_comment/{comment_id}", delete(api_delete_issue_comment))
        .route("/api/pr/{owner}/{repo}/{number}/review_summary/{review_id}", put(api_edit_review_summary))
        .route("/api/pr/{owner}/{repo}/{number}/review", post(api_submit_review))
        .route("/api/pr/{owner}/{repo}/{number}/resolve_thread", post(api_resolve_thread))
        .route("/api/pr/{owner}/{repo}/{number}/state", post(api_pr_state))
        .route("/api/pr/{owner}/{repo}/{number}/merge", post(api_merge_pr))
        .route("/api/open_in_idea", post(api_open_in_idea))
        .route("/api/open_in_goldendict", post(api_open_in_goldendict))
        .route("/api/open_in_browser", post(api_open_in_browser))
        .with_state(store)
}

#[cfg(test)]
mod tests {
    use super::{create_router, load_html_template, AppConfig, AppStore};
    use crate::client::GitHubClient;
    use crate::session::PRReviewSession;
    use crate::transport::{Transport, TransportFuture, TransportRequest, TransportResponse};
    use serde_json::{json, Value};
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    struct ServerMockTransport {
        issue_comments: Mutex<Vec<Value>>,
        pending_comments: Mutex<Vec<Value>>,
    }

    impl ServerMockTransport {
        fn new() -> Self {
            Self {
                issue_comments: Mutex::new(Vec::new()),
                pending_comments: Mutex::new(Vec::new()),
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

    impl Transport for ServerMockTransport {
        fn execute<'a>(&'a self, req: TransportRequest) -> TransportFuture<'a> {
            Box::pin(async move {
                let url = req.url.as_str();
                let method = req.method.as_str();
                if method == "POST" && url.ends_with("/issues/1/comments") {
                    let body = req.body.as_ref().and_then(|b| b.get("body")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let mut list = self.issue_comments.lock().unwrap();
                    let item = json!({
                        "id": 700 + list.len() as i64,
                        "user": {"login": "vvasuki"},
                        "body": body,
                        "created_at": "2026-12-15T00:00:00Z",
                        "updated_at": "2026-12-15T00:00:00Z",
                        "html_url": "https://github.com/o/r/pull/1#issuecomment-700"
                    });
                    list.push(item.clone());
                    return Ok(Self::resp(201, item));
                }
                if method == "POST" && url.ends_with("/pulls/1/reviews") {
                    let body = req.body.as_ref().and_then(|b| b.get("comments")).and_then(|v| v.as_array()).and_then(|a| a.first()).and_then(|c| c.get("body")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let mut pends = self.pending_comments.lock().unwrap();
                    pends.push(json!({
                        "id": "PRRC_801",
                        "databaseId": 801,
                        "body": body,
                        "createdAt": "2026-12-16T00:00:00Z",
                        "updatedAt": "",
                        "url": "",
                        "author": {"login": "vvasuki"},
                        "replyTo": null,
                        "pullRequestReview": {"databaseId": 88, "state": "PENDING"}
                    }));
                    return Ok(Self::resp(200, json!({"id": 88, "node_id": "PRR_88", "state": "PENDING"})));
                }
                if method == "POST" && url.ends_with("/graphql") {
                    let q = req.body.as_ref().and_then(|b| b.get("query")).and_then(|v| v.as_str()).unwrap_or("");
                    if q.contains("reviewThreads") {
                        let pends = self.pending_comments.lock().unwrap().clone();
                        let (reviews, threads) = if pends.is_empty() {
                            (json!([]), json!([]))
                        } else {
                            (
                                json!([{"id": "PRR_88", "databaseId": 88, "state": "PENDING", "body": "", "submittedAt": "", "url": "", "author": {"login": "vvasuki"}}]),
                                json!([{"id": "PRRT_801", "isResolved": false, "isOutdated": false, "path": "a.md", "line": 1, "originalLine": 1, "diffSide": "RIGHT", "comments": {"nodes": pends}}]),
                            )
                        };
                        return Ok(Self::resp(200, json!({"data": {"repository": {"pullRequest": {
                            "merged": false, "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "reviewDecision": null,
                            "reviews": {"nodes": reviews},
                            "reviewThreads": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": threads}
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
                    return Ok(Self::resp(200, Value::Array(self.issue_comments.lock().unwrap().clone())));
                }
                if method == "GET" && url.ends_with("/pulls/1/commits") {
                    return Ok(Self::resp(200, json!([])));
                }
                Ok(Self::resp(200, json!({})))
            })
        }
    }

    #[tokio::test]
    async fn http_draft_edit_and_issue_comment_roundtrip() {
        let client = Arc::new(GitHubClient::with_transport(
            Some("tok".to_string()),
            Arc::new(ServerMockTransport::new()),
        ));
        let session = Arc::new(PRReviewSession::new(client, "o"));
        let store = Arc::new(AppStore::new(
            session,
            AppConfig {
                default_owner: "o".to_string(),
                default_state: "pend_comm".to_string(),
                default_repo: String::new(),
                explicit_owner: false,
                explicit_state: false,
                explicit_repo: false,
            },
        ));
        let app = create_router(store);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http = reqwest::Client::new();
        let base = format!("http://{}", addr);
        let add_resp: Value = http
            .post(format!("{}/api/pr/o/r/1/pending_comment", base))
            .json(&json!({"path": "a.md", "line": 1, "side": "RIGHT", "body": "initial pending on github"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(add_resp["created"]["is_pending"].as_bool(), Some(true));
        assert_eq!(add_resp["pr"]["summary"]["github_pending_comment_count"].as_i64(), Some(1));
        assert_eq!(
            add_resp["pr"]["review_threads"][0]["comments"][0]["body"].as_str(),
            Some("initial pending on github")
        );

        let post_resp: Value = http
            .post(format!("{}/api/pr/o/r/1/issue_comment", base))
            .json(&json!({"body": "saved before switch"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(post_resp["pr"]["issue_comments"][0]["body"].as_str(), Some("saved before switch"));

        srv.abort();
    }

    #[test]
    fn pr_review_html_js_supports_draft_navigation_and_passes_node_check() {
        let html = load_html_template(false);
        assert!(html.contains(".thread-box, .thread-comment, .draft-chip"));
        assert!(html.contains("/pending_comment"));
        assert!(!html.contains("Pending (local)"));
        assert!(!html.contains("github-pending-chip"));
        assert!(html.contains("Alt+D / Alt+Shift+D for unresolved &amp; draft"));

        if let Ok(node) = which_node() {
            let start = html.rfind("<script>").expect("<script> tag");
            let rest = &html[start + "<script>".len()..];
            let end = rest.find("</script>").expect("</script> tag");
            let js = &rest[..end];
            let tmp = std::env::temp_dir().join("pr_review_check.js");
            std::fs::write(&tmp, js).unwrap();
            let out = Command::new(&node).arg("--check").arg(&tmp).output().unwrap();
            let _ = std::fs::remove_file(&tmp);
            assert!(
                out.status.success(),
                "node --check failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );

            // Behavioral test: draft edit save closes edit box & cross-PR save does not clobber active PR.
            let stripped_init = js.replacen("\ninit();", "\n// init disabled for test", 1);
            let harness = format!(
                r#"
const assert = require("node:assert/strict");
const vm = require("node:vm");
const elements = new Map();
function makeEl(id, extra = {{}}) {{
  const el = {{
    id, value: "", textContent: "", innerHTML: "", title: "", disabled: false,
    style: {{}}, dataset: {{}}, classList: {{ toggle() {{}}, add() {{}}, remove() {{}}, contains() {{ return false; }} }},
    querySelectorAll() {{ return []; }}, querySelector() {{ return null; }}, scrollIntoView() {{}}, focus() {{}},
    setSelectionRange() {{}}, ...extra
  }};
  elements.set(id, el);
  return el;
}}
for (const id of ["ownerInput","stateSelect","repoSelect","prSearchInput","diffModeSelect","normalizeSelect","ignorePunctChk","singlePaneChk","changedOnlyChk","wrapLinesChk","fontPxInput","prContainer","fileList","prList","prCountLabel","fileCountLabel","statusText","errorBanner","headerPrActions","bgTaskQueue","commentNavCount","commentNavBtn"]) {{
  makeEl(id);
}}
const document = {{
  getElementById: (id) => elements.get(id) || null,
  querySelectorAll: () => [],
  querySelector: () => null,
  addEventListener() {{}},
  documentElement: {{ style: {{ setProperty() {{}} }} }},
}};
const sandbox = {{
  console, URLSearchParams, Set, Map, JSON, Math, Number, String, Array, Object, Boolean, Error, Promise, Date, encodeURIComponent,
  document,
  window: {{ addEventListener() {{}}, location: {{ protocol: "http:", search: "", href: "http://127.0.0.1:8770/" }} }},
  localStorage: {{ getItem: () => null, setItem() {{}} }},
  setTimeout, clearTimeout,
}};
vm.createContext(sandbox);
vm.runInContext({code_json}, sandbox);

(async () => {{
  let pendingResolve = null;
  sandbox.apiJson = (url, opts) => {{
    if (url.endsWith("/review_comment/801") && opts && opts.method === "PATCH") {{
      const parsed = JSON.parse(opts.body);
      return Promise.resolve({{
        updated: {{ id: 801, body: parsed.body }},
        pr: {{
          summary: {{ owner: "o", repo: "r", number: 2, repo_full_name: "o/r", state: "open", title: "PR2" }},
          files: [], issue_comments: [], reviews: [{{ id: 88, state: "PENDING", author: "vvasuki", body: "" }}],
          review_threads: [{{ id: "PRRT_801", path: "a.md", line: 1, side: "RIGHT", is_resolved: false, is_outdated: false, is_pending: true, comments: [{{ id: 801, is_pending: true, body: parsed.body }}] }}],
          commits: [], commits_count: 0, conflicts: []
        }},
      }});
    }}
    if (url.endsWith("/1/issue_comment")) {{
      return new Promise((resolve) => {{ pendingResolve = resolve; }});
    }}
    if (url.endsWith("/2/reply")) {{
      const parsed = JSON.parse(opts.body);
      if (parsed.body === "fail me") {{
        return Promise.reject(new Error("GitHub API HTTP 422: Failed reply"));
      }}
      return Promise.resolve({{
        created: {{ id: 910 }},
        pr: {{
          summary: {{ owner: "o", repo: "r", number: 2, repo_full_name: "o/r", state: "open", title: "PR2" }},
          files: [], issue_comments: [], reviews: [],
          review_threads: [{{ id: "PRRT_1", path: "a.md", line: 1, side: "RIGHT", is_resolved: false, is_outdated: false, comments: [{{ id: 901, body: "root" }}, {{ id: 910, body: parsed.body }}] }}],
          commits: [], commits_count: 0, conflicts: []
        }}
      }});
    }}
    if (url === "/api/refresh") {{
      return Promise.resolve({{ prs: [], repos: [], active_pr: null }});
    }}
    throw new Error("unexpected apiJson call: " + url);
  }};

  // 1. Pending review comment edit saves cleanly and clears activeCommentEdit.
  vm.runInContext(`
    activePrKey = {{ owner: "o", repo: "r", number: 2 }};
    activePrData = {{
      summary: {{ owner: "o", repo: "r", number: 2, repo_full_name: "o/r", state: "open", title: "PR2", author: "v", base_ref: "main", head_ref: "feat", additions: 1, deletions: 0, url: "https://github.com/o/r/pull/2" }},
      files: [], issue_comments: [], reviews: [{{ id: 88, state: "PENDING", author: "vvasuki", body: "" }}],
      review_threads: [{{ id: "PRRT_801", path: "a.md", line: 1, side: "RIGHT", is_resolved: false, is_outdated: false, is_pending: true, comments: [{{ id: 801, is_pending: true, body: "old pending" }}] }}],
      commits: [], commits_count: 0, conflicts: []
    }};
    startEditComment("review_comment", "801", "inline");
  `, sandbox);
  makeEl("commentEditInput", {{ value: "updated pending text" }});
  makeEl("commentEditError");
  makeEl("saveCommentEditBtn");
  assert.ok(vm.runInContext("activeCommentEdit !== null", sandbox));
  await sandbox.saveEditComment();
  assert.equal(vm.runInContext("activeCommentEdit", sandbox), null);
  assert.equal(vm.runInContext("activePrData.review_threads[0].comments[0].body", sandbox), "updated pending text");

  // 2. Saving in PR 1 while switching to PR 2 must NOT overwrite PR 2's activePrData or draft box.
  vm.runInContext(`
    activePrKey = {{ owner: "o", repo: "r", number: 1 }};
    activePrData = {{ summary: {{ owner: "o", repo: "r", number: 1, repo_full_name: "o/r", state: "open" }}, files: [], issue_comments: [], reviews: [], review_threads: [], commits: [], commits_count: 0, conflicts: [] }};
  `, sandbox);
  const reviewBox = makeEl("prReviewBody", {{ value: "comment for PR1" }});
  const submitProm = sandbox.submitIssueComment();
  assert.ok(pendingResolve, "issue_comment request should be in flight");
  vm.runInContext(`
    activePrKey = {{ owner: "o", repo: "r", number: 2 }};
    activePrData = {{ summary: {{ owner: "o", repo: "r", number: 2, repo_full_name: "o/r", state: "open", title: "PR2" }}, files: [], issue_comments: [], reviews: [], review_threads: [], commits: [], commits_count: 0, conflicts: [] }};
    prReviewDraftText = "typing in PR2";
  `, sandbox);
  reviewBox.value = "typing in PR2";
  pendingResolve({{
    created: {{ id: 1 }},
    pr: {{ summary: {{ owner: "o", repo: "r", number: 1, repo_full_name: "o/r", state: "open", title: "PR1" }}, files: [], issue_comments: [{{ id: 1, body: "comment for PR1" }}], reviews: [], review_threads: [], commits: [], commits_count: 0, conflicts: [] }}
  }});
  await submitProm;
  assert.equal(vm.runInContext("activePrData.summary.number", sandbox), 2);
  assert.equal(vm.runInContext("prReviewDraftText", sandbox), "typing in PR2");
  assert.equal(reviewBox.value, "typing in PR2");

  // 3. Clear pending review summary clears draft text and textarea.
  vm.runInContext(`prReviewDraftText = "pending summary";`, sandbox);
  reviewBox.value = "pending summary";
  sandbox.clearReviewSummary();
  assert.equal(vm.runInContext("prReviewDraftText", sandbox), "");
  assert.equal(reviewBox.value, "");

  // 4. Comment reply shows inline errors (empty / API error) and posts comment_id, thread_id, body.
  vm.runInContext(`
    activePrKey = {{ owner: "o", repo: "r", number: 2 }};
    activePrData = {{ summary: {{ owner: "o", repo: "r", number: 2, repo_full_name: "o/r", state: "open", title: "PR2" }}, files: [], issue_comments: [], reviews: [], review_threads: [{{ id: "PRRT_1", path: "a.md", line: 1, side: "RIGHT", is_resolved: false, is_outdated: false, comments: [{{ id: 901, body: "root" }}] }}], commits: [], commits_count: 0, conflicts: [] }};
    threadRegistry = [{{ id: "PRRT_1", comments: [{{ id: 901, body: "root" }}] }}];
  `, sandbox);
  const replyInp = makeEl("replyInput_0", {{ value: "" }});
  const replyErr = makeEl("replyError_0", {{ style: {{ display: "none" }} }});
  const replyBtn = makeEl("replyBtn_0", {{ textContent: "Reply" }});
  await sandbox.submitReplyIdx(0);
  assert.equal(replyErr.textContent, "Reply body cannot be empty.");
  assert.equal(replyErr.style.display, "block");

  replyInp.value = "fail me";
  await sandbox.submitReplyIdx(0);
  assert.equal(replyErr.textContent, "GitHub API HTTP 422: Failed reply");
  assert.equal(replyInp.value, "fail me");
  assert.equal(replyBtn.disabled, false);
  assert.equal(replyBtn.textContent, "Reply");

  replyInp.value = "my thread reply";
  await sandbox.submitReplyIdx(0);
  assert.equal(vm.runInContext("activePrData.review_threads[0].comments.length", sandbox), 2);
  assert.equal(vm.runInContext("activePrData.review_threads[0].comments[1].body", sandbox), "my thread reply");

  // 5. Auto-refresh runs every 5 minutes when tab is inactive (even if select/textarea was focused or activity was recent),
  //    but never interrupts unsaved typed replies or active focused editing.
  replyInp.value = "";
  const stateSel = makeEl("stateSelect", {{ value: "pend_comm", tagName: "SELECT" }});
  makeEl("ownerInput", {{ value: "vishvAsa" }});
  sandbox.document.activeElement = stateSel;
  sandbox.document.hidden = false;
  sandbox.document.visibilityState = "visible";
  sandbox.document.hasFocus = () => true;
  const baseNow = Date.now();
  vm.runInContext(`
    _prBackendReady = true;
    _autoRefreshInFlight = false;
    _lastUserActivityAt = ${{baseNow - 10000}};
    _lastGithubRefreshAt = ${{baseNow - (5 * 60 * 1000 + 1000)}};
  `, sandbox);
  // Active tab + focused + recent activity => should NOT auto-refresh.
  assert.equal(sandbox.shouldAutoRefreshPrFromGithub(baseNow), false);

  // Inactive tab (hidden) => SHOULD auto-refresh at 5 min even with stateSelect focused and recent activity!
  sandbox.document.hidden = true;
  sandbox.document.visibilityState = "hidden";
  assert.equal(sandbox.shouldAutoRefreshPrFromGithub(baseNow), true);

  // Also when window simply loses focus while visible => SHOULD auto-refresh at 5 min!
  sandbox.document.hidden = false;
  sandbox.document.visibilityState = "visible";
  sandbox.document.hasFocus = () => false;
  assert.equal(sandbox.shouldAutoRefreshPrFromGithub(baseNow), true);

  // If user has typed an unsaved inline reply => must NOT auto-refresh even when tab is inactive.
  const origQsa = sandbox.document.querySelectorAll;
  sandbox.document.querySelectorAll = (sel) => sel.includes("reply-input") ? [{{ value: "unsaved reply" }}] : origQsa(sel);
  assert.equal(sandbox.shouldAutoRefreshPrFromGithub(baseNow), false);
  sandbox.document.querySelectorAll = origQsa;

  // Triggering maybeAutoRefreshFromGithub updates _lastGithubRefreshAt and calls /api/refresh.
  sandbox.document.hidden = true;
  sandbox.document.visibilityState = "hidden";
  const refreshed = await sandbox.maybeAutoRefreshFromGithub(baseNow);
  assert.equal(refreshed, true);
  assert.equal(sandbox.shouldAutoRefreshPrFromGithub(baseNow + 60000), false);

  // 6. Pending count reflects GitHub-side PENDING review comments.
  vm.runInContext(`
    activePrKey = {{ owner: "o", repo: "r", number: 370 }};
    activePrData = {{
      summary: {{ owner: "o", repo: "r", number: 370, repo_full_name: "o/r", state: "open", title: "PR370" }},
      files: [], issue_comments: [], reviews: [{{ id: 77, state: "PENDING", author: "vvasuki", body: "" }}],
      review_threads: [
        {{ id: "PRRT_1", is_resolved: false, is_pending: true, comments: [{{ id: 1, is_pending: true, body: "p1" }}] }},
        {{ id: "PRRT_2", is_resolved: false, is_pending: true, comments: [{{ id: 2, is_pending: true, body: "p2" }}] }}
      ],
      commits: [], commits_count: 0, conflicts: []
    }};
  `, sandbox);
  assert.equal(sandbox.countGithubPendingComments(vm.runInContext("activePrData.review_threads", sandbox)), 2);
  assert.equal(sandbox.getPrSummaryPendingCount({{ owner: "o", repo: "r", number: 370 }}), 2);
}})().catch((e) => {{ console.error(e); process.exit(1); }});
"#,
                code_json = serde_json::to_string(&stripped_init).unwrap(),
            );
            let h_tmp = std::env::temp_dir().join("pr_review_behavior_test.js");
            std::fs::write(&h_tmp, harness).unwrap();
            let b_out = Command::new(&node).arg(&h_tmp).output().unwrap();
            let _ = std::fs::remove_file(&h_tmp);
            assert!(
                b_out.status.success(),
                "JS behavior test failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&b_out.stdout),
                String::from_utf8_lossy(&b_out.stderr)
            );
        }
    }

    fn which_node() -> Result<String, ()> {
        for p in ["node", "/usr/bin/node", "/usr/local/bin/node"] {
            if Command::new(p).arg("--version").output().map(|o| o.status.success()).unwrap_or(false) {
                return Ok(p.to_string());
            }
        }
        Err(())
    }
}

