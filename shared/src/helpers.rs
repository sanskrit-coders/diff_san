//! Shared local desktop integration and server helpers for diff_san tools.
//! Rust port of `pull_requests_san/local_helpers.py` (server discovery
//! registry format is intentionally identical so Python and Rust instances
//! interoperate during transition).

use std::collections::HashSet;
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::stream::{self, Stream};
use serde_json::{json, Value};

pub const LOCAL_PULL_DELAY_SECONDS: f64 = 60.0;
pub const LOCAL_PULL_TIMEOUT_SECONDS: f64 = 120.0;

#[derive(Debug, Clone, PartialEq)]
pub enum HelperError {
    NotFound(String),
    Invalid(String),
    Runtime(String),
}

impl std::fmt::Display for HelperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HelperError::NotFound(m) | HelperError::Invalid(m) | HelperError::Runtime(m) => write!(f, "{}", m),
        }
    }
}

impl std::error::Error for HelperError {}

pub fn which_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(p) {
        Ok(md) => md.is_file() && md.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

fn resolve_strict_executable(cand: &Path) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(cand).ok()?;
    if resolved.is_file() {
        if is_executable_file(cand) {
            return Some(cand.to_path_buf());
        }
        if is_executable_file(&resolved) {
            return Some(resolved);
        }
    }
    None
}

pub fn resolve_idea_binary() -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(w) = which_in_path("idea") {
        candidates.push(w);
    }
    if let Some(home) = home_dir() {
        candidates.push(home.join(".local/share/JetBrains/Toolbox/apps/intellij-idea/bin/idea"));
        let scripts_dir = home.join(".local/share/JetBrains/Toolbox/scripts");
        if scripts_dir.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&scripts_dir) {
                let mut extras: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_file() && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("idea")))
                    .collect();
                extras.sort();
                candidates.extend(extras);
            }
        }
    }
    for fallback in ["idea.sh", "jetbrains-idea"] {
        if let Some(w) = which_in_path(fallback) {
            candidates.push(w);
        }
    }
    for cand in &candidates {
        if let Some(p) = resolve_strict_executable(cand) {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

pub fn resolve_vscode_binary() -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for name in ["code", "code-insiders", "codium"] {
        if let Some(w) = which_in_path(name) {
            candidates.push(w);
        }
    }
    for p_str in ["/usr/bin/code", "/usr/local/bin/code", "/snap/bin/code"] {
        candidates.push(PathBuf::from(p_str));
    }
    if let Some(home) = home_dir() {
        candidates.push(home.join(".local/bin/code"));
    }
    for cand in &candidates {
        if let Some(p) = resolve_strict_executable(cand) {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

pub fn resolve_goldendict_binary() -> Option<String> {
    for name in ["goldendict", "goldendict-ng"] {
        if let Some(w) = which_in_path(name) {
            return Some(w.to_string_lossy().to_string());
        }
    }
    None
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn expand_user_path(p: &str) -> PathBuf {
    expand_user(p)
}

pub fn canonical_or_lexical(p: &Path) -> PathBuf {
    resolve_path(p)
}

fn expand_user(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    } else if p == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    PathBuf::from(p)
}

fn resolve_path(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        }
    })
}

fn spawn_detached(cmd: &mut Command) {
    let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).stdin(Stdio::null()).spawn();
}

pub fn open_path_in_intellij(target_path: &str, line: Option<i64>) -> Result<Value, HelperError> {
    let target = resolve_path(&expand_user(target_path));
    if !target.is_file() {
        return Err(HelperError::NotFound(format!("Local file not found: {}", target.display())));
    }
    let idea_bin = resolve_idea_binary()
        .ok_or_else(|| HelperError::Runtime("IntelliJ IDEA CLI binary ('idea') not found".to_string()))?;
    let mut cmd = vec![idea_bin];
    if let Some(l) = line {
        if l >= 1 {
            cmd.push("--line".to_string());
            cmd.push(l.to_string());
        }
    }
    cmd.push(target.to_string_lossy().to_string());
    spawn_detached(Command::new(&cmd[0]).args(&cmd[1..]));
    Ok(json!({"ok": true, "file_path": target.to_string_lossy(), "line": line, "command": cmd}))
}

