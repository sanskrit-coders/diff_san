//! Axum web GUI for reviewing Vedic accent fix suggestions (`pada_svara`).
//! Rust port of `pada_svara/review_gui.py`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use diff_san_shared::helpers::{self, HelperError};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::review::{
    self, norm_str, ReviewError, ReviewItem, ReviewState, ScanData, DEFAULT_HUGO_BASE_DIR,
};

pub const TEMPLATE_HTML: &str = include_str!("../templates/pada_svara.html");
pub const DEFAULT_PORT: u16 = 8765;

pub fn load_rendered_html() -> &'static str {
    TEMPLATE_HTML
}

pub fn discover_vedah_dirs(vishvasa_root: Option<&Path>) -> Vec<String> {
    let base = match vishvasa_root {
        Some(p) => p.to_path_buf(),
        None => helpers::home_dir()
            .unwrap_or_default()
            .join("gitland/vishvAsa"),
    };
    if !base.is_dir() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut repos: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("vedAH"))
                    .unwrap_or(false)
        })
        .collect();
    repos.sort();
    let mut found = Vec::new();
    for repo in repos {
        for sub in ["static", "content"] {
            let cand = repo.join(sub);
            if cand.is_dir() {
                found.push(cand.to_string_lossy().to_string());
            }
        }
    }
    found
}

pub fn suggest_dirs(query: &str, vishvasa_root: Option<&Path>, limit: usize) -> Vec<String> {
    let roots = discover_vedah_dirs(vishvasa_root);
    let q_raw = query.trim();
    if q_raw.is_empty() {
        return roots.into_iter().take(limit).collect();
    }
    let q_exp = helpers::expand_user_path(q_raw);
    let mut disk_hits: Vec<String> = Vec::new();
    if q_exp.is_dir() {
        if let Ok(rd) = fs::read_dir(&q_exp) {
            let mut kids: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && !p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n.starts_with('.'))
                            .unwrap_or(false)
                })
                .collect();
            kids.sort();
            for c in kids {
                disk_hits.push(c.to_string_lossy().to_string());
            }
        }
    } else if let Some(parent) = q_exp.parent() {
        if parent.is_dir() {
            let prefix = q_exp
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_lowercase();
            if let Ok(rd) = fs::read_dir(parent) {
                let mut kids: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_dir()
                            && p.file_name()
                                .and_then(|n| n.to_str())
                                .map(|n| {
                                    !n.starts_with('.') && n.to_lowercase().starts_with(&prefix)
                                })
                                .unwrap_or(false)
                    })
                    .collect();
                kids.sort();
                for c in kids {
                    disk_hits.push(c.to_string_lossy().to_string());
                }
            }
        }
    }

    let tokens: Vec<String> = q_exp
        .to_string_lossy()
        .to_lowercase()
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect();
    let matching_roots: Vec<String> = roots
        .iter()
        .filter(|r| tokens.iter().all(|tok| r.to_lowercase().contains(tok.as_str())))
        .cloned()
        .collect();

    let mut ordered: Vec<String> = Vec::new();
    for item in disk_hits
        .iter()
        .chain(matching_roots.iter())
        .chain(roots.iter())
    {
        if !ordered.contains(item) {
            ordered.push(item.clone());
            if ordered.len() >= limit {
                break;
            }
        }
    }
    ordered
}

#[derive(Clone)]
struct SubstituteBackup {
    file_path: String,
    orig_txt: String,
    post_txt: String,
    anchor_item: ReviewItem,
    anchor_id: String,
    removed: Vec<(usize, ReviewItem)>,
    prev_decisions: HashMap<String, String>,
    prev_overrides: HashMap<String, bool>,
}

pub struct StoreInner {
    pub initial_dir: Option<String>,
    pub cache_dir: String,
    pub default_n: usize,
    pub scan_data: Option<ScanData>,
    pub idx_by_id: HashMap<String, usize>,
    pub state: ReviewState,
    pub scan_version: u64,
    substitute_backups: HashMap<String, SubstituteBackup>,
    substitute_backup_order: Vec<String>,
    sub_seq: usize,
    pub active_sse_clients: usize,
    pub bound_url: Option<String>,
}

pub struct SessionStore {
    pub inner: Mutex<StoreInner>,
    pub shutdown: Arc<AtomicBool>,
}

impl SessionStore {
    pub fn new(
        initial_dir: Option<&str>,
        default_n: usize,
        cache_dir: Option<&str>,
    ) -> Result<Arc<Self>, ReviewError> {
        let cdir = cache_dir
            .map(|s| s.to_string())
            .unwrap_or_else(review::default_review_cache_dir);
        let store = Arc::new(Self {
            inner: Mutex::new(StoreInner {
                initial_dir: initial_dir.map(|s| s.to_string()),
                cache_dir: cdir,
                default_n,
                scan_data: None,
                idx_by_id: HashMap::new(),
                state: ReviewState::default(),
                scan_version: 0,
                substitute_backups: HashMap::new(),
                substitute_backup_order: Vec::new(),
                sub_seq: 0,
                active_sse_clients: 0,
                bound_url: None,
            }),
            shutdown: Arc::new(AtomicBool::new(false)),
        });
        if let Some(d) = initial_dir {
            if Path::new(d).is_dir() {
                store.load_dir(d)?;
            }
        }
        Ok(store)
    }

