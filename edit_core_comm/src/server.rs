//! Axum web GUI for edit-core-comm. Rust port of `edit_core_comm/server.py`.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use diff_san_shared::assets::shared_diff_css;
use diff_san_shared::helpers::{self, HelperError};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::core::{self, CoreError, EditableBlock, ScanData};

pub const TEMPLATE_HTML: &str = include_str!("../templates/edit_core_comm.html");
pub const DEFAULT_PORT: u16 = 8774;
pub const DEFAULT_LOCAL_DIFF_PORT: u16 = 8772;

pub fn load_html_template() -> String {
    TEMPLATE_HTML.replace("/* {{SHARED_DIFF_CSS}} */", shared_diff_css())
}

pub fn discover_vishvasa_dirs(vishvasa_root: Option<&Path>) -> Vec<String> {
    let base = match vishvasa_root {
        Some(p) => p.to_path_buf(),
        None => helpers::home_dir().unwrap_or_default().join("gitland/vishvAsa"),
    };
    if !base.is_dir() {
        return Vec::new();
    }
    let mut found = Vec::new();
    let Ok(rd) = std::fs::read_dir(&base) else { return Vec::new() };
    let mut repos: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    repos.sort();
    for repo in repos {
        let name = repo.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if name.starts_with('.') {
            continue;
        }
        for sub in ["content", "static"] {
            let cand = repo.join(sub);
            if cand.is_dir() {
                found.push(cand.to_string_lossy().to_string());
            }
        }
    }
    found
}

pub fn suggest_targets(query: &str, vishvasa_root: Option<&Path>, limit: usize) -> Vec<String> {
    let roots = discover_vishvasa_dirs(vishvasa_root);
    let q_raw = query.trim();
    if q_raw.is_empty() {
        return roots.into_iter().take(limit).collect();
    }
    let q_exp = helpers::expand_user_path(q_raw);
    let mut disk_hits: Vec<String> = Vec::new();
    let children_sorted = |dir: &Path| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        v.sort_by(|a, b| {
            let da = a.is_dir();
            let db = b.is_dir();
            db.cmp(&da).then_with(|| {
                a.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
                    .cmp(&b.file_name().unwrap_or_default().to_string_lossy().to_lowercase())
            })
        });
        v
    };
    if q_exp.is_dir() {
        for c in children_sorted(&q_exp) {
            let name = c.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if name.starts_with('.') {
                continue;
            }
            if c.is_dir() || c.extension().map(|e| e.eq_ignore_ascii_case("md")).unwrap_or(false) {
                disk_hits.push(c.to_string_lossy().to_string());
            }
        }
    } else if let Some(parent) = q_exp.parent() {
        if parent.is_dir() {
            let prefix = q_exp.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            for c in children_sorted(parent) {
                let name = c.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if name.starts_with('.') {
                    continue;
                }
                if (c.is_dir() || c.extension().map(|e| e.eq_ignore_ascii_case("md")).unwrap_or(false))
                    && name.to_lowercase().starts_with(&prefix)
                {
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
    for item in disk_hits.iter().chain(matching_roots.iter()).chain(roots.iter()) {
        if !ordered.contains(item) {
            ordered.push(item.clone());
        }
    }
    ordered.truncate(limit);
    ordered
}

fn hyphenate_python_bin() -> Option<PathBuf> {
    if let Some(home) = helpers::home_dir() {
        let cand = home.join("gitland/python_venv/bin/python");
        if cand.is_file() {
            return Some(cand);
        }
    }
    helpers::which_in_path("python3").or_else(|| helpers::which_in_path("python"))
}

fn hyphene_available() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let Some(py) = hyphenate_python_bin() else { return false };
        let script = "import json\ntry:\n    from doc_curation.sanskrit.hyphenator import hyphene, is_neural_hyphenator_available\n    print(json.dumps({'available': bool(callable(hyphene) and is_neural_hyphenator_available())}))\nexcept Exception as e:\n    print(json.dumps({'available': False, 'error': str(e)}))\n";
        let out = Command::new(py).args(["-c", script]).output();
        match out {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout).to_string();
                serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("available").and_then(|x| x.as_bool()))
                    .unwrap_or(false)
            }
            Err(_) => false,
        }
    })
}

pub fn is_hyphene_available() -> bool {
    hyphene_available()
}

pub fn hyphenate_block_text(body: &str, clause_newlines: bool) -> Result<String, String> {
    let Some(py) = hyphenate_python_bin() else {
        return Err("Local hyphene is not installed: python binary not found".to_string());
    };
    let probe_script = "import json\ntry:\n    from doc_curation.sanskrit.hyphenator import hyphene, is_neural_hyphenator_available\n    print(json.dumps({'available': bool(callable(hyphene) and is_neural_hyphenator_available())}))\nexcept Exception as e:\n    print(json.dumps({'available': False, 'error': str(e)}))\n";
    let probe_out = Command::new(&py).args(["-c", probe_script]).output().map_err(|e| format!("Local hyphene is not installed: {}", e))?;
    let probe_text = String::from_utf8_lossy(&probe_out.stdout).to_string();
    let probe: Value = serde_json::from_str(&probe_text).map_err(|e| format!("Local hyphene is not installed: {}", e))?;
    if !probe.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
        if let Some(err) = probe.get("error").and_then(|v| v.as_str()) {
            return Err(format!("Local hyphene is not installed: {}", err));
        }
        return Err("Local hyphene ONNX model/runtime is not available".to_string());
    }
    let run_script = "import json,sys\nfrom doc_curation.sanskrit.hyphenator import hyphene\nreq=json.loads(sys.stdin.read())\nprint(json.dumps({'result': str(hyphene(req['body'], clause_newlines=bool(req.get('clause_newlines'))))}))\n";
    let mut child = Command::new(&py)
        .args(["-c", run_script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Local hyphene is not installed: {}", e))?;
    let payload = json!({"body": body, "clause_newlines": clause_newlines}).to_string();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let parsed: Value = serde_json::from_str(&text).map_err(|e| format!("Local hyphene is not installed: {}", e))?;
    parsed
        .get("result")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "Local hyphene ONNX model/runtime is not available".to_string())
}

