//! Local file and Git HEAD diff computation. Rust port of `local_diff_san/core.py`.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use diff_san_shared::diff::{
    build_full_file_hunk, build_unified_patch_from_texts, VALID_DIFF_MODES, VALID_NORMALIZATIONS,
};
use diff_san_shared::models::DiffHunk;
use serde::Serialize;
use serde_json::{json, Value};

pub const DEFAULT_REV: &str = "HEAD";

#[derive(Debug, Clone, PartialEq)]
pub enum CoreError {
    NotFound(String),
    Invalid(String),
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoreError::NotFound(m) | CoreError::Invalid(m) => write!(f, "{}", m),
        }
    }
}

impl std::error::Error for CoreError {}

pub fn expand_user(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if p == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(p)
}

/// Lexically normalize `.`/`..` without touching the filesystem.
pub fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

pub fn resolve_path(p: &Path) -> PathBuf {
    if p.exists() {
        std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    } else if p.is_absolute() {
        lexical_normalize(p)
    } else {
        lexical_normalize(&std::env::current_dir().unwrap_or_default().join(p))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LocalDiffSpec {
    pub mode: String,
    pub left_path: Option<String>,
    pub right_path: Option<String>,
    pub paths: Vec<String>,
    pub rev: String,
}

impl Default for LocalDiffSpec {
    fn default() -> Self {
        LocalDiffSpec {
            mode: "git_dir".to_string(),
            left_path: None,
            right_path: None,
            paths: Vec::new(),
            rev: DEFAULT_REV.to_string(),
        }
    }
}

impl LocalDiffSpec {
    pub fn to_value(&self) -> Value {
        json!({
            "mode": self.mode,
            "left_path": self.left_path,
            "right_path": self.right_path,
            "paths": self.paths,
            "rev": self.rev,
        })
    }
}

#[derive(Debug, Clone)]
pub struct LocalDiffItem {
    pub id: String,
    pub title: String,
    pub mode: String,
    pub status: String,
    pub left_label: String,
    pub right_label: String,
    pub left_path: Option<String>,
    pub right_path: Option<String>,
    pub repo_root: Option<String>,
    pub rel_path: Option<String>,
    pub rev: String,
    pub additions: i64,
    pub deletions: i64,
    pub is_binary: bool,
    pub patch: String,
    pub hunks: Vec<DiffHunk>,
}

impl LocalDiffItem {
    fn base_value(&self) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("id".to_string(), json!(self.id));
        m.insert("title".to_string(), json!(self.title));
        m.insert("mode".to_string(), json!(self.mode));
        m.insert("status".to_string(), json!(self.status));
        m.insert("left_label".to_string(), json!(self.left_label));
        m.insert("right_label".to_string(), json!(self.right_label));
        m.insert("left_path".to_string(), json!(self.left_path));
        m.insert("right_path".to_string(), json!(self.right_path));
        m.insert("repo_root".to_string(), json!(self.repo_root));
        m.insert("rel_path".to_string(), json!(self.rel_path));
        m.insert("rev".to_string(), json!(self.rev));
        m.insert("additions".to_string(), json!(self.additions));
        m.insert("deletions".to_string(), json!(self.deletions));
        m.insert("is_binary".to_string(), json!(self.is_binary));
        m
    }

    pub fn to_value(&self, include_hunks: bool) -> Value {
        let mut m = self.base_value();
        if include_hunks {
            m.insert("patch".to_string(), json!(self.patch));
            m.insert("hunks".to_string(), serde_json::to_value(&self.hunks).unwrap_or(json!([])));
        } else {
            m.insert("patch".to_string(), json!(""));
            m.insert("hunks".to_string(), json!([]));
        }
        Value::Object(m)
    }
}

fn validate_diff_options(char_diff_mode: &str, normalize: &str) -> Result<(String, String), CoreError> {
    let mode = char_diff_mode.trim().to_lowercase();
    let mode = if mode.is_empty() { "word".to_string() } else { mode };
    if !VALID_DIFF_MODES.contains(&mode.as_str()) {
        return Err(CoreError::Invalid(format!(
            "Invalid diff_mode '{}'; expected one of ('grapheme', 'codepoint', 'word')",
            char_diff_mode
        )));
    }
    let norm = normalize.trim().to_lowercase();
    let norm = if norm.is_empty() { "none".to_string() } else { norm };
    if !VALID_NORMALIZATIONS.contains(&norm.as_str()) {
        return Err(CoreError::Invalid(format!(
            "Invalid normalize '{}'; expected one of ('none', 'nfc', 'nfd', 'nfkc', 'nfkd')",
            normalize
        )));
    }
    Ok((mode, norm))
}

struct GitOutput {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_git_bytes(dir: &Path, args: &[&str]) -> GitOutput {
    let mut full: Vec<String> = vec!["-c".to_string(), "core.quotePath=false".to_string(), "-C".to_string(), dir.to_string_lossy().to_string()];
    full.extend(args.iter().map(|s| s.to_string()));
    match Command::new("git").args(&full).output() {
        Ok(o) => GitOutput {
            code: o.status.code().unwrap_or(-1),
            stdout: o.stdout,
            stderr: o.stderr,
        },
        Err(_) => GitOutput { code: -1, stdout: Vec::new(), stderr: Vec::new() },
    }
}

pub fn find_git_root(path: &str) -> Option<PathBuf> {
    let mut cur = resolve_path(&expand_user(path));
    while !cur.is_dir() {
        let parent = cur.parent()?;
        if parent == cur {
            return None;
        }
        cur = parent.to_path_buf();
    }
    let proc = run_git_bytes(&cur, &["rev-parse", "--show-toplevel"]);
    if proc.code != 0 {
        return None;
    }
    let root_str = String::from_utf8_lossy(&proc.stdout).trim().to_string();
    if root_str.is_empty() {
        None
    } else {
        Some(resolve_path(Path::new(&root_str)))
    }
}

fn git_has_rev(repo_root: &Path, rev: &str) -> bool {
    let arg = format!("{}^{{tree}}", rev);
    run_git_bytes(repo_root, &["rev-parse", "--verify", "--quiet", &arg]).code == 0
}

fn parse_git_status_z(raw: &[u8]) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut rel_status: HashMap<String, String> = HashMap::new();
    let mut rename_sources: HashMap<String, String> = HashMap::new();
    let parts: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
    let mut i = 0usize;
    while i < parts.len() {
        let tok = parts[i];
        i += 1;
        if tok.is_empty() || tok.len() < 4 {
            continue;
        }
        let decoded = String::from_utf8_lossy(tok).to_string();
        let xy: String = decoded.chars().take(2).collect();
        let rel_p: String = decoded.chars().skip(3).collect();
        let first = xy.chars().next().unwrap_or(' ');
        let second = xy.chars().nth(1).unwrap_or(' ');
        rel_status.insert(rel_p.clone(), xy.clone());
        if (first == 'R' || first == 'C' || second == 'R' || second == 'C') && i < parts.len() {
            let orig_p = String::from_utf8_lossy(parts[i]).to_string();
            i += 1;
            if !orig_p.is_empty() {
                rename_sources.insert(rel_p.clone(), orig_p);
            }
        }
    }
    (rel_status, rename_sources)
}

pub type GitStatusMap = (HashMap<String, String>, Vec<String>, HashMap<String, String>);

pub fn get_git_status_map(repo_root: &Path) -> Result<GitStatusMap, CoreError> {
    let root = resolve_path(&expand_user(&repo_root.to_string_lossy()));
    let st_proc = run_git_bytes(&root, &["status", "--porcelain=v1", "-z", "-uall"]);
    if st_proc.code != 0 {
        let msg_src = if !st_proc.stderr.is_empty() { &st_proc.stderr } else { &st_proc.stdout };
        let msg = String::from_utf8_lossy(msg_src).trim().to_string();
        return Err(CoreError::Invalid(if msg.is_empty() {
            format!("git status failed in {}", root.display())
        } else {
            msg
        }));
    }
    let (rel_status, rename_sources) = parse_git_status_z(&st_proc.stdout);
    let abs_status: HashMap<String, String> = rel_status
        .iter()
        .map(|(rel_p, xy)| (lexical_normalize(&root.join(rel_p)).to_string_lossy().to_string(), xy.clone()))
        .collect();
    let cached_proc = run_git_bytes(&root, &["diff", "--cached", "--name-only", "-z"]);
    let mut staged: Vec<String> = Vec::new();
    if cached_proc.code == 0 {
        staged = cached_proc
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).to_string())
            .collect();
    }
    Ok((abs_status, staged, rename_sources))
}