    pub fn load_dir(&self, dir_path: &str) -> Result<(), ReviewError> {
        let abs_d = norm_str(&helpers::expand_user_path(dir_path).to_string_lossy());
        let data = review::scan_directory(&abs_d)?;
        let cache_dir = self.inner.lock().unwrap().cache_dir.clone();
        let st = review::load_review_state(&abs_d, &cache_dir);
        let mut g = self.inner.lock().unwrap();
        let idx_by_id: HashMap<String, usize> = data
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| (it.item_id.clone(), i))
            .collect();
        g.scan_data = Some(data);
        g.idx_by_id = idx_by_id;
        g.state = st;
        g.substitute_backups.clear();
        g.substitute_backup_order.clear();
        g.scan_version += 1;
        Ok(())
    }
}

fn refresh_git_statuses(inner: &mut StoreInner) {
    let Some(scan) = inner.scan_data.as_mut() else {
        return;
    };
    let mut file_statuses: HashMap<String, String> = HashMap::new();
    let mut repo_staged: HashMap<String, Vec<String>> = HashMap::new();
    for rr in &scan.repo_roots {
        let (smap, staged) = review::get_git_status_map(rr);
        file_statuses.extend(smap);
        repo_staged.insert(rr.clone(), staged);
    }
    scan.file_statuses = file_statuses;
    scan.repo_staged = repo_staged;
}

fn summary_payload(inner: &mut StoreInner) -> Value {
    let StoreInner {
        scan_data, state, ..
    } = inner;
    let Some(scan) = scan_data.as_mut() else {
        return json!({
            "dir_path": Value::Null,
            "total_items": 0,
            "counts": {"pending": 0, "accept": 0, "reject": 0, "with_feedback": 0},
            "files": [],
            "marked_files": [],
            "repo_staged": {},
        });
    };
    let mut c_pending = 0usize;
    let mut c_accept = 0usize;
    let mut c_reject = 0usize;
    let mut c_with_fb = 0usize;
    for it in &scan.items {
        let d = state
            .decisions
            .get(&it.item_id)
            .map(|s| s.as_str())
            .unwrap_or("pending");
        if !it.existing_feedback.is_empty() {
            c_with_fb += 1;
            if d == "accept" {
                c_accept += 1;
            } else if d == "reject" {
                c_reject += 1;
            }
        } else {
            match d {
                "accept" => c_accept += 1,
                "reject" => c_reject += 1,
                _ => c_pending += 1,
            }
        }
    }
    let files = review::compute_file_summaries(scan, state);
    let marked: Vec<String> = files
        .iter()
        .filter(|f| f["marked"].as_bool().unwrap_or(false))
        .filter_map(|f| f["file_path"].as_str().map(|s| s.to_string()))
        .collect();
    json!({
        "dir_path": scan.dir_path,
        "total_items": scan.items.len(),
        "counts": {
            "pending": c_pending,
            "accept": c_accept,
            "reject": c_reject,
            "with_feedback": c_with_fb,
        },
        "files": files,
        "marked_files": marked,
        "repo_staged": scan.repo_staged,
    })
}

fn vp_block_key(it: &ReviewItem) -> (String, usize) {
    let fp = norm_str(it.vp_file.as_deref().unwrap_or(&it.display_file));
    let c_idx = if it
        .vp_file
        .as_deref()
        .map(|p| p.contains("/vishvAsa-prastutiH/"))
        .unwrap_or(false)
    {
        0
    } else {
        it.cluster_idx
    };
    (fp, c_idx)
}

fn vp_block_pending_counts(inner: &StoreInner) -> HashMap<(String, usize), usize> {
    let Some(scan) = inner.scan_data.as_ref() else {
        return HashMap::new();
    };
    let mut counts: HashMap<(String, usize), usize> = HashMap::new();
    for it in &scan.items {
        let dec = inner
            .state
            .decisions
            .get(&it.item_id)
            .map(|s| s.as_str())
            .unwrap_or("pending");
        if dec == "pending" && it.existing_feedback.is_empty() {
            *counts.entry(vp_block_key(it)).or_insert(0) += 1;
        }
    }
    counts
}

fn apply_decisions_batch(
    inner: &mut StoreInner,
    target_pairs: &[(usize, String)],
    sync_prefills: bool,
) -> Result<(usize, Vec<Value>), ReviewError> {
    let (hugo_base_dir, dir_path) = {
        let scan = inner
            .scan_data
            .as_ref()
            .ok_or_else(|| ReviewError::Invalid("No directory loaded".to_string()))?;
        (scan.hugo_base_dir.clone(), scan.dir_path.clone())
    };
    let mut touched = 0usize;
    let mut previous_states = Vec::with_capacity(target_pairs.len());
    for (idx, dec) in target_pairs {
        let (item_id, rel_files) = {
            let scan = inner.scan_data.as_ref().unwrap();
            let it = &scan.items[*idx];
            (it.item_id.clone(), it.relevant_files.clone())
        };
        let prev_dec = inner
            .state
            .decisions
            .get(&item_id)
            .cloned()
            .unwrap_or_else(|| "pending".to_string());
        previous_states.push(json!({"item_id": item_id, "decision": prev_dec}));

        {
            let scan = inner.scan_data.as_mut().unwrap();
            review::apply_vp_decision_for_item(
                &mut scan.items,
                *idx,
                dec,
                sync_prefills,
                &hugo_base_dir,
                Some(&dir_path),
            )?;
        }
        inner.state.decisions.insert(item_id, dec.clone());
        for rf in rel_files {
            inner.state.file_overrides.remove(&rf);
        }
        touched += 1;
    }
    refresh_git_statuses(inner);
    review::save_review_state(&dir_path, &inner.state, &inner.cache_dir);
    Ok((touched, previous_states))
}