pub struct SessionInner {
    pub scan_data: Option<ScanData>,
    pub block_by_id: HashMap<String, EditableBlock>,
    pub blocks_by_source: HashMap<String, Vec<EditableBlock>>,
    pub session_edited: HashMap<String, (bool, bool)>,
    pub selected_commentaries_override: Option<Vec<String>>,
    pub scan_version: u64,
    pub active_sse_clients: usize,
    pub bound_url: String,
}

pub struct EditorSession {
    pub inner: Mutex<SessionInner>,
    pub shutdown: Arc<AtomicBool>,
}

fn norm_key(path: &str) -> String {
    crate::core::lexical_norm_pub(Path::new(path)).to_string_lossy().to_string()
}

impl EditorSession {
    pub fn new(initial_target: Option<&str>, initial_commentaries: Option<&[String]>) -> Result<Arc<Self>, CoreError> {
        let session = Arc::new(EditorSession {
            inner: Mutex::new(SessionInner {
                scan_data: None,
                block_by_id: HashMap::new(),
                blocks_by_source: HashMap::new(),
                session_edited: HashMap::new(),
                selected_commentaries_override: initial_commentaries
                    .map(|cs| cs.iter().filter(|c| !c.is_empty()).cloned().collect()),
                scan_version: 0,
                active_sse_clients: 0,
                bound_url: String::new(),
            }),
            shutdown: Arc::new(AtomicBool::new(false)),
        });
        if let Some(target) = initial_target {
            if Path::new(&helpers::expand_user_path(target)).exists() {
                session.load_target(target, None, false)?;
            }
        }
        Ok(session)
    }

    pub fn load_target(
        self: &Arc<Self>,
        target_path: &str,
        selected_commentaries: Option<Vec<String>>,
        clear_session: bool,
    ) -> Result<ScanData, CoreError> {
        let data = core::scan_target(target_path)?;
        let mut inner = self.inner.lock().unwrap();
        let mut block_by_id: HashMap<String, EditableBlock> = HashMap::new();
        let mut blocks_by_source: HashMap<String, Vec<EditableBlock>> = HashMap::new();
        for u in &data.units {
            let mut blocks: Vec<&EditableBlock> = Vec::new();
            if let Some(vp) = &u.vp_block {
                blocks.push(vp);
            }
            blocks.extend(u.other_blocks.iter());
            for b in blocks {
                block_by_id.insert(b.block_id.clone(), b.clone());
                blocks_by_source.entry(norm_key(&b.source_file)).or_default().push(b.clone());
            }
        }
        inner.block_by_id = block_by_id;
        inner.blocks_by_source = blocks_by_source;
        if clear_session {
            inner.session_edited.clear();
            inner.selected_commentaries_override = None;
        }
        if let Some(sel) = selected_commentaries {
            inner.selected_commentaries_override = Some(sel.into_iter().filter(|c| !c.is_empty()).collect());
        }
        inner.scan_version += 1;
        inner.scan_data = Some(data.clone());
        Ok(data)
    }

    pub fn refresh_git_statuses(&self, extra_files: &[String]) {
        // Snapshot the candidate file list under the lock, compute statuses
        // unlocked, then write results back.
        let (candidates, abs_t, ref_set) = {
            let inner = self.inner.lock().unwrap();
            let Some(scan) = &inner.scan_data else { return };
            let abs_t = scan.target_path.clone();
            let mut candidates: Vec<String> = vec![scan.target_path.clone()];
            for b in inner.block_by_id.values() {
                candidates.push(b.source_file.clone());
                candidates.extend(b.host_files.iter().cloned());
            }
            candidates.extend(inner.session_edited.keys().cloned());
            candidates.extend(extra_files.iter().cloned());
            let ref_set: HashSet<String> = inner
                .block_by_id
                .values()
                .flat_map(|b| std::iter::once(norm_key(&b.source_file)).chain(b.host_files.iter().map(|h| norm_key(h))))
                .collect();
            (candidates, abs_t, ref_set)
        };
        let mut git_cache: HashMap<String, Option<String>> = HashMap::new();
        let mut roots: HashSet<String> = HashSet::new();
        for cand in &candidates {
            if Path::new(cand).exists() {
                if let Some(rr) = core::find_git_root(cand, &mut git_cache) {
                    roots.insert(rr);
                }
            }
        }
        let mut statuses: HashMap<String, String> = HashMap::new();
        let mut sorted_roots: Vec<String> = roots.into_iter().collect();
        sorted_roots.sort();
        for rr in &sorted_roots {
            let (smap, _) = core::get_git_status_map(rr);
            statuses.extend(smap);
        }
        let prefix = format!("{}/", abs_t.trim_end_matches('/'));
        let mut inner = self.inner.lock().unwrap();
        let Some(scan) = inner.scan_data.as_mut() else { return };
        scan.dirty_files = statuses
            .iter()
            .filter(|(p, xy)| **xy != "clean" && (**p == abs_t || p.starts_with(&prefix) || ref_set.contains(*p)))
            .map(|(p, _)| p.clone())
            .collect::<Vec<_>>();
        scan.dirty_files.sort();
        scan.file_statuses = statuses.clone();
        for fs in scan.file_summaries.iter_mut() {
            if let Some(fp) = fs.get("file_path").and_then(|v| v.as_str()).map(|s| norm_key(s)) {
                let xy = statuses.get(&fp).cloned().unwrap_or_else(|| "clean".to_string());
                fs.as_object_mut().unwrap().insert("git_xy".to_string(), json!(xy));
            }
        }
    }

