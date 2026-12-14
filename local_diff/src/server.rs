//! FastAPI-equivalent web GUI routes for local_diff_san (axum).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use diff_san_shared::assets::render_html_with_shared_assets;
use diff_san_shared::diff::{VALID_DIFF_MODES, VALID_NORMALIZATIONS};
use diff_san_shared::helpers::{self, HelperError};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::core::{self, CoreError, LocalDiffSpec};

pub const TEMPLATE_HTML: &str = include_str!("../templates/local_diff.html");

pub fn load_html_template(static_mode: bool) -> String {
    let flag = if static_mode { "true" } else { "false" };
    let raw = TEMPLATE_HTML.replace("/* {{LOCAL_DIFF_STATIC_FLAG}} */ false", flag);
    render_html_with_shared_assets(&raw)
}

pub fn render_static_html() -> String {
    load_html_template(true)
}

#[derive(Debug, Clone, Deserialize)]
pub struct CompareRequest {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub left_path: Option<String>,
    #[serde(default)]
    pub right_path: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    #[serde(default = "default_rev")]
    pub rev: String,
    #[serde(default)]
    pub active_id: Option<String>,
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    #[serde(default)]
    pub open_browser_if_idle: bool,
    #[serde(default)]
    pub explicit: Option<bool>,
}