fn infer_line_for_file(file_path: &Path, line: Option<i64>, needle: Option<&str>) -> Option<i64> {
    if let Some(l) = line {
        if l >= 1 {
            return Some(l);
        }
    }
    let clean_needle = needle.map(|s| s.trim()).filter(|s| !s.is_empty())?;
    let txt = fs::read_to_string(file_path).ok()?;
    let lines: Vec<&str> = txt.lines().collect();
    for (idx, ln) in lines.iter().enumerate() {
        if ln.contains(clean_needle) {
            return Some((idx + 1) as i64);
        }
    }
    if let Some(first_ln) = clean_needle.lines().map(|p| p.trim()).find(|p| !p.is_empty()) {
        for (idx, ln) in lines.iter().enumerate() {
            if ln.contains(first_ln) {
                return Some((idx + 1) as i64);
            }
        }
    }
    None
}

// ---------- Request / Error helpers ----------

fn err_resp(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": detail.into() }))).into_response()
}

fn map_review_err(e: ReviewError) -> Response {
    match e {
        ReviewError::NotFound(m) => err_resp(StatusCode::NOT_FOUND, m),
        ReviewError::Invalid(m) => err_resp(StatusCode::BAD_REQUEST, m),
        ReviewError::Runtime(m) => err_resp(StatusCode::BAD_REQUEST, m),
    }
}

fn map_helper_err(e: HelperError) -> Response {
    match e {
        HelperError::NotFound(m) => err_resp(StatusCode::NOT_FOUND, m),
        HelperError::Invalid(m) => err_resp(StatusCode::BAD_REQUEST, m),
        HelperError::Runtime(m) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, m),
    }
}

#[derive(Deserialize)]
struct ScanRequest {
    dir_path: String,
    #[serde(default)]
    open_browser_if_idle: bool,
}

#[derive(Deserialize)]
struct DecisionRequest {
    item_id: String,
    decision: String,
    #[serde(default = "default_true")]
    sync_prefills: bool,
}

#[derive(Deserialize)]
struct FileAcceptRequest {
    file_path: String,
    #[serde(default = "default_accept")]
    decision: String,
    #[serde(default = "default_true")]
    sync_prefills: bool,
}

#[derive(Deserialize)]
struct AcceptAllRequest {
    item_id: String,
    #[serde(default = "default_true")]
    sync_prefills: bool,
}

#[derive(Deserialize)]
struct RestoreDecisionEntry {
    item_id: String,
    decision: String,
}

#[derive(Deserialize)]
struct RestoreDecisionsRequest {
    states: Vec<RestoreDecisionEntry>,
    #[serde(default = "default_true")]
    sync_prefills: bool,
}

#[derive(Deserialize)]
struct FileMarkRequest {
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default)]
    file_paths: Option<Vec<String>>,
    #[serde(default)]
    marked: Option<bool>,
}

#[derive(Deserialize)]
struct FeedbackRequest {
    item_id: String,
    feedback_text: String,
    #[serde(default = "default_auto")]
    target_mode: String,
    #[serde(default = "default_true")]
    sync_prefills: bool,
}

#[derive(Deserialize)]
struct SubmitRequest {
    item_id: String,
    #[serde(default = "default_pending")]
    decision: String,
    #[serde(default)]
    feedback_text: String,
    #[serde(default = "default_auto")]
    target_mode: String,
    #[serde(default = "default_true")]
    sync_prefills: bool,
}

#[derive(Deserialize)]
struct SubstituteRkRequest {
    item_id: String,
    #[serde(default = "default_true")]
    sync_prefills: bool,
}

#[derive(Deserialize)]
struct UndoSubstituteRequest {
    backup_id: String,
    #[serde(default = "default_true")]
    sync_prefills: bool,
}

#[derive(Deserialize)]
struct CommitRequest {
    file_paths: Vec<String>,
    #[serde(default = "default_commit_msg")]
    commit_message: String,
    #[serde(default)]
    push: bool,
}

#[derive(Deserialize)]
struct OpenEditorRequest {
    file_path: String,
    #[serde(default)]
    line: Option<i64>,
    #[serde(default)]
    needle: Option<String>,
}

#[derive(Deserialize)]
struct OpenGoldenDictRequest {
    word: String,
}

fn default_true() -> bool {
    true
}
fn default_accept() -> String {
    "accept".to_string()
}
fn default_auto() -> String {
    "auto".to_string()
}
fn default_pending() -> String {
    "pending".to_string()
}
fn default_commit_msg() -> String {
    "Review accepted accent fix suggestions".to_string()
}

// ---------- Route handlers ----------

async fn index() -> Html<&'static str> {
    Html(load_rendered_html())
}

async fn api_presets(State(store): State<Arc<SessionStore>>) -> Json<Value> {
    let presets = discover_vedah_dirs(None);
    let g = store.inner.lock().unwrap();
    let cur_dir = g
        .scan_data
        .as_ref()
        .map(|s| s.dir_path.clone())
        .or_else(|| g.initial_dir.clone())
        .unwrap_or_default();
    Json(json!({
        "app": "pada_svara",
        "presets": presets,
        "default_n": g.default_n,
        "current_dir": cur_dir,
        "scan_version": g.scan_version,
        "has_active_ui": g.active_sse_clients > 0,
    }))
}