pub fn open_path_in_vscode(target_path: &str, line: Option<i64>) -> Result<Value, HelperError> {
    let target = resolve_path(&expand_user(target_path));
    if !target.is_file() {
        return Err(HelperError::NotFound(format!("Local file not found: {}", target.display())));
    }
    let code_bin = resolve_vscode_binary()
        .ok_or_else(|| HelperError::Runtime("VS Code CLI binary ('code') not found".to_string()))?;
    let mut cmd = vec![code_bin];
    if let Some(l) = line {
        if l >= 1 {
            cmd.push("--goto".to_string());
            cmd.push(format!("{}:{}", target.display(), l));
        } else {
            cmd.push(target.to_string_lossy().to_string());
        }
    } else {
        cmd.push(target.to_string_lossy().to_string());
    }
    spawn_detached(Command::new(&cmd[0]).args(&cmd[1..]));
    Ok(json!({"ok": true, "file_path": target.to_string_lossy(), "line": line, "command": cmd}))
}

pub fn open_local_file_in_intellij(local_org_dir: &str, repo: &str, rel_path: &str, line: Option<i64>) -> Result<Value, HelperError> {
    if repo.is_empty() || repo.contains('/') || repo.contains('\\') || repo == "." || repo == ".." {
        return Err(HelperError::Invalid("Invalid repository name".to_string()));
    }
    if rel_path.is_empty() || Path::new(rel_path).is_absolute() {
        return Err(HelperError::Invalid("Invalid relative file path".to_string()));
    }
    let org_root = resolve_path(&expand_user(local_org_dir));
    let repo_root = resolve_path(&org_root.join(repo));
    if !repo_root.starts_with(&org_root) {
        return Err(HelperError::Invalid("Invalid repository path outside org directory".to_string()));
    }
    let target = resolve_path(&repo_root.join(rel_path));
    if !target.starts_with(&repo_root) {
        return Err(HelperError::Invalid("Invalid local path outside repository directory".to_string()));
    }
    open_path_in_intellij(&target.to_string_lossy(), line)
}

fn strip_accents(word: &str) -> String {
    word.chars()
        .filter(|ch| {
            let cp = *ch as u32;
            !(0x0951..=0x0954).contains(&cp) && !(0x1cd0..=0x1cff).contains(&cp) && !(0x0300..=0x036f).contains(&cp)
        })
        .collect()
}

pub fn open_in_goldendict(word: &str) -> Result<Value, HelperError> {
    let query = strip_accents(word).trim().to_string();
    if query.is_empty() {
        return Err(HelperError::Invalid("Empty lookup word".to_string()));
    }
    let gd_bin = resolve_goldendict_binary()
        .ok_or_else(|| HelperError::Runtime("GoldenDict CLI binary ('goldendict') not found".to_string()))?;
    let cmd = vec![gd_bin, query.clone()];
    spawn_detached(Command::new(&cmd[0]).arg(&cmd[1]));
    Ok(json!({"ok": true, "word": query, "command": cmd}))
}

pub fn open_url_in_browser(url: &str) -> Result<Value, HelperError> {
    let cleaned = url.trim();
    let valid = {
        let lower = cleaned.to_lowercase();
        lower.starts_with("https://github.com/")
            && !lower.contains('@')
            && !cleaned.contains("://github.com@")
    };
    // Mirror Python urlparse validation: scheme https, host exactly github.com, no credentials.
    let valid = valid && {
        let after = cleaned.split("://").nth(1).unwrap_or("");
        let authority = after.split('/').next().unwrap_or("");
        authority.eq_ignore_ascii_case("github.com")
    };
    if !valid {
        return Err(HelperError::Invalid(format!(
            "Only https://github.com/ URLs are allowed, got '{}'",
            cleaned
        )));
    }
    let opened = launch_browser_url(cleaned);
    Ok(json!({"ok": opened, "url": cleaned}))
}

fn launch_browser_url(url: &str) -> bool {
    if let Some(xdg) = which_in_path("xdg-open") {
        return Command::new(xdg).arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok();
    }
    false
}