pub fn commit_files(file_paths: &[String], commit_message: &str, push: bool) -> Result<Vec<Value>, CoreError> {
    if file_paths.is_empty() {
        return Err(CoreError::Invalid("No files selected for committing".to_string()));
    }
    let mut by_repo: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut repo_order: Vec<PathBuf> = Vec::new();
    for fp in file_paths {
        let p = expand_user(fp);
        let abs_f = lexical_normalize(&resolve_path(&p));
        let rr = find_git_root(&abs_f.to_string_lossy())
            .ok_or_else(|| CoreError::Invalid(format!("File is not inside a git repository: {}", fp)))?;
        let rel = abs_f
            .strip_prefix(&rr)
            .map(|r| r.to_path_buf())
            .unwrap_or_else(|_| abs_f.clone());
        if !by_repo.contains_key(&rr) {
            repo_order.push(rr.clone());
        }
        by_repo.entry(rr).or_default().push(path_to_posix(&rel));
    }
    repo_order.sort_by_key(|p| p.to_string_lossy().to_string());

    let mut results: Vec<Value> = Vec::new();
    for repo_root in &repo_order {
        let rels = by_repo.get(repo_root).cloned().unwrap_or_default();
        let mut unique_rels: Vec<String> = Vec::new();
        for r in &rels {
            if !unique_rels.contains(r) {
                unique_rels.push(r.clone());
            }
        }
        let (st_map, pre_staged, rename_sources) = get_git_status_map(repo_root)?;
        let mut dirty_rels: Vec<String> = Vec::new();
        let mut untracked_rels: Vec<String> = Vec::new();
        let mut pathspec_rels: Vec<String> = Vec::new();
        let mut seen_pathspec: HashSet<String> = HashSet::new();
        for rel in &unique_rels {
            let abs_f = lexical_normalize(&repo_root.join(rel)).to_string_lossy().to_string();
            let xy = st_map.get(&abs_f).cloned().unwrap_or_else(|| "clean".to_string());
            if xy == "clean" {
                continue;
            }
            dirty_rels.push(rel.clone());
            if seen_pathspec.insert(rel.clone()) {
                pathspec_rels.push(rel.clone());
            }
            if let Some(orig_rel) = rename_sources.get(rel) {
                if seen_pathspec.insert(orig_rel.clone()) {
                    pathspec_rels.push(orig_rel.clone());
                }
            }
            if xy == "??" {
                untracked_rels.push(rel.clone());
            }
        }
        if dirty_rels.is_empty() {
            results.push(json!({
                "repo_root": repo_root.to_string_lossy(),
                "committed": [],
                "sha": null,
                "pushed": false,
                "note": "No uncommitted changes among selected files.",
            }));
            continue;
        }
        let default_msg = if dirty_rels.len() == 1 {
            format!("Update {}", dirty_rels[0])
        } else {
            format!("Update {} files", dirty_rels.len())
        };
        let msg = {
            let t = commit_message.trim();
            if t.is_empty() { default_msg } else { t.to_string() }
        };
        if !untracked_rels.is_empty() {
            let flag_n = !pre_staged.is_empty();
            for chunk in untracked_rels.chunks(200) {
                let mut args: Vec<String> = vec!["add".to_string()];
                if flag_n {
                    args.push("-N".to_string());
                }
                args.push("--".to_string());
                args.extend(chunk.iter().cloned());
                let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                let add_proc = run_git_bytes(repo_root, &arg_refs);
                if add_proc.code != 0 {
                    let src = if !add_proc.stderr.is_empty() { &add_proc.stderr } else { &add_proc.stdout };
                    let txt = String::from_utf8_lossy(src).trim().to_string();
                    return Err(CoreError::Invalid(if txt.is_empty() {
                        format!("git add failed in {}", repo_root.display())
                    } else {
                        txt
                    }));
                }
            }
        }
        // Write pathspec file (NUL-separated) like Python's NamedTemporaryFile.
        let tmp_path = {
            let mut p = std::env::temp_dir();
            p.push(format!("diff_san_pathspec_{}_{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)));
            p
        };
        let mut content: Vec<u8> = Vec::new();
        for p in &pathspec_rels {
            content.extend_from_slice(p.as_bytes());
            content.push(0);
        }
        let _ = std::fs::write(&tmp_path, &content);
        let pathspec_arg = format!("--pathspec-from-file={}", tmp_path.display());
        let commit_proc = run_git_bytes(
            repo_root,
            &["commit", "--only", &pathspec_arg, "--pathspec-file-nul", "-m", &msg],
        );
        let _ = std::fs::remove_file(&tmp_path);
        let mut out_bytes = commit_proc.stdout.clone();
        out_bytes.push(b'\n');
        out_bytes.extend_from_slice(&commit_proc.stderr);
        let commit_out = String::from_utf8_lossy(&out_bytes).trim().to_string();
        if commit_proc.code != 0 {
            return Err(CoreError::Invalid(if commit_out.is_empty() {
                format!("git commit failed in {}", repo_root.display())
            } else {
                commit_out
            }));
        }
        let sha_proc = run_git_bytes(repo_root, &["rev-parse", "--short", "HEAD"]);
        let sha = if sha_proc.code == 0 {
            Some(String::from_utf8_lossy(&sha_proc.stdout).trim().to_string())
        } else {
            None
        };
        let mut entry = json!({
            "repo_root": repo_root.to_string_lossy(),
            "committed": dirty_rels,
            "sha": sha,
            "output": commit_out,
            "preserved_pre_staged": pre_staged.len(),
            "pushed": false,
        });
        if push {
            let push_proc = run_git_bytes(repo_root, &["push"]);
            let mut pb = push_proc.stdout.clone();
            pb.push(b'\n');
            pb.extend_from_slice(&push_proc.stderr);
            let push_out = String::from_utf8_lossy(&pb).trim().to_string();
            if push_proc.code == 0 {
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("pushed".to_string(), json!(true));
                    obj.insert("push_output".to_string(), json!(push_out));
                }
            } else {
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert(
                        "push_error".to_string(),
                        json!(if push_out.is_empty() {
                            format!("git push exited with code {}", push_proc.code)
                        } else {
                            push_out
                        }),
                    );
                }
            }
        }
        results.push(entry);
    }
    Ok(results)
}