async fn api_events(State(store): State<Arc<SessionStore>>) -> Response {
    let inc = store.clone();
    let on_connect = move || {
        if let Ok(mut g) = inc.inner.lock() {
            g.active_sse_clients += 1;
        }
    };
    let dec = store.clone();
    let on_disconnect = move || {
        if let Ok(mut g) = dec.inner.lock() {
            g.active_sse_clients = g.active_sse_clients.saturating_sub(1);
        }
    };
    let gs = store.clone();
    let get_version = move || -> u64 { gs.inner.lock().map(|g| g.scan_version).unwrap_or(0) };
    let mut resp = helpers::version_sse_stream(
        get_version,
        store.shutdown.clone(),
        Arc::new(on_connect),
        Arc::new(on_disconnect),
        "version",
    )
    .into_response();
    resp.headers_mut()
        .insert("Cache-Control", "no-cache".parse().unwrap());
    resp.headers_mut()
        .insert("X-Accel-Buffering", "no".parse().unwrap());
    resp
}

async fn api_dir_suggest(Query(params): Query<HashMap<String, String>>) -> Json<Value> {
    let q = params.get("q").map(|s| s.as_str()).unwrap_or("");
    Json(json!({ "suggestions": suggest_dirs(q, None, 30) }))
}

async fn api_browse(State(store): State<Arc<SessionStore>>) -> Json<Value> {
    let cur = {
        let g = store.inner.lock().unwrap();
        g.scan_data
            .as_ref()
            .map(|s| s.dir_path.clone())
            .or_else(|| g.initial_dir.clone())
    };
    let picked = tokio::task::spawn_blocking(move || {
        helpers::pick_directory_dialog(
            cur.as_deref(),
            "Select Directory — pada_svara",
            Some(DEFAULT_HUGO_BASE_DIR),
        )
    })
    .await
    .ok()
    .flatten();
    Json(json!({ "dir_path": picked }))
}

async fn api_scan(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<ScanRequest>,
) -> Response {
    if let Err(e) = store.load_dir(&req.dir_path) {
        return map_review_err(e);
    }
    let (mut payload, should_open, open_url) = {
        let mut g = store.inner.lock().unwrap();
        let mut payload = summary_payload(&mut g);
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("scan_version".to_string(), json!(g.scan_version));
        }
        let should_open = req.open_browser_if_idle && g.active_sse_clients == 0 && g.bound_url.is_some();
        let open_url = g.bound_url.clone();
        (payload, should_open, open_url)
    };
    if should_open {
        if let Some(u) = open_url {
            std::thread::spawn(move || helpers::launch_browser(&u));
        }
    }
    let _ = &mut payload;
    Json(payload).into_response()
}

#[derive(Deserialize)]
struct ItemsQuery {
    #[serde(default = "default_page")]
    page: usize,
    #[serde(default = "default_page_size")]
    page_size: usize,
    #[serde(default = "default_n_ctx")]
    n_context: usize,
    #[serde(default)]
    file_filter: String,
    #[serde(default = "default_all")]
    git_filter: String,
    #[serde(default = "default_all")]
    status_filter: String,
    #[serde(default = "default_all")]
    kind_filter: String,
    #[serde(default)]
    search: String,
}
fn default_page() -> usize {
    1
}
fn default_page_size() -> usize {
    25
}
fn default_n_ctx() -> usize {
    3
}
fn default_all() -> String {
    "all".to_string()
}

async fn api_items(
    State(store): State<Arc<SessionStore>>,
    Query(q): Query<ItemsQuery>,
) -> Json<Value> {
    let page = q.page.max(1);
    let page_size = q.page_size.clamp(1, 200);
    let n_context = q.n_context.min(30);
    let mut g = store.inner.lock().unwrap();
    let summary = summary_payload(&mut g);
    let Some(scan) = g.scan_data.as_ref() else {
        return Json(json!({
            "summary": summary,
            "filtered_total": 0,
            "page": 1,
            "total_pages": 1,
            "items": [],
        }));
    };

    let search_q = q.search.trim().to_lowercase();
    let mut matched_indices: Vec<usize> = Vec::new();
    for (idx, it) in scan.items.iter().enumerate() {
        if !q.file_filter.is_empty()
            && q.file_filter != it.display_file
            && !it.relevant_files.contains(&q.file_filter)
            && !it.host_files.contains(&q.file_filter)
        {
            continue;
        }
        if q.kind_filter != "all" && it.kind != q.kind_filter {
            continue;
        }
        let dec = g
            .state
            .decisions
            .get(&it.item_id)
            .map(|s| s.as_str())
            .unwrap_or("pending");
        if q.status_filter == "has_feedback" {
            if it.existing_feedback.is_empty() {
                continue;
            }
        } else if q.status_filter == "pending" {
            if dec != "pending" || !it.existing_feedback.is_empty() {
                continue;
            }
        } else if q.status_filter != "all" && dec != q.status_filter {
            continue;
        }
        if q.git_filter != "all" {
            let any_dirty = it
                .relevant_files
                .iter()
                .any(|rf| scan.file_statuses.get(rf).map(|s| s.as_str()).unwrap_or("clean") != "clean");
            if q.git_filter == "dirty" && !any_dirty {
                continue;
            }
            if q.git_filter == "clean" && any_dirty {
                continue;
            }
        }
        if !search_q.is_empty() {
            let mut hay = String::new();
            for s in [
                it.rel_path.as_str(),
                it.vp_file.as_deref().unwrap_or(""),
                it.pp_file.as_deref().unwrap_or(""),
                it.parallel_rk_file.as_deref().unwrap_or(""),
                it.vp_raw_body.as_str(),
                it.parallel_rk_text.as_str(),
                it.pp_line_core.as_str(),
                it.vp_sug_old.as_str(),
                it.vp_sug_new.as_str(),
                it.existing_feedback.as_str(),
            ] {
                hay.push_str(s);
                hay.push('\n');
            }
            for hf in &it.host_files {
                hay.push_str(hf);
                hay.push('\n');
            }
            if !hay.to_lowercase().contains(&search_q) {
                continue;
            }
        }
        matched_indices.push(idx);
    }

    let block_counts = vp_block_pending_counts(&g);
    let total = matched_indices.len();
    let total_pages = 1.max((total + page_size - 1) / page_size);
    let clamped_page = page.min(total_pages);
    let s_idx = (clamped_page - 1) * page_size;
    let e_idx = total.min(s_idx + page_size);
    let scan = g.scan_data.as_ref().unwrap();
    let mut page_items = Vec::with_capacity(e_idx.saturating_sub(s_idx));
    for &idx in &matched_indices[s_idx..e_idx] {
        let it = &scan.items[idx];
        let dec = g
            .state
            .decisions
            .get(&it.item_id)
            .map(|s| s.as_str())
            .unwrap_or("pending");
        let mut obj = it.to_json(n_context, dec, &scan.file_statuses, Some(&scan.hugo_base_dir));
        let pending_cnt = block_counts.get(&vp_block_key(it)).copied().unwrap_or(0);
        if let Some(m) = obj.as_object_mut() {
            m.insert("vp_block_pending_count".to_string(), json!(pending_cnt));
        }
        page_items.push(obj);
    }

    Json(json!({
        "summary": summary,
        "filtered_total": total,
        "page": clamped_page,
        "page_size": page_size,
        "total_pages": total_pages,
        "items": page_items,
    }))
}