pub fn find_free_port(preferred: u16) -> u16 {
    let mut candidates: Vec<u16> = vec![preferred];
    candidates.extend(((preferred as u32 + 1)..=(preferred as u32 + 29).min(65535)).map(|p| p as u16));
    candidates.push(0);
    for port in candidates {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port as u16)) {
            return listener.local_addr().map(|a| a.port()).unwrap_or(preferred);
        }
    }
    preferred
}

fn active_x11_window_id() -> Option<String> {
    if std::env::var_os("DISPLAY").is_none() {
        return None;
    }
    let xdotool = which_in_path("xdotool")?;
    let out = Command::new(xdotool).arg("getactivewindow").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) {
        Some(text)
    } else {
        None
    }
}

fn raise_window_by_pid_or_title(pid: Option<i64>, title: &str, timeout_seconds: f64) {
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    let xdotool = which_in_path("xdotool");
    let wmctrl = which_in_path("wmctrl");
    if xdotool.is_none() && wmctrl.is_none() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_seconds.max(0.1));
    while Instant::now() < deadline {
        let mut activated = false;
        if let (Some(xd), Some(pid)) = (&xdotool, pid) {
            if let Ok(out) = Command::new(xd).args(["search", "--onlyvisible", "--pid", &pid.to_string()]).output() {
                for wid in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                    if wid.chars().all(|c| c.is_ascii_digit()) {
                        let _ = Command::new(xd).args(["windowactivate", wid]).stdout(Stdio::null()).stderr(Stdio::null()).status();
                        let _ = Command::new(xd).args(["windowraise", wid]).stdout(Stdio::null()).stderr(Stdio::null()).status();
                        activated = true;
                    }
                }
            }
        }
        if !activated {
            if let (Some(wm), false) = (&wmctrl, title.is_empty()) {
                let res = Command::new(wm).args(["-F", "-a", title]).stdout(Stdio::null()).stderr(Stdio::null()).status();
                if res.map(|s| s.success()).unwrap_or(false) {
                    activated = true;
                }
            }
        }
        if activated {
            return;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

pub fn pick_directory_dialog(initial_dir: Option<&str>, title: &str, fallback_dir: Option<&str>) -> Option<String> {
    let mut start = match initial_dir {
        Some(d) if Path::new(d).is_dir() => d.to_string(),
        _ => fallback_dir
            .map(|s| s.to_string())
            .unwrap_or_else(|| home_dir().map(|h| h.join("gitland/vishvAsa").to_string_lossy().to_string()).unwrap_or_default()),
    };
    if !Path::new(&start).is_dir() {
        start = home_dir().map(|h| h.to_string_lossy().to_string()).unwrap_or_default();
    }
    if let Some(zenity) = which_in_path("zenity") {
        let mut cmd = vec![
            zenity.to_string_lossy().to_string(),
            "--file-selection".to_string(),
            "--directory".to_string(),
            format!("--title={}", title),
            "--modal".to_string(),
            format!("--filename={}/", start.trim_end_matches('/')),
        ];
        if let Some(wid) = active_x11_window_id() {
            cmd.push(format!("--attach={}", wid));
        }
        if let Some(out) = run_dialog(&cmd, title) {
            return Some(out);
        }
        return None;
    }
    if let Some(kdialog) = which_in_path("kdialog") {
        let cmd = vec![
            kdialog.to_string_lossy().to_string(),
            "--getexistingdirectory".to_string(),
            start.clone(),
            "--title".to_string(),
            title.to_string(),
        ];
        if let Some(out) = run_dialog(&cmd, title) {
            return Some(out);
        }
    }
    None
}

fn run_dialog(cmd: &[String], title: &str) -> Option<String> {
    let mut proc = Command::new(&cmd[0]).args(&cmd[1..]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let pid = proc.id() as i64;
    let title_owned = title.to_string();
    std::thread::spawn(move || raise_window_by_pid_or_title(Some(pid), &title_owned, 2.0));
    let out = proc.wait_with_output().ok()?;
    if out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

pub const DEFAULT_OWNER: &str = "vishvAsa";

pub fn resolve_local_git_repo(local_org_dir: Option<&str>, owner: &str, repo: &str) -> Option<PathBuf> {
    let org_dir = local_org_dir?;
    let root = resolve_path(&expand_user(org_dir));
    if !root.is_dir() {
        return None;
    }
    let root_name = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if !owner.eq_ignore_ascii_case(&root_name) && !owner.eq_ignore_ascii_case(DEFAULT_OWNER) {
        return None;
    }
    let cleaned = repo.trim();
    if cleaned.is_empty() || cleaned.contains('/') || cleaned.contains('\\') || cleaned == "." || cleaned == ".." {
        return None;
    }
    let repo_root = resolve_path(&root.join(cleaned));
    if !repo_root.starts_with(&root) || !repo_root.is_dir() {
        return None;
    }
    if !repo_root.join(".git").exists() {
        return None;
    }
    Some(repo_root)
}

pub fn pull_local_git_repo(local_org_dir: Option<&str>, owner: &str, repo: &str, timeout_seconds: f64) -> Option<Value> {
    let repo_root = resolve_local_git_repo(local_org_dir, owner, repo)?;
    let mut cmd = Command::new("git");
    cmd.args(["-C", &repo_root.to_string_lossy(), "pull", "--ff-only"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match run_command_timeout(&mut cmd, Duration::from_secs_f64(timeout_seconds)) {
        Ok((code, text)) => {
            let ok = code == 0;
            Some(json!({"repo_root": repo_root.to_string_lossy(), "ok": ok, "output": text}))
        }
        Err(e) => Some(json!({"repo_root": repo_root.to_string_lossy(), "ok": false, "output": e})),
    }
}

fn run_command_timeout(cmd: &mut Command, timeout: Duration) -> Result<(i32, String), String> {
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    return Err("timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.code().unwrap_or(-1), text.trim().to_string()))
}

pub fn schedule_local_git_pull(local_org_dir: Option<&str>, owner: &str, repo: &str, delay_seconds: f64) -> bool {
    let Some(_) = resolve_local_git_repo(local_org_dir, owner, repo) else {
        return false;
    };
    let org = local_org_dir.unwrap_or("").to_string();
    let owner_s = owner.to_string();
    let repo_s = repo.to_string();
    std::thread::spawn(move || {
        if delay_seconds > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(delay_seconds));
        }
        pull_local_git_repo(Some(&org), &owner_s, &repo_s, LOCAL_PULL_TIMEOUT_SECONDS);
    });
    true
}

pub fn focus_app_window(title_substring: &str) -> bool {
    if title_substring.is_empty() || std::env::var_os("DISPLAY").is_none() {
        return false;
    }
    let Some(wmctrl) = which_in_path("wmctrl") else { return false };
    let Ok(out) = Command::new(&wmctrl).args(["-lx"]).output() else { return false };
    let needle = title_substring.to_lowercase();
    let excluded = ["google-chrome.google-chrome", "chromium.chromium"];
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let parts: Vec<&str> = line.splitn(5, |c: char| c.is_whitespace()).filter(|s| !s.is_empty()).collect();
        if parts.len() < 5 {
            continue;
        }
        let (wid, _desk, wm_class, _host, win_title) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
        if excluded.contains(&wm_class.to_lowercase().as_str()) {
            continue;
        }
        if win_title.to_lowercase().contains(&needle) {
            let _ = Command::new(&wmctrl).args(["-i", "-a", wid]).stdout(Stdio::null()).stderr(Stdio::null()).status();
            return true;
        }
    }
    false
}

pub fn launch_browser(url: &str) {
    std::thread::sleep(Duration::from_millis(600));
    let chrome = which_in_path("google-chrome").or_else(|| which_in_path("chromium"));
    if let Some(chrome) = chrome {
        if std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some() {
            if spawn_detached_ok(Command::new(chrome).arg(format!("--app={}", url))) {
                return;
            }
        }
    }
    let _ = launch_browser_url(url);
}

fn spawn_detached_ok(cmd: &mut Command) -> bool {
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).stdin(Stdio::null()).spawn().is_ok()
}

pub fn focus_or_launch_browser(url: &str, title_substring: &str) {
    if !title_substring.is_empty() && focus_app_window(title_substring) {
        return;
    }
    launch_browser(url);
}

fn is_python_exe_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    for prefix in ["python", "pypy"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.is_empty() {
                return true;
            }
            // rest must match (\d+(\.\d+)*)?
            let mut ok = true;
            let mut seen_digit = false;
            for part in rest.split('.') {
                if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
                    ok = false;
                    break;
                }
                seen_digit = true;
            }
            if ok && seen_digit {
                return true;
            }
        }
    }
    false
}