    pub fn affected_file_entries(&self) -> Vec<Value> {
        let inner = self.inner.lock().unwrap();
        let Some(scan) = &inner.scan_data else { return Vec::new() };
        let hbase = scan.hugo_base_dir.clone();
        let mut ordered: Vec<String> = Vec::new();
        let mut sorted_edited: Vec<String> = inner.session_edited.keys().cloned().collect();
        sorted_edited.sort();
        for p in sorted_edited.iter().chain(scan.dirty_files.iter()) {
            if !ordered.contains(p) {
                ordered.push(p.clone());
            }
        }
        let mut entries = Vec::new();
        let mut git_cache: HashMap<String, Option<String>> = HashMap::new();
        for raw_p in &ordered {
            let np = norm_key(raw_p);
            let (edited, synced) = inner.session_edited.get(&np).copied().unwrap_or((false, false));
            let xy = scan.file_statuses.get(&np).cloned().unwrap_or_else(|| "clean".to_string());
            if !edited && !synced && xy == "clean" {
                continue;
            }
            let rr = if Path::new(&np).exists() {
                core::find_git_root(&np, &mut git_cache)
            } else {
                None
            };
            let q_path = percent_encode_all(&np);
            entries.push(json!({
                "file_path": np,
                "rel_path": core::vishvasa_rel_path(Some(&np), Some(&hbase)),
                "git_xy": xy,
                "edited_in_session": edited,
                "synced_in_session": synced,
                "repo_root": rr,
                "local_diff_url": format!("/api/open_local_diff?path={}", q_path),
            }));
        }
        entries
    }

    pub fn apply_save_one(
        &self,
        block_id: &str,
        body: &str,
        sync_prefills: bool,
        force: bool,
    ) -> Result<Value, SessionApiError> {
        // (scan/block lookups are done by caller under its own error mapping)
        let (mut blk, mut siblings, hbase, scan_dir) = {
            let inner = self.inner.lock().unwrap();
            let Some(scan) = &inner.scan_data else {
                return Err(SessionApiError::BadRequest("No folder or file loaded".to_string()));
            };
            let Some(b) = inner.block_by_id.get(block_id) else {
                return Err(SessionApiError::NotFound(format!("Unknown block_id: {}", block_id)));
            };
            let sibs = inner.blocks_by_source.get(&norm_key(&b.source_file)).cloned().unwrap_or_default();
            (b.clone(), sibs, scan.hugo_base_dir.clone(), scan.scan_dir.clone())
        };
        let criteria = (norm_key(&blk.source_file), blk.storage_kind.clone(), blk.leaf_idx, blk.block_title.clone());
        let res = core::save_block(&mut blk, body, &mut siblings, sync_prefills, Some(&hbase), Some(&scan_dir), force)
            .map_err(|e| match e {
                CoreError::Conflict(m) => SessionApiError::Conflict(m),
                CoreError::NotFound(m) => SessionApiError::NotFound(m),
                CoreError::Invalid(m) => SessionApiError::BadRequest(m),
            })?;
        if res.get("saved").and_then(|v| v.as_bool()).unwrap_or(false) {
            let new_body = blk.body.clone();
            let new_sha = blk.orig_sha1.clone();
            let mut inner = self.inner.lock().unwrap();
            let src = res.get("source_file").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ent = inner.session_edited.entry(src.clone()).or_insert((false, false));
            ent.0 = true;
            if let Some(hosts) = res.get("refreshed_hosts").and_then(|v| v.as_array()) {
                for h in hosts {
                    if let Some(hs) = h.as_str() {
                        let e2 = inner.session_edited.entry(norm_key(hs)).or_insert((false, false));
                        e2.1 = true;
                    }
                }
            }
            // Write back body/sha into every stored copy matching the Python
            // object-aliasing criteria.
            let matches = |b: &EditableBlock| {
                norm_key(&b.source_file) == criteria.0 && b.storage_kind == criteria.1 && b.leaf_idx == criteria.2 && b.block_title == criteria.3
            };
            for b in inner.block_by_id.values_mut() {
                if matches(b) {
                    b.body = new_body.clone();
                    b.orig_sha1 = new_sha.clone();
                }
            }
            for list in inner.blocks_by_source.values_mut() {
                for b in list.iter_mut() {
                    if matches(b) {
                        b.body = new_body.clone();
                        b.orig_sha1 = new_sha.clone();
                    }
                }
            }
            if let Some(scan) = inner.scan_data.as_mut() {
                for u in scan.units.iter_mut() {
                    let mut upd = |b: &mut EditableBlock| {
                        if matches(b) {
                            b.body = new_body.clone();
                            b.orig_sha1 = new_sha.clone();
                        }
                    };
                    if let Some(vp) = &mut u.vp_block {
                        upd(vp);
                    }
                    for b in u.other_blocks.iter_mut() {
                        upd(b);
                    }
                }
            }
        }
        Ok(res)
    }
}