async fn api_submit(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<SubmitRequest>,
) -> Response {
    if !matches!(req.decision.as_str(), "pending" | "accept" | "reject") {
        return err_resp(StatusCode::BAD_REQUEST, format!("Invalid decision: {}", req.decision));
    }
    let mut g = store.inner.lock().unwrap();
    let Some(&idx) = g.idx_by_id.get(&req.item_id) else {
        return err_resp(StatusCode::NOT_FOUND, "Review item not found");
    };
    let (hugo_base_dir, dir_path, rel_files) = {
        let Some(scan) = g.scan_data.as_ref() else {
            return err_resp(StatusCode::NOT_FOUND, "Review item not found");
        };
        (
            scan.hugo_base_dir.clone(),
            scan.dir_path.clone(),
            scan.items[idx].relevant_files.clone(),
        )
    };
    let res = {
        let scan = g.scan_data.as_mut().unwrap();
        match review::submit_review_item(
            &mut scan.items,
            idx,
            &req.decision,
            &req.feedback_text,
            &req.target_mode,
            req.sync_prefills,
            &hugo_base_dir,
            Some(&dir_path),
        ) {
            Ok(v) => v,
            Err(e) => return map_review_err(e),
        }
    };
    g.state.decisions.insert(req.item_id.clone(), req.decision.clone());
    for rf in rel_files {
        g.state.file_overrides.remove(&rf);
    }
    refresh_git_statuses(&mut g);
    review::save_review_state(&dir_path, &g.state, &g.cache_dir);

    let block_counts = vp_block_pending_counts(&g);
    let mut it_dict = {
        let scan = g.scan_data.as_ref().unwrap();
        let it = &scan.items[idx];
        let mut obj = it.to_json(3, &req.decision, &scan.file_statuses, Some(&scan.hugo_base_dir));
        let pending_cnt = block_counts.get(&vp_block_key(it)).copied().unwrap_or(0);
        if let Some(m) = obj.as_object_mut() {
            m.insert("vp_block_pending_count".to_string(), json!(pending_cnt));
        }
        obj
    };
    let _ = &mut it_dict;
    let summary = summary_payload(&mut g);
    let mut out = res.as_object().cloned().unwrap_or_default();
    out.insert("item".to_string(), it_dict);
    out.insert("summary".to_string(), summary);
    Json(Value::Object(out)).into_response()
}

async fn api_decision(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<DecisionRequest>,
) -> Response {
    if !matches!(req.decision.as_str(), "pending" | "accept" | "reject") {
        return err_resp(StatusCode::BAD_REQUEST, format!("Invalid decision: {}", req.decision));
    }
    let mut g = store.inner.lock().unwrap();
    let Some(&idx) = g.idx_by_id.get(&req.item_id) else {
        return err_resp(StatusCode::NOT_FOUND, "Review item not found");
    };
    let (hugo_base_dir, dir_path, rel_files) = {
        let Some(scan) = g.scan_data.as_ref() else {
            return err_resp(StatusCode::NOT_FOUND, "Review item not found");
        };
        (
            scan.hugo_base_dir.clone(),
            scan.dir_path.clone(),
            scan.items[idx].relevant_files.clone(),
        )
    };
    let res = {
        let scan = g.scan_data.as_mut().unwrap();
        match review::apply_vp_decision_for_item(
            &mut scan.items,
            idx,
            &req.decision,
            req.sync_prefills,
            &hugo_base_dir,
            Some(&dir_path),
        ) {
            Ok(v) => v,
            Err(e) => return map_review_err(e),
        }
    };
    g.state.decisions.insert(req.item_id.clone(), req.decision.clone());
    for rf in rel_files {
        g.state.file_overrides.remove(&rf);
    }
    refresh_git_statuses(&mut g);
    review::save_review_state(&dir_path, &g.state, &g.cache_dir);
    let summary = summary_payload(&mut g);
    let mut out = res.as_object().cloned().unwrap_or_default();
    out.insert("summary".to_string(), summary);
    out.insert("item_id".to_string(), json!(req.item_id));
    out.insert("decision".to_string(), json!(req.decision));
    Json(Value::Object(out)).into_response()
}