pub fn is_matching_server_cmdline(argv: &[String], entry_names: &[&str], module_names: &[&str], script_suffixes: &[&str]) -> bool {
    let args: Vec<&str> = argv.iter().map(|s| s.as_str()).filter(|s| !s.is_empty()).collect();
    if args.is_empty() {
        return false;
    }
    for tok in &args[1..] {
        if *tok == "-h" || *tok == "--help" || *tok == "--export-static" || tok.starts_with("--export-static=") {
            return false;
        }
    }
    let exe_name = Path::new(args[0]).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if is_python_exe_name(&exe_name) {
        let mut i = 1usize;
        while i < args.len() {
            let tok = args[i];
            if tok == "-m" {
                return i + 1 < args.len() && module_names.contains(&args[i + 1]);
            }
            if let Some(rest) = tok.strip_prefix("-m") {
                if !rest.is_empty() {
                    return module_names.contains(&rest);
                }
            }
            if tok == "-c" || (tok.starts_with("-c") && tok.len() > 2) {
                return false;
            }
            if matches!(tok, "-W" | "-X" | "--check-hash-based-pycs") {
                i += 2;
                continue;
            }
            if tok.starts_with('-') {
                i += 1;
                continue;
            }
            let script_norm = tok.replace('\\', "/");
            let script_base = Path::new(tok).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            return entry_names.contains(&script_base.as_str())
                || script_suffixes.iter().any(|suf| script_norm == *suf || script_norm.ends_with(&format!("/{}", suf)));
        }
        return false;
    }
    entry_names.contains(&exe_name.as_str())
}

