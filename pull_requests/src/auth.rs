//! GitHub owner normalization and API token resolution helpers.
//! Rust port of `pull_requests_san/auth.py`.

use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_OWNER: &str = "vishvAsa";
pub const CREDS_DEFAULT_TOKENS_PATH: &str = "/home/vvasuki/gitland/vvasuki-git/sysconf/kunchikA/tokens.toml";

pub fn normalize_owner(owner: &str) -> String {
    let raw = owner.trim();
    if raw.is_empty() {
        return DEFAULT_OWNER.to_string();
    }
    let lower = raw.to_lowercase();
    for prefix in ["https://github.com/", "http://github.com/", "https://www.github.com/", "http://www.github.com/"] {
        if lower.starts_with(prefix) {
            let rest = &raw[prefix.len()..];
            let end = rest.find(|c| c == '/' || c == '?' || c == '#').unwrap_or(rest.len());
            return rest[..end].trim().to_string();
        }
    }
    raw.trim_matches('/').split('/').next().unwrap_or(raw).trim().to_string()
}

fn read_gh_hosts_token(hosts_path: Option<&Path>) -> Option<String> {
    let path = match hosts_path {
        Some(p) => p.to_path_buf(),
        None => {
            let home = std::env::var_os("HOME")?;
            PathBuf::from(home).join(".config/gh/hosts.yml")
        }
    };
    if !path.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let mut in_github = false;
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if !line.starts_with(' ') {
            in_github = line.trim().starts_with("github.com:");
            continue;
        }
        if in_github {
            if let Some(rest) = line.trim_start().strip_prefix("oauth_token:") {
                let val = rest.trim().trim_matches(|c| c == '\'' || c == '"').trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn toml_github_token(toml_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(toml_path).ok()?;
    let data: toml::Value = text.parse().ok()?;
    let gh = data.get("github")?.as_table()?;
    for key in ["general_kv", "checkin"] {
        let val = gh.get(key)?;
        let s = match val {
            toml::Value::String(s) => Some(s.clone()),
            toml::Value::Table(t) => t
                .get("key")
                .or_else(|| t.get("token"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            _ => None,
        };
        if let Some(s) = s {
            if !s.trim().is_empty() {
                return Some(s.trim().to_string());
            }
        }
    }
    None
}

pub fn resolve_github_token(token: Option<&str>, cred_path: Option<&Path>, allow_gh_cli: bool) -> Option<String> {
    if let Some(tok) = token {
        let t = tok.trim();
        return if t.is_empty() { None } else { Some(t.to_string()) };
    }
    for env_name in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(val) = std::env::var(env_name) {
            if !val.trim().is_empty() {
                return Some(val.trim().to_string());
            }
        }
    }
    if let Some(tok) = read_gh_hosts_token(None) {
        return Some(tok);
    }
    if allow_gh_cli {
        if let Some(gh) = crate::transport::which_in_path("gh") {
            if let Ok(out) = Command::new(gh).args(["auth", "token"]).stderr(std::process::Stdio::null()).output() {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
        }
    }
    // curation_utils.creds default path (hardcoded upstream), then the
    // ~/.config/curation_utils/tokens.toml fallback — both via the same
    // [github] table reader, mirroring the Python resolution order.
    let creds_path = cred_path.map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from(CREDS_DEFAULT_TOKENS_PATH));
    if creds_path.is_file() {
        if let Some(tok) = toml_github_token(&creds_path) {
            return Some(tok);
        }
    }
    let fallback = cred_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".config/curation_utils/tokens.toml"))
                .unwrap_or_else(|| PathBuf::from("~/.config/curation_utils/tokens.toml"))
        });
    if fallback.is_file() {
        if let Some(tok) = toml_github_token(&fallback) {
            return Some(tok);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_owner_cases() {
        assert_eq!(normalize_owner(""), "vishvAsa");
        assert_eq!(normalize_owner("https://github.com/vishvAsa/"), "vishvAsa");
        assert_eq!(normalize_owner("https://github.com/vishvAsa/rAmAnujIyam"), "vishvAsa");
        assert_eq!(normalize_owner("sanskrit-coders"), "sanskrit-coders");
        assert_eq!(normalize_owner("/vishvAsa/"), "vishvAsa");
    }

    #[test]
    fn token_explicit_and_empty() {
        assert_eq!(resolve_github_token(Some("tok_explicit"), None, false).as_deref(), Some("tok_explicit"));
        assert_eq!(resolve_github_token(Some(""), None, false), None);
        assert_eq!(resolve_github_token(Some("  "), None, false), None);
    }

    #[test]
    fn tokens_toml_fallback_reads_github_table() {
        let dir = std::env::temp_dir().join(format!("prsan_auth_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tokens.toml");
        std::fs::write(&path, "[github]\ngeneral_kv = \"tok_toml\"\n").unwrap();
        assert_eq!(toml_github_token(&path).as_deref(), Some("tok_toml"));
        std::fs::write(&path, "[github.general_kv]\nkey = \"tok_key\"\n").unwrap();
        assert_eq!(toml_github_token(&path).as_deref(), Some("tok_key"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