#[derive(Debug, Clone)]
pub enum SessionApiError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
}

fn percent_encode_all(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn detail_response(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

fn core_error_response(e: &CoreError) -> Response {
    match e {
        CoreError::Conflict(m) => detail_response(StatusCode::CONFLICT, m),
        CoreError::NotFound(m) => detail_response(StatusCode::NOT_FOUND, m),
        CoreError::Invalid(m) => detail_response(StatusCode::BAD_REQUEST, m),
    }
}

fn session_error_response(e: &SessionApiError) -> Response {
    match e {
        SessionApiError::BadRequest(m) => detail_response(StatusCode::BAD_REQUEST, m),
        SessionApiError::NotFound(m) => detail_response(StatusCode::NOT_FOUND, m),
        SessionApiError::Conflict(m) => detail_response(StatusCode::CONFLICT, m),
    }
}

#[derive(Debug, Deserialize)]
pub struct LoadRequest {
    pub target_path: String,
    #[serde(default)]
    pub selected_commentaries: Option<Vec<String>>,
    #[serde(default)]
    pub open_browser_if_idle: bool,
}

#[derive(Debug, Deserialize)]
pub struct SaveBlockRequest {
    pub block_id: String,
    pub body: String,
    #[serde(default = "default_true")]
    pub sync_prefills: bool,
    #[serde(default)]
    pub force: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct SaveBatchEntry {
    pub block_id: String,
    pub body: String,
}

#[derive(Debug, Deserialize)]
pub struct SaveBatchRequest {
    pub edits: Vec<SaveBatchEntry>,
    #[serde(default = "default_true")]
    pub sync_prefills: bool,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize)]
pub struct HyphenateBlockRequest {
    pub block_id: String,
    pub body: String,
    #[serde(default)]
    pub clause_newlines: bool,
}

#[derive(Debug, Deserialize)]
pub struct LaunchLocalDiffRequest {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default = "default_scope_all")]
    pub scope: String,
    #[serde(default = "default_true")]
    pub open_browser: bool,
}
fn default_scope_all() -> String {
    "all".to_string()
}

#[derive(Debug, Deserialize)]
pub struct OpenPathRequest {
    pub path: String,
    #[serde(default)]
    pub line: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct OpenGoldenDictRequest {
    pub word: String,
}

#[derive(Debug, Deserialize)]
pub struct WorkspaceQuery {
    #[serde(default)]
    pub comm: Vec<String>,
    #[serde(default)]
    pub file_filter: String,
    #[serde(default)]
    pub search: String,
    #[serde(default)]
    pub only_with_comm: bool,
    #[serde(default)]
    pub only_dirty: bool,
    #[serde(default = "default_page")]
    pub page: i64,
    #[serde(default = "default_page_size")]
    pub page_size: i64,
}
fn default_page() -> i64 {
    1
}
fn default_page_size() -> i64 {
    25
}

fn resolve_local_diff_paths(session: &EditorSession, paths: &[String], scope: &str) -> Vec<String> {
    let cleaned: Vec<String> = paths
        .iter()
        .filter(|p| !p.trim().is_empty())
        .map(|p| crate::core::lexical_norm_pub(&helpers::expand_user_path(p)).to_string_lossy().to_string())
        .collect();
    if !cleaned.is_empty() {
        let mut out: Vec<String> = Vec::new();
        for c in cleaned {
            if !out.contains(&c) {
                out.push(c);
            }
        }
        return out;
    }
    let inner = session.inner.lock().unwrap();
    if scope == "session" {
        let mut keys: Vec<String> = inner.session_edited.keys().cloned().collect();
        keys.sort();
        return keys;
    }
    drop(inner);
    let entries = session.affected_file_entries();
    if !entries.is_empty() {
        return entries.iter().filter_map(|e| e.get("file_path").and_then(|v| v.as_str()).map(|s| s.to_string())).collect();
    }
    let inner = session.inner.lock().unwrap();
    if let Some(scan) = &inner.scan_data {
        return vec![scan.target_path.clone()];
    }
    Vec::new()
}

pub async fn ensure_local_diff_running(paths: &[String], open_browser: bool) -> Result<String, String> {
    let clean_paths: Vec<String> = paths.iter().filter(|p| !p.trim().is_empty()).map(|p| norm_key(p)).collect();
    if let Some((url, _meta)) = helpers::probe_running_server("local-diff-san", DEFAULT_LOCAL_DIFF_PORT, "/api/meta").await {
        let base_url = format!("{}/", url.trim_end_matches('/'));
        if !clean_paths.is_empty() {
            let mode = if clean_paths.len() == 1 && Path::new(&clean_paths[0]).is_dir() {
                "git_dir"
            } else {
                "git_head"
            };
            let payload = json!({
                "mode": mode,
                "paths": clean_paths,
                "rev": "HEAD",
                "open_browser_if_idle": false,
                "explicit": true,
            });
            helpers::post_json_with_timeout(&format!("{}/api/compare", base_url.trim_end_matches('/')), &payload, 15.0).await?;
        }
        if open_browser {
            let u = base_url.clone();
            std::thread::spawn(move || helpers::focus_or_launch_browser(&u, "local-diff-san"));
        }
        return Ok(base_url);
    }

    let bin = helpers::which_in_path("local-diff-san")
        .or_else(|| helpers::home_dir().map(|h| h.join("gitland/python_venv/bin/local-diff-san")).filter(|p| p.is_file()))
        .ok_or_else(|| "Timed out waiting for local-diff-san server to start".to_string())?;
    let mut cmd = Command::new(&bin);
    cmd.arg("--head");
    if !open_browser {
        cmd.arg("--no-browser");
    }
    cmd.arg("--port").arg(DEFAULT_LOCAL_DIFF_PORT.to_string());
    for p in &clean_paths {
        cmd.arg(p);
    }
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).stdin(Stdio::null());
    let _ = cmd.spawn();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while std::time::Instant::now() < deadline {
        if let Some((url, _)) = helpers::probe_running_server("local-diff-san", DEFAULT_LOCAL_DIFF_PORT, "/api/meta").await {
            return Ok(format!("{}/", url.trim_end_matches('/')));
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    Err("Timed out waiting for local-diff-san server to start".to_string())
}

async fn index() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        load_html_template(),
    )
        .into_response()
}