pub fn ancestor_pids() -> HashSet<i64> {
    let mut seen: HashSet<i64> = HashSet::new();
    let mut cur = std::process::id() as i64;
    seen.insert(cur);
    let proc_root = Path::new("/proc");
    if !proc_root.is_dir() {
        return seen;
    }
    while cur > 1 {
        let stat_txt = match std::fs::read_to_string(proc_root.join(cur.to_string()).join("stat")) {
            Ok(t) => t,
            Err(_) => break,
        };
        let Some(rparen) = stat_txt.rfind(')') else { break };
        let rest: Vec<&str> = stat_txt[rparen + 2..].split_whitespace().collect();
        let ppid: i64 = rest.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        if ppid <= 1 || seen.contains(&ppid) {
            break;
        }
        seen.insert(ppid);
        cur = ppid;
    }
    seen
}

pub fn iter_process_cmdlines() -> Vec<(i64, Vec<String>)> {
    let proc_root = Path::new("/proc");
    let mut entries = Vec::new();
    if proc_root.is_dir() {
        let uid = unsafe { libc::getuid() };
        if let Ok(rd) = std::fs::read_dir(proc_root) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let Ok(pid) = name.parse::<i64>() else { continue };
                let meta = match entry.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                use std::os::unix::fs::MetadataExt;
                if meta.uid() != uid {
                    continue;
                }
                let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else { continue };
                if raw.is_empty() {
                    continue;
                }
                let argv: Vec<String> = raw.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).to_string()).collect();
                if !argv.is_empty() {
                    entries.push((pid, argv));
                }
            }
        }
        return entries;
    }
    entries
}