fn path_to_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

pub fn read_git_blob(repo_root: &Path, rel_path: &str, rev: &str) -> Option<Vec<u8>> {
    let clean_rel = rel_path.trim_start_matches('/');
    let spec = format!("{}:{}", rev, clean_rel);
    let proc = run_git_bytes(repo_root, &["show", &spec]);
    if proc.code != 0 {
        None
    } else {
        Some(proc.stdout)
    }
}

fn is_tracked_in_index(repo_root: &Path, rel_path: &str) -> bool {
    let clean_rel = rel_path.trim_start_matches('/');
    run_git_bytes(repo_root, &["ls-files", "--error-unmatch", "--", clean_rel]).code == 0
}

fn decode_text_or_binary(raw: Option<&[u8]>) -> (Option<String>, bool) {
    match raw {
        None => (None, false),
        Some(bytes) => {
            let head_len = bytes.len().min(8192);
            if bytes[..head_len].contains(&0) {
                (None, true)
            } else {
                (Some(String::from_utf8_lossy(bytes).to_string()), false)
            }
        }
    }
}

fn count_patch_stats(patch: &str) -> (i64, i64) {
    let (mut adds, mut dels) = (0i64, 0i64);
    for ln in patch.lines() {
        if ln.starts_with("+++") || ln.starts_with("---") {
            continue;
        }
        if ln.starts_with('+') {
            adds += 1;
        } else if ln.starts_with('-') {
            dels += 1;
        }
    }
    (adds, dels)
}