async fn api_file_accept_all(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<FileAcceptRequest>,
) -> Response {
    if !matches!(req.decision.as_str(), "pending" | "accept" | "reject") {
        return err_resp(StatusCode::BAD_REQUEST, format!("Invalid decision: {}", req.decision));
    }
    let norm_f = norm_str(&req.file_path);
    let mut g = store.inner.lock().unwrap();
    let targets: Vec<(usize, String)> = {
        let Some(scan) = g.scan_data.as_ref() else {
            return err_resp(StatusCode::BAD_REQUEST, "No directory loaded");
        };
        scan.items
            .iter()
            .enumerate()
            .filter(|(_, it)| norm_f == it.display_file || it.relevant_files.contains(&norm_f))
            .map(|(i, _)| (i, req.decision.clone()))
            .collect()
    };
    match apply_decisions_batch(&mut g, &targets, req.sync_prefills) {
        Ok((touched, previous_states)) => Json(json!({
            "touched": touched,
            "previous_states": previous_states,
            "summary": summary_payload(&mut g),
        }))
        .into_response(),
        Err(e) => map_review_err(e),
    }
}

async fn api_accept_all(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<AcceptAllRequest>,
) -> Response {
    let mut g = store.inner.lock().unwrap();
    let Some(&anchor_idx) = g.idx_by_id.get(&req.item_id) else {
        return err_resp(StatusCode::NOT_FOUND, "Review item not found");
    };
    let targets: Vec<(usize, String)> = {
        let Some(scan) = g.scan_data.as_ref() else {
            return err_resp(StatusCode::NOT_FOUND, "Review item not found");
        };
        let target_key = vp_block_key(&scan.items[anchor_idx]);
        scan.items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                vp_block_key(it) == target_key
                    && g.state
                        .decisions
                        .get(&it.item_id)
                        .map(|s| s.as_str())
                        .unwrap_or("pending")
                        == "pending"
                    && it.existing_feedback.is_empty()
            })
            .map(|(i, _)| (i, "accept".to_string()))
            .collect()
    };
    match apply_decisions_batch(&mut g, &targets, req.sync_prefills) {
        Ok((touched, previous_states)) => Json(json!({
            "touched": touched,
            "previous_states": previous_states,
            "summary": summary_payload(&mut g),
        }))
        .into_response(),
        Err(e) => map_review_err(e),
    }
}

async fn api_restore_decisions(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<RestoreDecisionsRequest>,
) -> Response {
    for st in &req.states {
        if !matches!(st.decision.as_str(), "pending" | "accept" | "reject") {
            return err_resp(StatusCode::BAD_REQUEST, format!("Invalid decision: {}", st.decision));
        }
    }
    let mut g = store.inner.lock().unwrap();
    if g.scan_data.is_none() {
        return err_resp(StatusCode::BAD_REQUEST, "No directory loaded");
    }
    let targets: Vec<(usize, String)> = req
        .states
        .iter()
        .filter_map(|st| {
            g.idx_by_id
                .get(&st.item_id)
                .map(|&idx| (idx, st.decision.clone()))
        })
        .collect();
    match apply_decisions_batch(&mut g, &targets, req.sync_prefills) {
        Ok((touched, _)) => Json(json!({
            "touched": touched,
            "summary": summary_payload(&mut g),
        }))
        .into_response(),
        Err(e) => map_review_err(e),
    }
}

async fn api_substitute_rk(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<SubstituteRkRequest>,
) -> Response {
    let mut g = store.inner.lock().unwrap();
    let Some(&anchor_idx) = g.idx_by_id.get(&req.item_id) else {
        return err_resp(StatusCode::NOT_FOUND, "Review item not found");
    };
    let (anchor, hugo_base_dir, dir_path) = {
        let Some(scan) = g.scan_data.as_ref() else {
            return err_resp(StatusCode::NOT_FOUND, "Review item not found");
        };
        (
            scan.items[anchor_idx].clone(),
            scan.hugo_base_dir.clone(),
            scan.dir_path.clone(),
        )
    };
    let target_key = vp_block_key(&anchor);
    let res = match review::substitute_canonical_rk_for_item(
        &anchor,
        req.sync_prefills,
        &hugo_base_dir,
        Some(&dir_path),
    ) {
        Ok(v) => v,
        Err(e) => return map_review_err(e),
    };

    let mut removed: Vec<(usize, ReviewItem)> = Vec::new();
    let mut kept: Vec<ReviewItem> = Vec::new();
    {
        let scan = g.scan_data.as_mut().unwrap();
        for (i, it) in scan.items.drain(..).enumerate() {
            if vp_block_key(&it) == target_key {
                removed.push((i, it));
            } else {
                kept.push(it);
            }
        }
        scan.items = kept;
    }
    let new_idx_map: HashMap<String, usize> = g
        .scan_data
        .as_ref()
        .unwrap()
        .items
        .iter()
        .enumerate()
        .map(|(i, it)| (it.item_id.clone(), i))
        .collect();
    g.idx_by_id = new_idx_map;

    let fp = res["file_path"].as_str().unwrap_or("").to_string();
    {
        let scan = g.scan_data.as_mut().unwrap();
        *scan.substituted_counts.entry(fp.clone()).or_insert(0) += removed.len();
    }

    let mut prev_decisions = HashMap::new();
    for (_, it) in &removed {
        if let Some(d) = g.state.decisions.remove(&it.item_id) {
            prev_decisions.insert(it.item_id.clone(), d);
        }
    }
    let mut prev_overrides = HashMap::new();
    for rf in &anchor.relevant_files {
        if let Some(ov) = g.state.file_overrides.remove(rf) {
            prev_overrides.insert(rf.clone(), ov);
        }
    }

    g.sub_seq += 1;
    let backup_id = format!("sub_{}", g.sub_seq);
    let sub_ids: Vec<String> = removed.iter().map(|(_, it)| it.item_id.clone()).collect();
    g.substitute_backups.insert(
        backup_id.clone(),
        SubstituteBackup {
            file_path: fp.clone(),
            orig_txt: res["orig_txt"].as_str().unwrap_or("").to_string(),
            post_txt: res["post_txt"].as_str().unwrap_or("").to_string(),
            anchor_item: anchor.clone(),
            anchor_id: anchor.item_id.clone(),
            removed,
            prev_decisions,
            prev_overrides,
        },
    );
    g.substitute_backup_order.push(backup_id.clone());
    while g.substitute_backup_order.len() > 25 {
        let stale = g.substitute_backup_order.remove(0);
        g.substitute_backups.remove(&stale);
    }

    refresh_git_statuses(&mut g);
    review::save_review_state(&dir_path, &g.state, &g.cache_dir);
    let summary = summary_payload(&mut g);
    Json(json!({
        "backup_id": backup_id,
        "file_path": fp,
        "canonical_url": res["canonical_url"],
        "substituted_item_ids": sub_ids,
        "edited_files": res["edited_files"],
        "refreshed_hosts": res["refreshed_hosts"],
        "summary": summary,
    }))
    .into_response()
}