fn is_pid_running(pid: i64) -> bool {
    let stat_path = Path::new("/proc").join(pid.to_string()).join("stat");
    if stat_path.parent().is_some() {
        if let Ok(txt) = std::fs::read_to_string(&stat_path) {
            if let Some(rparen) = txt.rfind(')') {
                let state = txt[rparen + 2..].trim_start();
                if state.starts_with('Z') {
                    return false;
                }
                return true;
            }
        } else {
            return false;
        }
    }
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

pub fn kill_other_server_instances(
    entry_names: &[&str],
    module_names: &[&str],
    script_suffixes: &[&str],
    label: &str,
) -> Vec<i64> {
    let excluded = ancestor_pids();
    let targets: Vec<i64> = iter_process_cmdlines()
        .into_iter()
        .filter(|(pid, argv)| {
            !excluded.contains(pid) && is_matching_server_cmdline(argv, entry_names, module_names, script_suffixes)
        })
        .map(|(pid, _)| pid)
        .collect();
    if targets.is_empty() {
        return Vec::new();
    }
    let mut signaled: Vec<i64> = Vec::new();
    for pid in &targets {
        if unsafe { libc::kill(*pid as libc::pid_t, libc::SIGTERM) } == 0 {
            signaled.push(*pid);
        }
    }
    if signaled.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + Duration::from_millis(2500);
    let mut alive = signaled.clone();
    while !alive.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        alive.retain(|pid| is_pid_running(*pid));
    }
    if !alive.is_empty() {
        for pid in &alive {
            unsafe {
                libc::kill(*pid as libc::pid_t, libc::SIGKILL);
            }
        }
        let kill_deadline = Instant::now() + Duration::from_millis(500);
        while !alive.is_empty() && Instant::now() < kill_deadline {
            std::thread::sleep(Duration::from_millis(50));
            alive.retain(|pid| is_pid_running(*pid));
        }
    }
    let mut killed = signaled.clone();
    killed.sort_unstable();
    killed.dedup();
    if !killed.is_empty() && !label.is_empty() {
        println!(
            "Stopped {} previous {} server(s): {}",
            killed.len(),
            label,
            killed.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ")
        );
    }
    killed
}

pub fn server_registry_path(app_name: &str) -> PathBuf {
    let base = std::env::var("DIFF_SAN_SERVER_REGISTRY_DIR").unwrap_or_default();
    let root = if !base.trim().is_empty() {
        expand_user(base.trim())
    } else {
        home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".cache/diff_san/servers")
    };
    root.join(format!("{}.json", app_name))
}

pub fn unregister_running_server(app_name: &str, pid: i64) {
    let path = server_registry_path(app_name);
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(data) = serde_json::from_str::<Value>(&raw) {
            if data.get("pid").and_then(|v| v.as_i64()).unwrap_or(-1) == pid {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

pub fn register_running_server(app_name: &str, pid: i64, port: u16, url: &str) -> std::io::Result<PathBuf> {
    let path = server_registry_path(app_name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = json!({"app": app_name, "pid": pid, "port": port, "url": url}).to_string();
    let tmp_path = path.with_extension(format!("json.tmp{}", pid));
    {
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(payload.as_bytes())?;
    }
    std::fs::rename(&tmp_path, &path)?;
    Ok(path)
}

async fn fetch_json_url(url: &str, timeout_secs: f64) -> Option<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(timeout_secs))
        .build()
        .ok()?;
    let resp = client.get(url).header("Accept", "application/json").send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let parsed: Value = resp.json().await.ok()?;
    if parsed.is_object() {
        Some(parsed)
    } else {
        None
    }
}

pub async fn post_json(url: &str, payload: &Value) -> Result<Value, String> {
    post_json_with_timeout(url, payload, 5.0).await
}

pub async fn post_json_with_timeout(url: &str, payload: &Value, timeout_secs: f64) -> Result<Value, String> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs_f64(timeout_secs)).build().map_err(|e| e.to_string())?;
    let resp = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .json(payload)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// Locate the enclosing Git repository root for `path` (works even if the leaf
/// does not exist), mirroring `local_diff_san.core.find_git_root`.
pub fn find_git_root_str(path: &str) -> Option<String> {
    let mut cur = resolve_path(&expand_user(path));
    while !cur.is_dir() {
        let parent = cur.parent()?;
        if parent == cur {
            return None;
        }
        cur = parent.to_path_buf();
    }
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&cur)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let root_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if root_str.is_empty() {
        None
    } else {
        Some(resolve_path(Path::new(&root_str)).to_string_lossy().to_string())
    }
}