#[allow(clippy::too_many_arguments)]
fn compute_item_from_bytes(
    item_id: &str,
    title: &str,
    mode: &str,
    status: &str,
    left_label: &str,
    right_label: &str,
    left_bytes: Option<&[u8]>,
    right_bytes: Option<&[u8]>,
    left_path: Option<String>,
    right_path: Option<String>,
    repo_root: Option<String>,
    rel_path: Option<String>,
    rev: &str,
    display_name: &str,
    previous_name: Option<&str>,
    char_diff_mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> LocalDiffItem {
    let (left_text, left_bin) = decode_text_or_binary(left_bytes);
    let (right_text, right_bin) = decode_text_or_binary(right_bytes);
    let base = |is_binary: bool, additions: i64, deletions: i64, patch: String, hunks: Vec<DiffHunk>| LocalDiffItem {
        id: item_id.to_string(),
        title: title.to_string(),
        mode: mode.to_string(),
        status: status.to_string(),
        left_label: left_label.to_string(),
        right_label: right_label.to_string(),
        left_path: left_path.clone(),
        right_path: right_path.clone(),
        repo_root: repo_root.clone(),
        rel_path: rel_path.clone(),
        rev: rev.to_string(),
        additions,
        deletions,
        is_binary,
        patch,
        hunks,
    };
    if left_bin || right_bin {
        return base(true, 0, 0, String::new(), Vec::new());
    }
    let patch = build_unified_patch_from_texts(
        left_text.as_deref(),
        right_text.as_deref(),
        display_name,
        previous_name,
        3,
    );
    let (adds, dels) = count_patch_stats(&patch);
    let existing = if patch.is_empty() { None } else { Some(patch.as_str()) };
    let hunk = build_full_file_hunk(
        left_text.as_deref(),
        right_text.as_deref(),
        existing,
        char_diff_mode,
        normalize,
        ignore_punct,
    );
    base(false, adds, dels, patch, vec![hunk])
}

pub fn compare_two_files(
    left_path: &str,
    right_path: &str,
    char_diff_mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> Result<LocalDiffItem, CoreError> {
    let (diff_mode, norm_form) = validate_diff_options(char_diff_mode, normalize)?;
    let lp = resolve_path(&expand_user(left_path));
    let rp = resolve_path(&expand_user(right_path));
    if !lp.is_file() {
        return Err(CoreError::NotFound(format!("Left file not found: {}", lp.display())));
    }
    if !rp.is_file() {
        return Err(CoreError::NotFound(format!("Right file not found: {}", rp.display())));
    }
    let l_bytes = std::fs::read(&lp).map_err(|e| CoreError::Invalid(e.to_string()))?;
    let r_bytes = std::fs::read(&rp).map_err(|e| CoreError::Invalid(e.to_string()))?;
    let status = if l_bytes == r_bytes { "unchanged" } else { "modified" };
    let lp_name = lp.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let rp_name = rp.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let title = if lp_name != rp_name {
        format!("{} ↔ {}", lp_name, rp_name)
    } else {
        format!("{} ↔ {}", lp.display(), rp.display())
    };
    Ok(compute_item_from_bytes(
        "pair:0",
        &title,
        "file_pair",
        status,
        &lp.to_string_lossy(),
        &rp.to_string_lossy(),
        Some(&l_bytes),
        Some(&r_bytes),
        Some(lp.to_string_lossy().to_string()),
        Some(rp.to_string_lossy().to_string()),
        None,
        None,
        "",
        &rp_name.clone(),
        Some(&lp_name.clone()),
        &diff_mode,
        &norm_form,
        ignore_punct,
    ))
}

pub fn compare_file_with_head(
    file_path: &str,
    rev: &str,
    old_rel_path: Option<&str>,
    item_id: Option<&str>,
    char_diff_mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> Result<LocalDiffItem, CoreError> {
    let (diff_mode, norm_form) = validate_diff_options(char_diff_mode, normalize)?;
    let clean_rev = {
        let t = rev.trim();
        if t.is_empty() { DEFAULT_REV.to_string() } else { t.to_string() }
    };
    let target = resolve_path(&expand_user(file_path));
    if target.is_dir() {
        return Err(CoreError::Invalid(format!("Expected file path, got directory: {}", target.display())));
    }
    let repo_root = find_git_root(&target.to_string_lossy())
        .ok_or_else(|| CoreError::Invalid(format!("Not inside a git repository: {}", target.display())))?;
    let rel_path = path_to_posix(
        target
            .strip_prefix(&repo_root)
            .map_err(|_| CoreError::Invalid(format!("File {} is outside git repository {}", target.display(), repo_root.display())))?,
    );
    let blob_rel = old_rel_path.unwrap_or(&rel_path).to_string();
    let has_rev = git_has_rev(&repo_root, &clean_rev);
    let head_bytes = if has_rev { read_git_blob(&repo_root, &blob_rel, &clean_rev) } else { None };
    let work_bytes = if target.is_file() { std::fs::read(&target).ok() } else { None };
    if head_bytes.is_none() && work_bytes.is_none() {
        return Err(CoreError::NotFound(format!("File not found on disk or at {}: {}", clean_rev, target.display())));
    }
    let is_renamed = old_rel_path.map(|o| o != rel_path).unwrap_or(false);
    let status = if is_renamed {
        "renamed"
    } else if head_bytes.is_none() && work_bytes.is_some() {
        if is_tracked_in_index(&repo_root, &rel_path) { "added" } else { "untracked" }
    } else if head_bytes.is_some() && work_bytes.is_none() {
        "deleted"
    } else if head_bytes == work_bytes {
        "unchanged"
    } else {
        "modified"
    };
    let left_lbl = if head_bytes.is_some() {
        if is_renamed {
            format!("{}:{}", clean_rev, blob_rel)
        } else {
            clean_rev.clone()
        }
    } else {
        format!("(absent in {})", clean_rev)
    };
    let right_lbl = if work_bytes.is_some() {
        if is_renamed {
            format!("WORKING:{}", rel_path)
        } else {
            "WORKING".to_string()
        }
    } else {
        "(deleted on disk)".to_string()
    };
    let iid = item_id.map(|s| s.to_string()).unwrap_or_else(|| format!("head:{}", rel_path));
    Ok(compute_item_from_bytes(
        &iid,
        &rel_path.clone(),
        "git_head",
        status,
        &left_lbl,
        &right_lbl,
        head_bytes.as_deref(),
        work_bytes.as_deref(),
        None,
        if work_bytes.is_some() { Some(target.to_string_lossy().to_string()) } else { None },
        Some(repo_root.to_string_lossy().to_string()),
        Some(rel_path.clone()),
        &clean_rev,
        &rel_path.clone(),
        old_rel_path,
        &diff_mode,
        &norm_form,
        ignore_punct,
    ))
}

fn parse_numstat_z(raw: &[u8]) -> HashMap<String, (i64, i64)> {
    let mut stats: HashMap<String, (i64, i64)> = HashMap::new();
    let parts: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
    let mut i = 0usize;
    while i < parts.len() {
        let tok = parts[i];
        i += 1;
        if tok.is_empty() {
            continue;
        }
        let decoded = String::from_utf8_lossy(tok).to_string();
        let fields: Vec<&str> = decoded.splitn(3, '\t').collect();
        if fields.len() != 3 {
            continue;
        }
        let (add_s, del_s, path_s) = (fields[0], fields[1], fields[2]);
        let adds: i64 = if !add_s.is_empty() && add_s.chars().all(|c| c.is_ascii_digit()) { add_s.parse().unwrap_or(0) } else { 0 };
        let dels: i64 = if !del_s.is_empty() && del_s.chars().all(|c| c.is_ascii_digit()) { del_s.parse().unwrap_or(0) } else { 0 };
        if path_s.is_empty() && i + 1 < parts.len() {
            let _old_p = String::from_utf8_lossy(parts[i]).to_string();
            let new_p = String::from_utf8_lossy(parts[i + 1]).to_string();
            i += 2;
            stats.insert(new_p, (adds, dels));
        } else {
            stats.insert(path_s.to_string(), (adds, dels));
        }
    }
    stats
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub rel_path: String,
    pub old_rel_path: Option<String>,
    pub status: String,
    pub additions: i64,
    pub deletions: i64,
}

fn parse_name_status_z(raw: &[u8]) -> Vec<DirEntry> {
    let parts: Vec<String> = raw.split(|b| *b == 0).map(|p| String::from_utf8_lossy(p).to_string()).collect();
    let status_names: HashMap<char, &str> = [
        ('M', "modified"),
        ('A', "added"),
        ('D', "deleted"),
        ('T', "typechange"),
        ('U', "unmerged"),
    ]
    .into_iter()
    .collect();
    let mut entries = Vec::new();
    let mut i = 0usize;
    while i < parts.len() {
        let st_code = &parts[i];
        i += 1;
        if st_code.is_empty() {
            continue;
        }
        let kind = st_code.chars().next().unwrap();
        if kind == 'R' || kind == 'C' {
            if i + 1 >= parts.len() {
                break;
            }
            let old_p = parts[i].clone();
            let new_p = parts[i + 1].clone();
            i += 2;
            entries.push(DirEntry {
                rel_path: new_p,
                old_rel_path: Some(old_p),
                status: if kind == 'R' { "renamed".to_string() } else { "copied".to_string() },
                additions: 0,
                deletions: 0,
            });
        } else {
            if i >= parts.len() {
                break;
            }
            let rel_p = parts[i].clone();
            i += 1;
            entries.push(DirEntry {
                rel_path: rel_p,
                old_rel_path: None,
                status: status_names.get(&kind).unwrap_or(&"modified").to_string(),
                additions: 0,
                deletions: 0,
            });
        }
    }
    entries
}

pub fn discover_git_dir_entries(target_dir: &str, rev: &str) -> (Option<PathBuf>, Vec<DirEntry>) {
    let clean_rev = {
        let t = rev.trim();
        if t.is_empty() { DEFAULT_REV.to_string() } else { t.to_string() }
    };
    let target = resolve_path(&expand_user(target_dir));
    let Some(repo_root) = find_git_root(&target.to_string_lossy()) else {
        return (None, Vec::new());
    };
    let rel_scope = path_to_posix(target.strip_prefix(&repo_root).unwrap_or(Path::new("")));
    let scope_args: Vec<String> = if !rel_scope.is_empty() && rel_scope != "." {
        vec!["--".to_string(), rel_scope.clone()]
    } else {
        Vec::new()
    };
    let scope_refs: Vec<&str> = scope_args.iter().map(|s| s.as_str()).collect();

    let mut entries: Vec<DirEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if git_has_rev(&repo_root, &clean_rev) {
        let mut ns_args: Vec<&str> = vec!["diff", "--name-status", "-z", &clean_rev];
        ns_args.extend(scope_refs.iter());
        let ns_proc = run_git_bytes(&repo_root, &ns_args);
        let mut num_args: Vec<&str> = vec!["diff", "--numstat", "-z", &clean_rev];
        num_args.extend(scope_refs.iter());
        let num_proc = run_git_bytes(&repo_root, &num_args);
        let numstat = if num_proc.code == 0 { parse_numstat_z(&num_proc.stdout) } else { HashMap::new() };
        if ns_proc.code == 0 {
            for mut ent in parse_name_status_z(&ns_proc.stdout) {
                seen.insert(ent.rel_path.clone());
                let (a, d) = numstat.get(&ent.rel_path).copied().unwrap_or((0, 0));
                ent.additions = a;
                ent.deletions = d;
                entries.push(ent);
            }
        }
    }
    let mut ut_args: Vec<&str> = vec!["ls-files", "--others", "--exclude-standard", "-z"];
    ut_args.extend(scope_refs.iter());
    let ut_proc = run_git_bytes(&repo_root, &ut_args);
    if ut_proc.code == 0 {
        for raw_p in ut_proc.stdout.split(|b| *b == 0) {
            let rp = String::from_utf8_lossy(raw_p).to_string();
            if rp.is_empty() || seen.contains(&rp) {
                continue;
            }
            seen.insert(rp.clone());
            let disk_file = repo_root.join(&rp);
            let mut line_cnt: i64 = 0;
            if disk_file.is_file() {
                if let Ok(bytes) = std::fs::read(&disk_file) {
                    let head = &bytes[..bytes.len().min(8192)];
                    if !head.contains(&0) {
                        line_cnt = String::from_utf8_lossy(&bytes).split_inclusive('\n').count() as i64;
                    }
                }
            }
            entries.push(DirEntry {
                rel_path: rp,
                old_rel_path: None,
                status: "untracked".to_string(),
                additions: line_cnt,
                deletions: 0,
            });
        }
    }
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    (Some(repo_root), entries)
}

pub fn resolve_spec_from_paths(paths: &[String], rev: &str, force_head: bool) -> LocalDiffSpec {
    let clean_rev = {
        let t = rev.trim();
        if t.is_empty() { DEFAULT_REV.to_string() } else { t.to_string() }
    };
    let raw_paths: Vec<String> = paths.iter().filter(|p| !p.trim().is_empty()).cloned().collect();
    if raw_paths.is_empty() {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        return LocalDiffSpec {
            mode: "git_dir".to_string(),
            paths: vec![cwd.to_string_lossy().to_string()],
            rev: clean_rev,
            ..Default::default()
        };
    }
    if raw_paths.len() == 2 && !force_head {
        let p0 = resolve_path(&expand_user(&raw_paths[0]));
        let p1 = resolve_path(&expand_user(&raw_paths[1]));
        if !p0.is_dir() && !p1.is_dir() {
            return LocalDiffSpec {
                mode: "file_pair".to_string(),
                left_path: Some(p0.to_string_lossy().to_string()),
                right_path: Some(p1.to_string_lossy().to_string()),
                rev: clean_rev,
                ..Default::default()
            };
        }
    }
    if raw_paths.len() == 1 {
        let resolved = resolve_path(&expand_user(&raw_paths[0]));
        if resolved.is_dir() {
            return LocalDiffSpec {
                mode: "git_dir".to_string(),
                paths: vec![resolved.to_string_lossy().to_string()],
                rev: clean_rev,
                ..Default::default()
            };
        }
        return LocalDiffSpec {
            mode: "git_head".to_string(),
            paths: vec![resolved.to_string_lossy().to_string()],
            rev: clean_rev,
            ..Default::default()
        };
    }
    let resolved_list: Vec<String> = raw_paths
        .iter()
        .map(|x| resolve_path(&expand_user(x)).to_string_lossy().to_string())
        .collect();
    LocalDiffSpec {
        mode: "git_head".to_string(),
        paths: resolved_list,
        rev: clean_rev,
        ..Default::default()
    }
}

pub fn build_diff_workspace(
    spec: &LocalDiffSpec,
    active_id: Option<&str>,
    char_diff_mode: &str,
    normalize: &str,
    ignore_punct: bool,
    allow_missing_committed: bool,
) -> Result<Value, CoreError> {
    let (diff_mode, norm_form) = validate_diff_options(char_diff_mode, normalize)?;
    let clean_rev = {
        let t = spec.rev.trim();
        if t.is_empty() { DEFAULT_REV.to_string() } else { t.to_string() }
    };

    if spec.mode == "file_pair" {
        let (lp, rp) = match (&spec.left_path, &spec.right_path) {
            (Some(l), Some(r)) => (l.clone(), r.clone()),
            _ => return Err(CoreError::Invalid("Both left_path and right_path are required in 2-file mode".to_string())),
        };
        let item = compare_two_files(&lp, &rp, &diff_mode, &norm_form, ignore_punct)?;
        let payload = item.to_value(true);
        return Ok(json!({
            "spec": spec.to_value(),
            "repo_root": null,
            "items": [payload.clone()],
            "active_item": payload,
            "commit_files": [],
            "repo_staged": {},
        }));
    }

    if spec.mode == "git_head" {
        if spec.paths.is_empty() {
            return Err(CoreError::Invalid("At least one file path is required in Git vs revision mode".to_string()));
        }
        let mut built_items: Vec<LocalDiffItem> = Vec::new();
        let mut repo_fallback: Option<String> = None;
        for (idx, p) in spec.paths.iter().enumerate() {
            let iid = format!("head:{}:{}", idx, Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
            match compare_file_with_head(p, &clean_rev, None, Some(&iid), &diff_mode, &norm_form, ignore_punct) {
                Ok(item) => built_items.push(item),
                Err(CoreError::NotFound(msg)) => {
                    if !allow_missing_committed {
                        return Err(CoreError::NotFound(msg));
                    }
                    match find_git_root(p) {
                        Some(rr) => {
                            if repo_fallback.is_none() {
                                repo_fallback = Some(rr.to_string_lossy().to_string());
                            }
                        }
                        None => return Err(CoreError::NotFound(msg)),
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let changed_items: Vec<&LocalDiffItem> = built_items.iter().filter(|it| it.status != "unchanged").collect();
        let chosen = active_id
            .and_then(|aid| changed_items.iter().find(|it| it.id == aid).copied())
            .or_else(|| changed_items.first().copied());
        let chosen_dict = chosen.map(|c| c.to_value(true));
        let item_summaries: Vec<Value> = changed_items
            .iter()
            .map(|it| {
                if let Some(c) = chosen {
                    if it.id == c.id {
                        return c.to_value(true);
                    }
                }
                it.to_value(false)
            })
            .collect();
        let mut git_cache: HashMap<String, GitStatusMap> = HashMap::new();
        let mut commit_files: Vec<Value> = Vec::new();
        let mut repo_staged: serde_json::Map<String, Value> = serde_json::Map::new();
        let mut seen_commit_paths: HashSet<String> = HashSet::new();
        for it in &built_items {
            let (Some(repo_root_s), Some(rel_path)) = (&it.repo_root, &it.rel_path) else { continue };
            if !git_cache.contains_key(repo_root_s) {
                let map = get_git_status_map(Path::new(repo_root_s))?;
                repo_staged.insert(repo_root_s.clone(), json!(map.1));
                git_cache.insert(repo_root_s.clone(), map);
            }
            let (st_map, _, rename_sources) = git_cache.get(repo_root_s).unwrap();
            let abs_f = lexical_normalize(&Path::new(repo_root_s).join(rel_path)).to_string_lossy().to_string();
            if !seen_commit_paths.insert(abs_f.clone()) {
                continue;
            }
            let xy = st_map.get(&abs_f).cloned().unwrap_or_else(|| "clean".to_string());
            if xy == "clean" {
                continue;
            }
            commit_files.push(json!({
                "item_id": if it.status != "unchanged" { json!(it.id) } else { Value::Null },
                "file_path": abs_f,
                "rel_path": rel_path,
                "old_rel_path": rename_sources.get(rel_path).cloned(),
                "repo_root": repo_root_s,
                "git_xy": xy,
                "dirty": true,
                "status": it.status,
                "additions": it.additions,
                "deletions": it.deletions,
                "exists_on_disk": Path::new(&abs_f).is_file(),
            }));
        }
        commit_files.sort_by(|a, b| {
            a.get("rel_path").and_then(|v| v.as_str()).cmp(&b.get("rel_path").and_then(|v| v.as_str()))
        });
        let root_out = chosen
            .and_then(|c| c.repo_root.clone())
            .or_else(|| built_items.first().and_then(|it| it.repo_root.clone()))
            .or(repo_fallback);
        return Ok(json!({
            "spec": spec.to_value(),
            "repo_root": root_out,
            "items": item_summaries,
            "active_item": chosen_dict.unwrap_or(Value::Null),
            "commit_files": commit_files,
            "repo_staged": repo_staged,
        }));
    }

    // git_dir mode
    let dir_path = resolve_path(&expand_user(spec.paths.first().map(|s| s.as_str()).unwrap_or(".")));
    if !dir_path.is_dir() {
        return Err(CoreError::NotFound(format!("Directory not found: {}", dir_path.display())));
    }
    build_git_dir_workspace(spec, &dir_path, &clean_rev, active_id, &diff_mode, &norm_form, ignore_punct)
}

#[allow(clippy::too_many_arguments)]
fn build_git_dir_workspace(
    spec: &LocalDiffSpec,
    dir_path: &Path,
    clean_rev: &str,
    active_id: Option<&str>,
    diff_mode: &str,
    norm_form: &str,
    ignore_punct: bool,
) -> Result<Value, CoreError> {
    let (repo_root_opt, entries) = discover_git_dir_entries(&dir_path.to_string_lossy(), clean_rev);
    let Some(repo_root) = repo_root_opt else {
        return Ok(json!({
            "spec": spec.to_value(),
            "repo_root": null,
            "items": [],
            "active_item": null,
            "commit_files": [],
            "repo_staged": {},
        }));
    };
    let (st_map, pre_staged, rename_sources) = get_git_status_map(&repo_root)?;
    let mut repo_staged = serde_json::Map::new();
    repo_staged.insert(repo_root.to_string_lossy().to_string(), json!(pre_staged));

    let mut summary_items: Vec<Value> = Vec::new();
    let mut by_id: HashMap<String, DirEntry> = HashMap::new();
    let mut commit_files_by_rel: HashMap<String, Value> = HashMap::new();
    for ent in &entries {
        let rel_p = &ent.rel_path;
        let old_rp = rename_sources.get(rel_p).cloned().or_else(|| ent.old_rel_path.clone());
        let iid = format!("head:{}", rel_p);
        let disk_p = repo_root.join(rel_p);
        let abs_f = lexical_normalize(&disk_p).to_string_lossy().to_string();
        let xy = st_map.get(&abs_f).cloned().unwrap_or_else(|| "clean".to_string());
        let summary_item = LocalDiffItem {
            id: iid.clone(),
            title: rel_p.clone(),
            mode: "git_head".to_string(),
            status: ent.status.clone(),
            left_label: if ent.status != "untracked" {
                format!("{}:{}", clean_rev, old_rp.as_deref().unwrap_or(rel_p))
            } else {
                format!("(absent in {})", clean_rev)
            },
            right_label: if disk_p.is_file() {
                format!("WORKING:{}", rel_p)
            } else {
                "(deleted on disk)".to_string()
            },
            left_path: None,
            right_path: if disk_p.is_file() { Some(disk_p.to_string_lossy().to_string()) } else { None },
            repo_root: Some(repo_root.to_string_lossy().to_string()),
            rel_path: Some(rel_p.clone()),
            rev: clean_rev.to_string(),
            additions: ent.additions,
            deletions: ent.deletions,
            is_binary: false,
            patch: String::new(),
            hunks: Vec::new(),
        };
        summary_items.push(summary_item.to_value(false));
        by_id.insert(iid.clone(), ent.clone());
        commit_files_by_rel.insert(
            rel_p.clone(),
            json!({
                "item_id": iid,
                "file_path": abs_f,
                "rel_path": rel_p,
                "old_rel_path": old_rp,
                "repo_root": repo_root.to_string_lossy(),
                "git_xy": xy,
                "dirty": xy != "clean",
                "status": ent.status,
                "additions": ent.additions,
                "deletions": ent.deletions,
                "exists_on_disk": disk_p.is_file(),
            }),
        );
    }

    let rel_scope = path_to_posix(dir_path.strip_prefix(&repo_root).unwrap_or(Path::new("")));
    let scope_prefix = if rel_scope.is_empty() || rel_scope == "." {
        String::new()
    } else {
        format!("{}/", rel_scope)
    };
    let mut sorted_abs: Vec<String> = st_map.keys().cloned().collect();
    sorted_abs.sort();
    for abs_f in sorted_abs {
        let xy = st_map.get(&abs_f).cloned().unwrap_or_default();
        let rel_p = path_to_posix(Path::new(&abs_f).strip_prefix(&repo_root).unwrap_or(Path::new(&abs_f)));
        if !scope_prefix.is_empty() && rel_p != rel_scope && !rel_p.starts_with(&scope_prefix) {
            continue;
        }
        if commit_files_by_rel.contains_key(&rel_p) {
            continue;
        }
        commit_files_by_rel.insert(
            rel_p.clone(),
            json!({
                "item_id": null,
                "file_path": abs_f,
                "rel_path": rel_p,
                "old_rel_path": rename_sources.get(&rel_p).cloned(),
                "repo_root": repo_root.to_string_lossy(),
                "git_xy": xy,
                "dirty": xy != "clean",
                "status": if xy == "??" { "untracked" } else if xy.contains('D') { "deleted" } else { "modified" },
                "additions": 0,
                "deletions": 0,
                "exists_on_disk": Path::new(&abs_f).is_file(),
            }),
        );
    }

    let mut commit_files: Vec<Value> = commit_files_by_rel.into_values().collect();
    commit_files.sort_by(|a, b| {
        let da = a.get("dirty").and_then(|v| v.as_bool()).unwrap_or(false);
        let db = b.get("dirty").and_then(|v| v.as_bool()).unwrap_or(false);
        db.cmp(&da).then_with(|| {
            a.get("rel_path").and_then(|v| v.as_str()).cmp(&b.get("rel_path").and_then(|v| v.as_str()))
        })
    });

    if summary_items.is_empty() {
        return Ok(json!({
            "spec": spec.to_value(),
            "repo_root": repo_root.to_string_lossy(),
            "items": [],
            "active_item": null,
            "commit_files": commit_files,
            "repo_staged": repo_staged,
        }));
    }

    let target_id = match active_id {
        Some(aid) if by_id.contains_key(aid) => aid.to_string(),
        _ => summary_items[0].get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
    };
    let chosen_ent = by_id.get(&target_id).cloned().unwrap_or_else(|| entries[0].clone());
    let active_obj = compare_file_with_head(
        &repo_root.join(&chosen_ent.rel_path).to_string_lossy(),
        clean_rev,
        chosen_ent.old_rel_path.as_deref(),
        Some(&target_id),
        diff_mode,
        norm_form,
        ignore_punct,
    )?
    .to_value(true);
    let items_out: Vec<Value> = summary_items
        .into_iter()
        .map(|s| {
            if s.get("id").and_then(|v| v.as_str()) == Some(target_id.as_str()) {
                active_obj.clone()
            } else {
                s
            }
        })
        .collect();
    Ok(json!({
        "spec": spec.to_value(),
        "repo_root": repo_root.to_string_lossy(),
        "items": items_out,
        "active_item": active_obj,
        "commit_files": commit_files,
        "repo_staged": repo_staged,
    }))
}