async fn api_undo_substitute(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<UndoSubstituteRequest>,
) -> Response {
    let mut g = store.inner.lock().unwrap();
    let (hugo_base_dir, dir_path) = {
        let Some(scan) = g.scan_data.as_ref() else {
            return err_resp(StatusCode::BAD_REQUEST, "No directory loaded");
        };
        (scan.hugo_base_dir.clone(), scan.dir_path.clone())
    };
    let Some(backup) = g.substitute_backups.get(&req.backup_id).cloned() else {
        return err_resp(StatusCode::NOT_FOUND, "Substitution backup not found");
    };
    if let Err(e) = review::restore_substituted_canonical_rk(
        &backup.file_path,
        &backup.orig_txt,
        &backup.post_txt,
        &backup.anchor_item,
        req.sync_prefills,
        &hugo_base_dir,
        Some(&dir_path),
    ) {
        return map_review_err(e);
    }

    let mut removed_sorted = backup.removed.clone();
    removed_sorted.sort_by_key(|(i, _)| *i);
    let restored_ids: Vec<String> = removed_sorted.iter().map(|(_, it)| it.item_id.clone()).collect();
    {
        let scan = g.scan_data.as_mut().unwrap();
        for (orig_idx, it) in removed_sorted {
            let pos = orig_idx.min(scan.items.len());
            scan.items.insert(pos, it);
        }
        let rem_n = scan
            .substituted_counts
            .get(&backup.file_path)
            .copied()
            .unwrap_or(0)
            .saturating_sub(backup.removed.len());
        if rem_n > 0 {
            scan.substituted_counts.insert(backup.file_path.clone(), rem_n);
        } else {
            scan.substituted_counts.remove(&backup.file_path);
        }
    }
    let new_idx_map: HashMap<String, usize> = g
        .scan_data
        .as_ref()
        .unwrap()
        .items
        .iter()
        .enumerate()
        .map(|(i, it)| (it.item_id.clone(), i))
        .collect();
    g.idx_by_id = new_idx_map;

    g.state.decisions.extend(backup.prev_decisions);
    g.state.file_overrides.extend(backup.prev_overrides);
    g.substitute_backups.remove(&req.backup_id);
    g.substitute_backup_order.retain(|id| id != &req.backup_id);

    refresh_git_statuses(&mut g);
    review::save_review_state(&dir_path, &g.state, &g.cache_dir);
    let summary = summary_payload(&mut g);
    Json(json!({
        "restored_item_ids": restored_ids,
        "focus_item_id": backup.anchor_id,
        "summary": summary,
    }))
    .into_response()
}

async fn api_file_mark(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<FileMarkRequest>,
) -> Response {
    let raw_paths: Vec<String> = if let Some(fps) = req.file_paths {
        fps
    } else if let Some(fp) = req.file_path {
        vec![fp]
    } else {
        Vec::new()
    };
    if raw_paths.is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, "No file_path or file_paths provided");
    }
    let mut g = store.inner.lock().unwrap();
    let Some(dir_path) = g.scan_data.as_ref().map(|s| s.dir_path.clone()) else {
        return err_resp(StatusCode::BAD_REQUEST, "No directory loaded");
    };
    for fp in raw_paths {
        let norm_f = norm_str(&fp);
        match req.marked {
            None => {
                g.state.file_overrides.remove(&norm_f);
            }
            Some(b) => {
                g.state.file_overrides.insert(norm_f, b);
            }
        }
    }
    review::save_review_state(&dir_path, &g.state, &g.cache_dir);
    Json(json!({ "summary": summary_payload(&mut g) })).into_response()
}