async fn api_meta(State(session): State<Arc<EditorSession>>) -> Json<Value> {
    let inner = session.inner.lock().unwrap();
    let (target_p, scan_d, defaults) = match &inner.scan_data {
        Some(s) => (s.target_path.clone(), s.scan_dir.clone(), s.default_commentaries.clone()),
        None => (String::new(), String::new(), Vec::new()),
    };
    let sel = inner.selected_commentaries_override.clone().unwrap_or(defaults);
    Json(json!({
        "app": "edit-core-comm",
        "supports_paths": true,
        "target_path": target_p,
        "scan_dir": scan_d,
        "scan_version": inner.scan_version,
        "has_active_ui": inner.active_sse_clients > 0,
        "has_comm_override": inner.selected_commentaries_override.is_some(),
        "selected_commentaries": sel,
        "has_hyphene": is_hyphene_available(),
    }))
}

async fn api_events(State(session): State<Arc<EditorSession>>) -> Response {
    let inc = session.clone();
    let on_connect = move || {
        if let Ok(mut g) = inc.inner.lock() {
            g.active_sse_clients += 1;
        }
    };
    let dec = session.clone();
    let on_disconnect = move || {
        if let Ok(mut g) = dec.inner.lock() {
            g.active_sse_clients = g.active_sse_clients.saturating_sub(1);
        }
    };
    let get_session = session.clone();
    let get_version = move || -> u64 { get_session.inner.lock().map(|g| g.scan_version).unwrap_or(0) };
    let mut resp = helpers::version_sse_stream(get_version, session.shutdown.clone(), Arc::new(on_connect), Arc::new(on_disconnect), "version")
        .into_response();
    resp.headers_mut().insert("Cache-Control", "no-cache".parse().unwrap());
    resp.headers_mut().insert("X-Accel-Buffering", "no".parse().unwrap());
    resp
}

async fn api_presets(State(session): State<Arc<EditorSession>>) -> Json<Value> {
    let target_path = {
        let inner = session.inner.lock().unwrap();
        inner.scan_data.as_ref().map(|s| s.target_path.clone()).unwrap_or_default()
    };
    Json(json!({"presets": discover_vishvasa_dirs(None), "target_path": target_path}))
}

async fn api_suggest_dirs(Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let query = q.get("q").cloned().unwrap_or_default();
    Json(json!({"suggestions": suggest_targets(&query, None, 35)}))
}

async fn api_browse(State(session): State<Arc<EditorSession>>) -> Json<Value> {
    let cur = {
        let inner = session.inner.lock().unwrap();
        inner.scan_data.as_ref().map(|s| s.scan_dir.clone())
    };
    let cur_clone = cur.clone();
    let result = tokio::task::spawn_blocking(move || {
        helpers::pick_directory_dialog(cur_clone.as_deref(), "Select Directory — edit-core-comm", None)
    })
    .await;
    let target = result.ok().flatten();
    Json(json!({"target_path": target}))
}