fn default_mode() -> String {
    "git_head".to_string()
}
fn default_rev() -> String {
    core::DEFAULT_REV.to_string()
}
fn default_diff_mode() -> String {
    "word".to_string()
}
fn default_normalize() -> String {
    "none".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CommitRequest {
    pub file_paths: Vec<String>,
    #[serde(default)]
    pub commit_message: String,
    #[serde(default)]
    pub push: bool,
    #[serde(default)]
    pub active_id: Option<String>,
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenPathRequest {
    pub path: String,
    #[serde(default)]
    pub line: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenGoldenDictRequest {
    pub word: String,
}

#[derive(Debug, Deserialize)]
pub struct DiffQuery {
    #[serde(default)]
    pub active_id: Option<String>,
    #[serde(default = "default_diff_mode")]
    pub diff_mode: String,
    #[serde(default = "default_normalize")]
    pub normalize: String,
    #[serde(default)]
    pub ignore_punct: bool,
    #[serde(default)]
    pub rev: Option<String>,
}

pub struct HolderInner {
    pub spec: LocalDiffSpec,
    pub explicit_spec: bool,
    pub spec_version: u64,
    pub allow_missing_committed: bool,
    pub active_sse_clients: usize,
    pub bound_url: String,
}

pub struct Holder {
    pub inner: Mutex<HolderInner>,
    pub shutdown: Arc<AtomicBool>,
}

impl Holder {
    pub fn new(spec: LocalDiffSpec, explicit_spec: bool) -> Arc<Holder> {
        Arc::new(Holder {
            inner: Mutex::new(HolderInner {
                spec,
                explicit_spec,
                spec_version: 1,
                allow_missing_committed: false,
                active_sse_clients: 0,
                bound_url: String::new(),
            }),
            shutdown: Arc::new(AtomicBool::new(false)),
        })
    }
}

fn spec_from_request(req: &CompareRequest, current: &LocalDiffSpec) -> LocalDiffSpec {
    let m_in = if req.mode.trim().is_empty() { current.mode.clone() } else { req.mode.clone() };
    let m = m_in.trim().to_lowercase();
    let rev_in = if req.rev.trim().is_empty() {
        if current.rev.trim().is_empty() { core::DEFAULT_REV.to_string() } else { current.rev.clone() }
    } else {
        req.rev.clone()
    };
    let rev = rev_in.trim().to_string();
    let rev = if rev.is_empty() { core::DEFAULT_REV.to_string() } else { rev };
    if m == "file_pair" {
        let lp = req.left_path.as_deref().unwrap_or("").trim();
        let rp = req.right_path.as_deref().unwrap_or("").trim();
        return LocalDiffSpec {
            mode: "file_pair".to_string(),
            left_path: if lp.is_empty() {
                current.left_path.clone()
            } else {
                Some(core::resolve_path(&core::expand_user(lp)).to_string_lossy().to_string())
            },
            right_path: if rp.is_empty() {
                current.right_path.clone()
            } else {
                Some(core::resolve_path(&core::expand_user(rp)).to_string_lossy().to_string())
            },
            paths: Vec::new(),
            rev,
        };
    }
    let raw_list: Vec<String> = req
        .paths
        .as_ref()
        .map(|v| v.iter().filter(|p| !p.trim().is_empty()).cloned().collect())
        .unwrap_or_default();
    if !raw_list.is_empty() {
        let resolved_list: Vec<String> = raw_list.iter().map(|raw| core::resolve_path(&core::expand_user(raw)).to_string_lossy().to_string()).collect();
        if resolved_list.len() == 1 && std::path::Path::new(&resolved_list[0]).is_dir() {
            return LocalDiffSpec { mode: "git_dir".to_string(), paths: resolved_list, rev, ..Default::default() };
        }
        return LocalDiffSpec { mode: "git_head".to_string(), paths: resolved_list, rev, ..Default::default() };
    }
    let raw_p = req.path.as_deref().unwrap_or("").trim();
    if !raw_p.is_empty() {
        let resolved = core::resolve_path(&core::expand_user(raw_p));
        if resolved.is_dir() {
            return LocalDiffSpec { mode: "git_dir".to_string(), paths: vec![resolved.to_string_lossy().to_string()], rev, ..Default::default() };
        }
        return LocalDiffSpec { mode: "git_head".to_string(), paths: vec![resolved.to_string_lossy().to_string()], rev, ..Default::default() };
    }
    LocalDiffSpec {
        mode: current.mode.clone(),
        left_path: current.left_path.clone(),
        right_path: current.right_path.clone(),
        paths: current.paths.clone(),
        rev,
    }
}

fn detail_response(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

fn core_error_response(e: &CoreError) -> Response {
    match e {
        CoreError::NotFound(m) => detail_response(StatusCode::NOT_FOUND, m),
        CoreError::Invalid(m) => detail_response(StatusCode::BAD_REQUEST, m),
    }
}

fn helper_error_response(e: &HelperError) -> Response {
    match e {
        HelperError::NotFound(m) => detail_response(StatusCode::NOT_FOUND, m),
        HelperError::Invalid(m) => detail_response(StatusCode::BAD_REQUEST, m),
        HelperError::Runtime(m) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, m),
    }
}

async fn index() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        load_html_template(false),
    )
        .into_response()
}

async fn api_meta(State(holder): State<Arc<Holder>>) -> Json<Value> {
    let g = holder.inner.lock().unwrap();
    Json(json!({
        "app": "local-diff-san",
        "supports_paths": true,
        "spec_version": g.spec_version,
        "has_active_ui": g.active_sse_clients > 0,
        "explicit_spec": g.explicit_spec,
        "spec": g.spec.to_value(),
        "diff_modes": VALID_DIFF_MODES,
        "normalizations": VALID_NORMALIZATIONS,
    }))
}

async fn api_events(State(holder): State<Arc<Holder>>) -> Response {
    let holder_get = holder.clone();
    let get_version = move || -> u64 { holder_get.inner.lock().map(|g| g.spec_version).unwrap_or(0) };
    let holder_inc = holder.clone();
    let on_connect = move || {
        if let Ok(mut g) = holder_inc.inner.lock() {
            g.active_sse_clients += 1;
        }
    };
    let holder_dec = holder.clone();
    let on_disconnect = move || {
        if let Ok(mut g) = holder_dec.inner.lock() {
            g.active_sse_clients = g.active_sse_clients.saturating_sub(1);
        }
    };
    let mut resp = helpers::version_sse_stream(
        get_version,
        holder.shutdown.clone(),
        Arc::new(on_connect),
        Arc::new(on_disconnect),
        "spec_version",
    )
    .into_response();
    resp.headers_mut().insert("Cache-Control", "no-cache".parse().unwrap());
    resp.headers_mut().insert("X-Accel-Buffering", "no".parse().unwrap());
    resp
}

async fn api_diff(State(holder): State<Arc<Holder>>, Query(q): Query<DiffQuery>) -> Response {
    let (spec, allow_missing, version) = {
        let g = holder.inner.lock().unwrap();
        let mut spec = g.spec.clone();
        if let Some(r) = &q.rev {
            if !r.trim().is_empty() {
                spec.rev = r.trim().to_string();
            }
        }
        (spec, g.allow_missing_committed, g.spec_version)
    };
    let active_id = q.active_id.clone();
    let (dm, nm, ip) = (q.diff_mode.clone(), q.normalize.clone(), q.ignore_punct);
    let result = tokio::task::spawn_blocking(move || {
        core::build_diff_workspace(&spec, active_id.as_deref(), &dm, &nm, ip, allow_missing)
    })
    .await;
    match result {
        Ok(Ok(mut res)) => {
            if let Some(obj) = res.as_object_mut() {
                obj.insert("spec_version".to_string(), json!(version));
            }
            Json(res).into_response()
        }
        Ok(Err(e)) => core_error_response(&e),
        Err(e) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn api_compare(State(holder): State<Arc<Holder>>, Json(req): Json<CompareRequest>) -> Response {
    let current = {
        let g = holder.inner.lock().unwrap();
        g.spec.clone()
    };
    let next_spec = spec_from_request(&req, &current);
    let (active_id, dm, nm, ip) = (req.active_id.clone(), req.diff_mode.clone(), req.normalize.clone(), req.ignore_punct);
    let spec_for_build = next_spec.clone();
    let result = tokio::task::spawn_blocking(move || {
        core::build_diff_workspace(&spec_for_build, active_id.as_deref(), &dm, &nm, ip, false)
    })
    .await;
    let mut res = match result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return core_error_response(&e),
        Err(e) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let mut launch_url = String::new();
    {
        let mut g = holder.inner.lock().unwrap();
        g.spec = next_spec;
        if let Some(explicit) = req.explicit {
            g.explicit_spec = explicit;
        }
        g.allow_missing_committed = false;
        g.spec_version += 1;
        let active_ui = g.active_sse_clients > 0;
        if req.open_browser_if_idle && !active_ui && !g.bound_url.is_empty() {
            launch_url = g.bound_url.clone();
        }
        if let Some(obj) = res.as_object_mut() {
            obj.insert("spec_version".to_string(), json!(g.spec_version));
            obj.insert("has_active_ui".to_string(), json!(active_ui));
        }
    }
    if !launch_url.is_empty() {
        std::thread::spawn(move || helpers::launch_browser(&launch_url));
    }
    Json(res).into_response()
}

async fn api_open_in_idea(Json(req): Json<OpenPathRequest>) -> Response {
    match helpers::open_path_in_intellij(&req.path, req.line) {
        Ok(v) => Json(v).into_response(),
        Err(e) => helper_error_response(&e),
    }
}

async fn api_open_in_vscode(Json(req): Json<OpenPathRequest>) -> Response {
    match helpers::open_path_in_vscode(&req.path, req.line) {
        Ok(v) => Json(v).into_response(),
        Err(e) => helper_error_response(&e),
    }
}

async fn api_open_in_goldendict(Json(req): Json<OpenGoldenDictRequest>) -> Response {
    match helpers::open_in_goldendict(&req.word) {
        Ok(v) => Json(v).into_response(),
        Err(e) => helper_error_response(&e),
    }
}

async fn api_commit(State(holder): State<Arc<Holder>>, Json(req): Json<CommitRequest>) -> Response {
    let file_paths = req.file_paths.clone();
    let msg = req.commit_message.clone();
    let push = req.push;
    let commit_result = tokio::task::spawn_blocking(move || core::commit_files(&file_paths, &msg, push)).await;
    let results = match commit_result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return core_error_response(&e),
        Err(e) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let (spec, active_id, dm, nm, ip) = {
        let mut g = holder.inner.lock().unwrap();
        g.allow_missing_committed = true;
        (g.spec.clone(), req.active_id.clone(), req.diff_mode.clone(), req.normalize.clone(), req.ignore_punct)
    };
    let workspace_result = tokio::task::spawn_blocking(move || {
        core::build_diff_workspace(&spec, active_id.as_deref(), &dm, &nm, ip, true)
    })
    .await;
    let mut workspace = match workspace_result {
        Ok(Ok(w)) => w,
        Ok(Err(e)) => return core_error_response(&e),
        Err(e) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let version = {
        let mut g = holder.inner.lock().unwrap();
        g.spec_version += 1;
        g.spec_version
    };
    if let Some(obj) = workspace.as_object_mut() {
        obj.insert("spec_version".to_string(), json!(version));
    }
    let push_ok = if req.push {
        results
            .iter()
            .filter(|r| r.get("committed").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false))
            .all(|r| r.get("pushed").and_then(|v| v.as_bool()).unwrap_or(false))
    } else {
        true
    };
    Json(json!({"results": results, "push_ok": push_ok, "workspace": workspace})).into_response()
}

pub fn create_router(holder: Arc<Holder>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/meta", get(api_meta))
        .route("/api/events", get(api_events))
        .route("/api/diff", get(api_diff))
        .route("/api/compare", post(api_compare))
        .route("/api/open_in_idea", post(api_open_in_idea))
        .route("/api/open_in_vscode", post(api_open_in_vscode))
        .route("/api/open_in_goldendict", post(api_open_in_goldendict))
        .route("/api/commit", post(api_commit))
        .with_state(holder)
}

pub fn compare_payload_from_spec(spec: &LocalDiffSpec, open_browser_if_idle: bool, explicit: bool) -> Value {
    if spec.mode == "file_pair" {
        return json!({
            "mode": "file_pair",
            "left_path": spec.left_path,
            "right_path": spec.right_path,
            "rev": spec.rev,
            "open_browser_if_idle": open_browser_if_idle,
            "explicit": explicit,
        });
    }
    json!({
        "mode": spec.mode,
        "paths": spec.paths,
        "rev": spec.rev,
        "open_browser_if_idle": open_browser_if_idle,
        "explicit": explicit,
    })
}

// Holder shutdown helper used by main's graceful shutdown path.
impl Holder {
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

pub fn spec_version_of(holder: &Holder) -> u64 {
    holder.inner.lock().map(|g| g.spec_version).unwrap_or(0)
}