async fn api_feedback(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<FeedbackRequest>,
) -> Response {
    let mut g = store.inner.lock().unwrap();
    let Some(&idx) = g.idx_by_id.get(&req.item_id) else {
        return err_resp(StatusCode::NOT_FOUND, "Review item not found");
    };
    let (hugo_base_dir, dir_path, rel_files) = {
        let Some(scan) = g.scan_data.as_ref() else {
            return err_resp(StatusCode::NOT_FOUND, "Review item not found");
        };
        (
            scan.hugo_base_dir.clone(),
            scan.dir_path.clone(),
            scan.items[idx].relevant_files.clone(),
        )
    };
    let res = {
        let scan = g.scan_data.as_mut().unwrap();
        match review::insert_feedback_for_item(
            &mut scan.items,
            idx,
            &req.feedback_text,
            &req.target_mode,
            req.sync_prefills,
            &hugo_base_dir,
            Some(&dir_path),
        ) {
            Ok(v) => v,
            Err(e) => return map_review_err(e),
        }
    };
    for rf in rel_files {
        g.state.file_overrides.remove(&rf);
    }
    refresh_git_statuses(&mut g);
    review::save_review_state(&dir_path, &g.state, &g.cache_dir);
    let dec = g
        .state
        .decisions
        .get(&req.item_id)
        .cloned()
        .unwrap_or_else(|| "pending".to_string());
    let summary = summary_payload(&mut g);
    let mut out = res.as_object().cloned().unwrap_or_default();
    out.insert("decision".to_string(), json!(dec));
    out.insert("summary".to_string(), summary);
    Json(Value::Object(out)).into_response()
}

async fn api_diff(Query(params): Query<HashMap<String, String>>) -> Response {
    let Some(fp) = params.get("file_path") else {
        return err_resp(StatusCode::BAD_REQUEST, "Missing file_path");
    };
    if !Path::new(fp).is_file() {
        return err_resp(StatusCode::NOT_FOUND, format!("File not found: {}", fp));
    }
    Json(json!({ "file_path": fp, "diff": review::get_file_diff(fp) })).into_response()
}

async fn api_open_in_idea(Json(req): Json<OpenEditorRequest>) -> Response {
    let resolved = helpers::expand_user_path(&req.file_path);
    if !resolved.is_file() {
        return err_resp(
            StatusCode::NOT_FOUND,
            format!("File not found: {}", req.file_path),
        );
    }
    let line = infer_line_for_file(&resolved, req.line, req.needle.as_deref());
    match helpers::open_path_in_intellij(&resolved.to_string_lossy(), line) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_helper_err(e),
    }
}

async fn api_open_in_vscode(Json(req): Json<OpenEditorRequest>) -> Response {
    let resolved = helpers::expand_user_path(&req.file_path);
    if !resolved.is_file() {
        return err_resp(
            StatusCode::NOT_FOUND,
            format!("File not found: {}", req.file_path),
        );
    }
    let line = infer_line_for_file(&resolved, req.line, req.needle.as_deref());
    match helpers::open_path_in_vscode(&resolved.to_string_lossy(), line) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_helper_err(e),
    }
}

async fn api_open_in_goldendict(Json(req): Json<OpenGoldenDictRequest>) -> Response {
    match helpers::open_in_goldendict(&req.word) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_helper_err(e),
    }
}

async fn api_commit(
    State(store): State<Arc<SessionStore>>,
    Json(req): Json<CommitRequest>,
) -> Response {
    if req.file_paths.is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, "No files selected for committing");
    }
    let mut g = store.inner.lock().unwrap();
    let Some(dir_path) = g.scan_data.as_ref().map(|s| s.dir_path.clone()) else {
        return err_resp(StatusCode::BAD_REQUEST, "No directory loaded");
    };
    let results = match review::commit_marked_files(&req.file_paths, &req.commit_message, req.push)
    {
        Ok(r) => r,
        Err(e) => return map_review_err(e),
    };
    refresh_git_statuses(&mut g);
    for fp in &req.file_paths {
        g.state.file_overrides.remove(&norm_str(fp));
    }
    review::save_review_state(&dir_path, &g.state, &g.cache_dir);
    let push_ok = if req.push {
        results
            .iter()
            .filter(|r| !r["committed"].as_array().map(|a| a.is_empty()).unwrap_or(true))
            .all(|r| r["pushed"].as_bool().unwrap_or(false))
    } else {
        true
    };
    let summary = summary_payload(&mut g);
    Json(json!({
        "results": results,
        "push_ok": push_ok,
        "summary": summary,
    }))
    .into_response()
}

pub fn create_router(store: Arc<SessionStore>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/presets", get(api_presets))
        .route("/api/events", get(api_events))
        .route("/api/dir_suggest", get(api_dir_suggest))
        .route("/api/browse", post(api_browse))
        .route("/api/scan", post(api_scan))
        .route("/api/items", get(api_items))
        .route("/api/submit", post(api_submit))
        .route("/api/decision", post(api_decision))
        .route("/api/file_accept_all", post(api_file_accept_all))
        .route("/api/accept_all", post(api_accept_all))
        .route("/api/restore_decisions", post(api_restore_decisions))
        .route("/api/substitute_rk", post(api_substitute_rk))
        .route("/api/undo_substitute", post(api_undo_substitute))
        .route("/api/file_mark", post(api_file_mark))
        .route("/api/feedback", post(api_feedback))
        .route("/api/diff", get(api_diff))
        .route("/api/open_in_idea", post(api_open_in_idea))
        .route("/api/open_in_vscode", post(api_open_in_vscode))
        .route("/api/open_in_goldendict", post(api_open_in_goldendict))
        .route("/api/commit", post(api_commit))
        .with_state(store)
}

#[allow(dead_code)]
fn _keep_hashset_imported(_: HashSet<String>) {}