async fn api_load(State(session): State<Arc<EditorSession>>, Json(req): Json<LoadRequest>) -> Response {
    let target = req.target_path.clone();
    let sel = req.selected_commentaries.clone();
    let open_if_idle = req.open_browser_if_idle;
    let session2 = session.clone();
    let result = tokio::task::spawn_blocking(move || session2.load_target(&target, sel, true)).await;
    let data = match result {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => return core_error_response(&e),
        Err(e) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let (should_open, open_url, version) = {
        let inner = session.inner.lock().unwrap();
        (
            open_if_idle && inner.active_sse_clients == 0 && !inner.bound_url.is_empty(),
            inner.bound_url.clone(),
            inner.scan_version,
        )
    };
    if should_open && !open_url.is_empty() {
        std::thread::spawn(move || helpers::launch_browser(&open_url));
    }
    Json(json!({
        "ok": true,
        "target_path": data.target_path,
        "total_units": data.units.len(),
        "scan_version": version,
    }))
    .into_response()
}

async fn api_rescan(State(session): State<Arc<EditorSession>>) -> Response {
    let cur_t = {
        let inner = session.inner.lock().unwrap();
        inner.scan_data.as_ref().map(|s| s.target_path.clone()).unwrap_or_default()
    };
    if cur_t.is_empty() {
        return detail_response(StatusCode::BAD_REQUEST, "No folder or file loaded");
    }
    let session2 = session.clone();
    let result = tokio::task::spawn_blocking(move || session2.load_target(&cur_t, None, false)).await;
    match result {
        Ok(Ok(data)) => {
            let version = session.inner.lock().map(|g| g.scan_version).unwrap_or(0);
            Json(json!({"ok": true, "target_path": data.target_path, "total_units": data.units.len(), "scan_version": version})).into_response()
        }
        Ok(Err(e)) => core_error_response(&e),
        Err(e) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn api_refresh_git(State(session): State<Arc<EditorSession>>) -> Json<Value> {
    session.refresh_git_statuses(&[]);
    Json(json!({"ok": true, "affected_files": session.affected_file_entries()}))
}


async fn api_workspace(State(session): State<Arc<EditorSession>>, Query(q): Query<WorkspaceQuery>) -> Response {
    if q.page < 1 || !(0..=500).contains(&q.page_size) {
        return detail_response(StatusCode::UNPROCESSABLE_ENTITY, "page must be >= 1 and page_size between 0 and 500");
    }
    let inner = session.inner.lock().unwrap();
    let Some(scan) = inner.scan_data.clone() else {
        return Json(json!({
            "target_path": "", "scan_dir": "", "is_file": false,
            "hugo_base_dir": core::DEFAULT_HUGO_BASE_DIR,
            "catalog": [], "selected_commentaries": [], "file_summaries": [], "affected_files": [],
            "total_units": 0, "filtered_total": 0, "page": 1, "page_size": q.page_size, "total_pages": 1,
            "units": [], "scan_version": inner.scan_version, "has_hyphene": is_hyphene_available(),
        }))
        .into_response();
    };
    let catalog_values: Vec<Value> = scan.catalog.iter().map(|c| c.to_value()).collect();
    let valid_keys: HashSet<String> = scan.catalog.iter().map(|c| c.key.clone()).collect();
    let selected: Vec<String> = if q.comm.len() == 1 && q.comm[0] == "__none__" {
        Vec::new()
    } else if !q.comm.is_empty() {
        let mut sel: Vec<String> = Vec::new();
        for c in &q.comm {
            if valid_keys.contains(c) && !sel.contains(c) {
                sel.push(c.clone());
            }
        }
        if sel.is_empty() && !scan.catalog.is_empty() {
            sel = scan.default_commentaries.clone();
        }
        sel
    } else if let Some(ov) = &inner.selected_commentaries_override {
        let mut sel: Vec<String> = Vec::new();
        for c in ov {
            if valid_keys.contains(c) && !sel.contains(c) {
                sel.push(c.clone());
            }
        }
        if sel.is_empty() && !scan.catalog.is_empty() {
            sel = scan.default_commentaries.clone();
        }
        sel
    } else {
        scan.default_commentaries.clone()
    };
    let sel_set: HashSet<String> = selected.iter().cloned().collect();
    let sel_rank: HashMap<String, usize> = selected.iter().enumerate().map(|(i, k)| (k.clone(), i)).collect();
    let query_lower = q.search.trim().to_lowercase();
    let f_filt = if q.file_filter.trim().is_empty() {
        String::new()
    } else {
        norm_key(&q.file_filter)
    };
    let statuses = &scan.file_statuses;
    let mut matched: Vec<&core::EditUnit> = Vec::new();
    for u in &scan.units {
        if !f_filt.is_empty() && norm_key(&u.display_file) != f_filt {
            continue;
        }
        let mut comm_blocks: Vec<&EditableBlock> = u
            .other_blocks
            .iter()
            .filter(|b| sel_set.contains(&b.filter_key))
            .collect();
        comm_blocks.sort_by_key(|b| sel_rank.get(&b.filter_key).copied().unwrap_or(usize::MAX));
        if q.only_with_comm && !sel_set.is_empty() && comm_blocks.is_empty() {
            continue;
        }
        if q.only_dirty {
            let mut unit_blocks: Vec<&EditableBlock> = Vec::new();
            if let Some(vp) = &u.vp_block {
                unit_blocks.push(vp);
            }
            unit_blocks.extend(comm_blocks.iter().copied());
            let any_dirty = unit_blocks.iter().any(|b| {
                let src = norm_key(&b.source_file);
                statuses.get(&src).map(|xy| xy != "clean").unwrap_or(false) || inner.session_edited.contains_key(&src)
            });
            if !any_dirty {
                continue;
            }
        }
        if !query_lower.is_empty() {
            let mut parts: Vec<String> = vec![
                u.section_heading.clone(),
                u.file_title.clone(),
                u.display_file.clone(),
            ];
            if let Some(vp) = &u.vp_block {
                parts.push(vp.body.clone());
            }
            for b in &comm_blocks {
                parts.push(b.filter_key.clone());
                parts.push(b.block_title.clone());
                parts.push(b.body.clone());
            }
            if !parts.join("\n").to_lowercase().contains(&query_lower) {
                continue;
            }
        }
        matched.push(u);
    }
    let filtered_total = matched.len() as i64;
    let eff_ps = if q.page_size == 0 { filtered_total } else { q.page_size };
    let total_pages = if eff_ps > 0 {
        ((filtered_total + eff_ps - 1) / eff_ps).max(1)
    } else {
        1
    };
    let cur_page = q.page.min(total_pages);
    let page_slice: Vec<&&core::EditUnit> = if q.page_size == 0 {
        matched.iter().collect()
    } else {
        let start = ((cur_page - 1) * q.page_size).max(0) as usize;
        let end = (start + q.page_size as usize).min(matched.len());
        matched.iter().skip(start).take(end - start).collect()
    };
    let hbase = scan.hugo_base_dir.clone();
    let mut serialized_units: Vec<Value> = Vec::new();
    for u in page_slice {
        let mut sel_blocks: Vec<&EditableBlock> = u.other_blocks.iter().filter(|b| sel_set.contains(&b.filter_key)).collect();
        sel_blocks.sort_by_key(|b| sel_rank.get(&b.filter_key).copied().unwrap_or(usize::MAX));
        let mut available_keys: Vec<String> = Vec::new();
        for b in &u.other_blocks {
            if !available_keys.contains(&b.filter_key) {
                available_keys.push(b.filter_key.clone());
            }
        }
        serialized_units.push(json!({
            "unit_id": u.unit_id,
            "display_file": u.display_file,
            "display_rel": core::vishvasa_rel_path(Some(&u.display_file), Some(&hbase)),
            "file_title": u.file_title,
            "section_heading": u.section_heading,
            "unit_idx": u.unit_idx,
            "vp_block": u.vp_block.as_ref().map(|b| b.to_value(statuses, Some(&hbase))),
            "selected_blocks": sel_blocks.iter().map(|b| b.to_value(statuses, Some(&hbase))).collect::<Vec<_>>(),
            "available_keys": available_keys,
        }));
    }
    let scan_version_now = inner.scan_version;
    drop(inner);
    let affected = session.affected_file_entries();
    Json(json!({
        "target_path": scan.target_path,
        "scan_dir": scan.scan_dir,
        "is_file": scan.is_file,
        "hugo_base_dir": hbase,
        "catalog": catalog_values,
        "selected_commentaries": selected,
        "file_summaries": scan.file_summaries,
        "affected_files": affected,
        "all_affected_local_diff_url": "/api/open_local_diff?scope=all",
        "session_local_diff_url": "/api/open_local_diff?scope=session",
        "total_units": scan.units.len(),
        "filtered_total": filtered_total,
        "page": cur_page,
        "page_size": q.page_size,
        "total_pages": total_pages,
        "units": serialized_units,
        "scan_version": scan_version_now,
        "has_hyphene": is_hyphene_available(),
    }))
    .into_response()
}

async fn api_save_block(State(session): State<Arc<EditorSession>>, Json(req): Json<SaveBlockRequest>) -> Response {
    // Mirror Python ordering: scan_data check and block lookup happen under lock;
    // apply_save_one re-checks inside.
    {
        let inner = session.inner.lock().unwrap();
        if inner.scan_data.is_none() {
            return detail_response(StatusCode::BAD_REQUEST, "No folder or file loaded");
        }
        if !inner.block_by_id.contains_key(&req.block_id) {
            return detail_response(StatusCode::NOT_FOUND, &format!("Unknown block_id: {}", req.block_id));
        }
    }
    let session2 = session.clone();
    let (bid, body, sync, force) = (req.block_id.clone(), req.body.clone(), req.sync_prefills, req.force);
    let result = tokio::task::spawn_blocking(move || session2.apply_save_one(&bid, &body, sync, force)).await;
    let res = match result {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return session_error_response(&e),
        Err(e) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let affected_files: Vec<String> = res
        .get("affected_files")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    if res.get("saved").and_then(|v| v.as_bool()).unwrap_or(false) {
        session.refresh_git_statuses(&affected_files);
    }
    let q_args = affected_files
        .iter()
        .map(|p| format!("path={}", percent_encode_all(p)))
        .collect::<Vec<_>>()
        .join("&");
    let mut out = res;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("ok".to_string(), json!(true));
        obj.insert("block_id".to_string(), json!(req.block_id));
        obj.insert(
            "local_diff_url".to_string(),
            json!(if q_args.is_empty() { String::new() } else { format!("/api/open_local_diff?{}", q_args) }),
        );
        obj.insert("affected_files_panel".to_string(), json!(session.affected_file_entries()));
    }
    Json(out).into_response()
}

async fn api_save_blocks(State(session): State<Arc<EditorSession>>, Json(req): Json<SaveBatchRequest>) -> Response {
    if req.edits.is_empty() {
        return Json(json!({
            "ok": true, "results": [], "affected_files": [],
            "affected_files_panel": session.affected_file_entries(),
        }))
        .into_response();
    }
    {
        let inner = session.inner.lock().unwrap();
        if inner.scan_data.is_none() {
            return detail_response(StatusCode::BAD_REQUEST, "No folder or file loaded");
        }
    }
    let mut results: Vec<Value> = Vec::new();
    let mut all_affected: Vec<String> = Vec::new();
    for ent in &req.edits {
        {
            let inner = session.inner.lock().unwrap();
            if !inner.block_by_id.contains_key(&ent.block_id) {
                return detail_response(StatusCode::NOT_FOUND, &format!("Unknown block_id: {}", ent.block_id));
            }
        }
        let session2 = session.clone();
        let (bid, body, sync, force) = (ent.block_id.clone(), ent.body.clone(), req.sync_prefills, req.force);
        let result = tokio::task::spawn_blocking(move || session2.apply_save_one(&bid, &body, sync, force)).await;
        let res = match result {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return session_error_response(&e),
            Err(e) => return detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        };
        let mut entry = json!({"block_id": ent.block_id});
        if let Some(obj) = res.as_object() {
            for (k, v) in obj {
                entry.as_object_mut().unwrap().insert(k.clone(), v.clone());
            }
        }
        // Python puts block_id first then **res (res has no block_id) — order irrelevant to clients.
        results.push(entry);
        if let Some(affected) = res.get("affected_files").and_then(|v| v.as_array()) {
            for af in affected {
                if let Some(s) = af.as_str() {
                    if !all_affected.contains(&s.to_string()) {
                        all_affected.push(s.to_string());
                    }
                }
            }
        }
    }
    if !all_affected.is_empty() {
        session.refresh_git_statuses(&all_affected);
    }
    let q_args = all_affected
        .iter()
        .map(|p| format!("path={}", percent_encode_all(p)))
        .collect::<Vec<_>>()
        .join("&");
    Json(json!({
        "ok": true,
        "results": results,
        "affected_files": all_affected,
        "local_diff_url": if q_args.is_empty() { String::new() } else { format!("/api/open_local_diff?{}", q_args) },
        "affected_files_panel": session.affected_file_entries(),
    }))
    .into_response()
}

async fn api_hyphenate_block(
    State(session): State<Arc<EditorSession>>,
    Json(req): Json<HyphenateBlockRequest>,
) -> Response {
    {
        let inner = session.inner.lock().unwrap();
        if inner.scan_data.is_none() {
            return detail_response(StatusCode::BAD_REQUEST, "No folder or file loaded");
        }
        if !inner.block_by_id.contains_key(&req.block_id) {
            return detail_response(StatusCode::NOT_FOUND, &format!("Unknown block_id: {}", req.block_id));
        }
    }
    let (body, clause) = (req.body.clone(), req.clause_newlines);
    let result = tokio::task::spawn_blocking(move || hyphenate_block_text(&body, clause)).await;
    match result {
        Ok(Ok(hyphenated)) => {
            let changed = hyphenated != req.body;
            Json(json!({"ok": true, "block_id": req.block_id, "body": hyphenated, "changed": changed})).into_response()
        }
        Ok(Err(e)) => detail_response(StatusCode::NOT_IMPLEMENTED, &e),
        Err(e) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub struct OpenLocalDiffQuery {
    #[serde(default)]
    pub path: Vec<String>,
    #[serde(default = "default_scope_all")]
    pub scope: String,
}

async fn api_open_local_diff(
    State(session): State<Arc<EditorSession>>,
    Query(q): Query<OpenLocalDiffQuery>,
) -> Response {
    let resolved = resolve_local_diff_paths(&session, &q.path, &q.scope);
    if resolved.is_empty() {
        return detail_response(StatusCode::BAD_REQUEST, "No affected files available to diff.");
    }
    match ensure_local_diff_running(&resolved, false).await {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("Could not launch local-diff-san: {}", e)),
    }
}

async fn api_launch_local_diff(
    State(session): State<Arc<EditorSession>>,
    Json(req): Json<LaunchLocalDiffRequest>,
) -> Response {
    let resolved = resolve_local_diff_paths(&session, &req.paths, &req.scope);
    if resolved.is_empty() {
        return detail_response(StatusCode::BAD_REQUEST, "No affected files available to diff.");
    }
    match ensure_local_diff_running(&resolved, req.open_browser).await {
        Ok(url) => Json(json!({"ok": true, "url": url, "paths": resolved})).into_response(),
        Err(e) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("Could not launch local-diff-san: {}", e)),
    }
}

async fn api_open_in_idea(Json(req): Json<OpenPathRequest>) -> Response {
    match helpers::open_path_in_intellij(&req.path, req.line) {
        Ok(v) => Json(v).into_response(),
        Err(HelperError::NotFound(m)) => detail_response(StatusCode::NOT_FOUND, &m),
        Err(e) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn api_open_in_vscode(Json(req): Json<OpenPathRequest>) -> Response {
    match helpers::open_path_in_vscode(&req.path, req.line) {
        Ok(v) => Json(v).into_response(),
        Err(HelperError::NotFound(m)) => detail_response(StatusCode::NOT_FOUND, &m),
        Err(e) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn api_open_in_goldendict(Json(req): Json<OpenGoldenDictRequest>) -> Response {
    match helpers::open_in_goldendict(&req.word) {
        Ok(v) => Json(v).into_response(),
        Err(HelperError::Invalid(m)) => detail_response(StatusCode::BAD_REQUEST, &m),
        Err(e) => detail_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

pub fn create_router(session: Arc<EditorSession>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/meta", get(api_meta))
        .route("/api/events", get(api_events))
        .route("/api/presets", get(api_presets))
        .route("/api/suggest_dirs", get(api_suggest_dirs))
        .route("/api/browse", post(api_browse))
        .route("/api/load", post(api_load))
        .route("/api/rescan", post(api_rescan))
        .route("/api/refresh_git", post(api_refresh_git))
        .route("/api/workspace", get(api_workspace))
        .route("/api/save_block", post(api_save_block))
        .route("/api/save_blocks", post(api_save_blocks))
        .route("/api/hyphenate_block", post(api_hyphenate_block))
        .route("/api/open_local_diff", get(api_open_local_diff))
        .route("/api/launch_local_diff", post(api_launch_local_diff))
        .route("/api/open_in_idea", post(api_open_in_idea))
        .route("/api/open_in_vscode", post(api_open_in_vscode))
        .route("/api/open_in_goldendict", post(api_open_in_goldendict))
        .with_state(session)
}