/// Parse `git status --porcelain -z` into (rel -> xy, rel -> orig_rel).
pub fn parse_git_status_z(raw: &[u8]) -> (std::collections::HashMap<String, String>, std::collections::HashMap<String, String>) {
    let mut rel_status = std::collections::HashMap::new();
    let mut rename_sources = std::collections::HashMap::new();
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

/// Return ({abs_path: xy}, staged_rel_paths, rename_sources) for `repo_root`.
pub fn get_git_status_map_shared(repo_root: &str) -> Result<(std::collections::HashMap<String, String>, Vec<String>, std::collections::HashMap<String, String>), String> {
    let root = resolve_path(&expand_user(repo_root));
    let run = |args: &[&str]| -> Option<(i32, Vec<u8>, Vec<u8>)> {
        let out = Command::new("git")
            .args(["-c", "core.quotePath=false", "-C", &root.to_string_lossy()])
            .args(args)
            .output()
            .ok()?;
        Some((out.status.code().unwrap_or(-1), out.stdout, out.stderr))
    };
    let (code, stdout, stderr) = run(&["status", "--porcelain=v1", "-z", "-uall"]).unwrap_or((-1, Vec::new(), Vec::new()));
    if code != 0 {
        let src = if !stderr.is_empty() { &stderr } else { &stdout };
        let msg = String::from_utf8_lossy(src).trim().to_string();
        return Err(if msg.is_empty() {
            format!("git status failed in {}", root.display())
        } else {
            msg
        });
    }
    let (rel_status, rename_sources) = parse_git_status_z(&stdout);
    let abs_status: std::collections::HashMap<String, String> = rel_status
        .iter()
        .map(|(rel_p, xy)| (lexical_normalize_pub(&root.join(rel_p)).to_string_lossy().to_string(), xy.clone()))
        .collect();
    let mut staged: Vec<String> = Vec::new();
    if let Some((c, out, _)) = run(&["diff", "--cached", "--name-only", "-z"]) {
        if c == 0 {
            staged = out
                .split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).to_string())
                .collect();
        }
    }
    Ok((abs_status, staged, rename_sources))
}

fn lexical_normalize_pub(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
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

pub async fn probe_running_server(app_name: &str, default_port: u16, meta_path: &str) -> Option<(String, Value)> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(raw) = std::fs::read_to_string(server_registry_path(app_name)) {
        if let Ok(data) = serde_json::from_str::<Value>(&raw) {
            if let Some(u) = data.get("url").and_then(|v| v.as_str()) {
                if !u.trim().is_empty() {
                    candidates.push(u.to_string());
                }
            }
        }
    }
    let default_url = format!("http://127.0.0.1:{}/", default_port);
    if !candidates.iter().any(|c| c.trim_end_matches('/') == default_url.trim_end_matches('/')) {
        candidates.push(default_url);
    }
    let norm_path = format!("/{}", meta_path.trim_start_matches('/'));
    for base in candidates {
        let clean_base = format!("{}/", base.trim_end_matches('/'));
        let meta_url = format!("{}{}", clean_base.trim_end_matches('/'), norm_path);
        if let Some(meta) = fetch_json_url(&meta_url, 0.8).await {
            if meta.get("app").and_then(|v| v.as_str()) == Some(app_name) {
                return Some((clean_base, meta));
            }
        }
    }
    None
}

struct SseGuard {
    on_disconnect: Arc<dyn Fn() + Send + Sync>,
}

impl Drop for SseGuard {
    fn drop(&mut self) {
        (self.on_disconnect)();
    }
}

/// Stream SSE events whenever `get_version()` advances (mirrors
/// `iter_version_sse_events`: initial version sent immediately on connect).
pub fn version_sse_stream<F>(
    get_version: F,
    shutdown: Arc<AtomicBool>,
    on_connect: Arc<dyn Fn() + Send + Sync>,
    on_disconnect: Arc<dyn Fn() + Send + Sync>,
    event_field: &'static str,
) -> Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>>
where
    F: Fn() -> u64 + Send + Sync + 'static,
{
    on_connect();
    struct State<F> {
        last: Option<u64>,
        get_version: F,
        shutdown: Arc<AtomicBool>,
        guard: SseGuard,
    }
    let stream = stream::unfold(
        State { last: None, get_version, shutdown, guard: SseGuard { on_disconnect } },
        move |mut st: State<F>| async move {
            loop {
                if st.shutdown.load(Ordering::SeqCst) {
                    return None;
                }
                let cur = (st.get_version)();
                if st.last.is_none() || st.last.unwrap() != cur {
                    st.last = Some(cur);
                    let ev = Event::default().data(json!({ event_field: cur }).to_string());
                    return Some((Ok(ev), st));
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        },
    );
    Sse::new(stream).keep_alive(KeepAlive::default())
}
