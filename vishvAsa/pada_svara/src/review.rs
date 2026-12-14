//! Backend scanner, alignment, feedback-comment insertion, and scoped git commit helpers
//! for reviewing Vedic accent suggestions. Rust port of `pada_svara/review.py`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};

use diff_san_shared::helpers;
use doc_curation::sanskrit::accent::{provenance, reconciler};
use md_curation::content_processor::details::common as details_common;
use md_curation::content_processor::include::{seeker, transformer};
use md_curation::content_processor::section_helper;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use vidyut_lipi::{transliterate, Mapping, Scheme};

pub const DEFAULT_HUGO_BASE_DIR: &str = "/home/vvasuki/gitland/vishvAsa";
pub const DEFAULT_VIDYUT_KOSHA_DIR: &str =
    "/home/vvasuki/gitland/ambuda-org/vidyut/vidyut-data/data/build/vidyut-latest/kosha";

#[derive(Debug, Clone)]
pub enum ReviewError {
    NotFound(String),
    Invalid(String),
    Runtime(String),
}

impl std::fmt::Display for ReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewError::NotFound(m) | ReviewError::Invalid(m) | ReviewError::Runtime(m) => {
                write!(f, "{}", m)
            }
        }
    }
}
impl std::error::Error for ReviewError {}
pub type ReviewResult<T> = Result<T, ReviewError>;

pub fn default_review_cache_dir() -> String {
    helpers::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache/doc_curation/accent_review")
        .to_string_lossy()
        .to_string()
}

pub fn lexical_norm(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut parts: Vec<Component<'_>> = Vec::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(last) = parts.last() {
                    if matches!(last, Component::Normal(_)) {
                        parts.pop();
                    } else if !matches!(last, Component::RootDir) {
                        parts.push(c);
                    }
                } else {
                    parts.push(c);
                }
            }
            _ => parts.push(c),
        }
    }
    let mut out = PathBuf::new();
    for c in parts {
        out.push(c.as_os_str());
    }
    out
}

pub fn norm_str(p: &str) -> String {
    lexical_norm(Path::new(p)).to_string_lossy().to_string()
}

fn relpath(target: &Path, base: &Path) -> String {
    let t = lexical_norm(target);
    let b = lexical_norm(base);
    let tc: Vec<_> = t.components().collect();
    let bc: Vec<_> = b.components().collect();
    let mut common = 0usize;
    while common < tc.len() && common < bc.len() && tc[common] == bc[common] {
        common += 1;
    }
    if common == 0 {
        return t.to_string_lossy().to_string();
    }
    let mut out = PathBuf::new();
    for _ in common..bc.len() {
        out.push("..");
    }
    for comp in &tc[common..] {
        out.push(comp.as_os_str());
    }
    let s = out.to_string_lossy().to_string();
    if s.is_empty() {
        ".".to_string()
    } else {
        s
    }
}

pub fn sha1_16(s: &str) -> String {
    let mut h = Sha1::new();
    h.update(s.as_bytes());
    let d = h.finalize();
    let hex: String = d.iter().map(|b| format!("{:02x}", b)).collect();
    hex.chars().take(16).collect()
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or_else(|| s.len())
}

fn slice_char_range(s: &str, start_c: usize, end_c: usize) -> &str {
    let sb = char_to_byte(s, start_c);
    let eb = char_to_byte(s, end_c);
    if sb <= eb && eb <= s.len() {
        &s[sb..eb]
    } else {
        ""
    }
}

fn byte_to_utf16_offset(s: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(s.len());
    // Ensure UTF-8 boundary
    let mut b = clamped;
    while b > 0 && !s.is_char_boundary(b) {
        b -= 1;
    }
    s[..b].encode_utf16().count()
}

fn utf16_to_byte_offset(s: &str, u16_idx: usize) -> Option<usize> {
    if u16_idx == 0 {
        return Some(0);
    }
    let mut acc = 0usize;
    for (b, ch) in s.char_indices() {
        if acc == u16_idx {
            return Some(b);
        }
        acc += ch.len_utf16();
        if acc == u16_idx {
            return Some(b + ch.len_utf8());
        }
        if acc > u16_idx {
            return None;
        }
    }
    if acc == u16_idx {
        Some(s.len())
    } else {
        None
    }
}

// ---------- Regexes ----------

fn dev_sug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\[\[([^|\]]*[\u{0900}-\u{097f}\u{1cd0}-\u{1cff}][^|\]]*)\|([^\]]+)\]\]")
            .unwrap()
    })
}

fn frontmatter_toml_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\A(\+\+\+.*?\n\+\+\+[ \t]*\n?)").unwrap())
}

fn frontmatter_yaml_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\A(---.*?\n---[ \t]*\n?)").unwrap())
}

fn inline_feedback_at_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\+\+\+([^\n+]*?!![^\n+]*?)\+\+\+").unwrap())
}

fn inline_feedback_strip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s*\+\+\+[^\n+]*?!![^\n+]*?\+\+\+").unwrap())
}

fn accent_strip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\u{0951}-\u{0954}\u{1cd0}-\u{1cff}\u{0300}-\u{036f}]").unwrap())
}

fn dev_char_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\u{0900}-\u{097f}]").unwrap())
}

fn rv_inherited_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Non-differing pada-s.*?\bRV[- ](\d+)\.(\d+)\.(\d+)\b").unwrap())
}

fn pp_arrow_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^-\s+(.*?)\s+→\s+\*\*(.*?)\*\*\s+\((.*)\)$").unwrap())
}

fn pp_plain_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^-\s+([^\s(]+)\s+\((.*)\)$").unwrap())
}

fn semi_anusvara_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"([वयलर])्ँ").unwrap())
}

fn bare_deva_fast_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\u{0905}-\u{0939}\u{093d}-\u{094d}\u{0958}-\u{0963}]").unwrap())
}

fn skel_strip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\s\-ऽःंँ\u{0951}-\u{0954}\u{1cd0}-\u{1cff}]").unwrap())
}

fn skel_yan_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"([क-ह])[यव]").unwrap())
}

// ---------- Compound sandhi + GoldenDict / Vidyut lookup ----------

fn deva_to_slp1(s: &str) -> String {
    static MAP: OnceLock<Mapping> = OnceLock::new();
    let m = MAP.get_or_init(|| Mapping::new(Scheme::Devanagari, Scheme::Slp1));
    transliterate(s, m)
}

fn slp1_to_deva(s: &str) -> String {
    static MAP: OnceLock<Mapping> = OnceLock::new();
    let m = MAP.get_or_init(|| Mapping::new(Scheme::Slp1, Scheme::Devanagari));
    transliterate(s, m)
}

fn join_slp_pair(a: &str, b: &str) -> String {
    let strip_last_char = |s: &str| -> String {
        match s.char_indices().next_back() {
            Some((idx, _)) => s[..idx].to_string(),
            None => String::new(),
        }
    };
    let strip_first_char = |s: &str| -> String {
        match s.chars().next() {
            Some(c) => s[c.len_utf8()..].to_string(),
            None => String::new(),
        }
    };
    let last_ch = a.chars().next_back();
    let first_ch = b.chars().next();
    if matches!(last_ch, Some('a' | 'A')) {
        if let Some(fc) = first_ch {
            let prefix = strip_last_char(a);
            let rest = strip_first_char(b);
            match fc {
                'a' | 'A' => return format!("{}A{}", prefix, rest),
                'i' | 'I' => return format!("{}e{}", prefix, rest),
                'u' | 'U' => return format!("{}o{}", prefix, rest),
                'f' => return format!("{}ar{}", prefix, rest),
                'e' | 'E' => return format!("{}E{}", prefix, rest),
                'o' | 'O' => return format!("{}O{}", prefix, rest),
                _ => {}
            }
        }
    } else if matches!(last_ch, Some('i' | 'I')) {
        if let Some(fc) = first_ch {
            let prefix = strip_last_char(a);
            let rest = strip_first_char(b);
            if matches!(fc, 'i' | 'I') {
                return format!("{}I{}", prefix, rest);
            }
            if "aAuUfFeEoO".contains(fc) {
                return format!("{}y{}", prefix, b);
            }
            let _ = rest;
        }
    } else if matches!(last_ch, Some('u' | 'U')) {
        if let Some(fc) = first_ch {
            let prefix = strip_last_char(a);
            if matches!(fc, 'u' | 'U') {
                return format!("{}U{}", prefix, strip_first_char(b));
            }
            if "aAiIfFeEoO".contains(fc) {
                return format!("{}v{}", prefix, b);
            }
        }
    }
    let joined_d = slp1_to_deva(&format!("{}{}", a, b));
    deva_to_slp1(&joined_d)
}

pub fn join_hyphenated_deva(tok: &str) -> String {
    let clean = accent_strip_re().replace_all(tok, "");
    let clean = clean.replace('ऽ', "");
    let clean = clean.trim();
    let clean = clean.replace(['३', '3'], "");
    let parts: Vec<&str> = clean.split('-').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return String::new();
    }
    let norm_part = |p: &str| -> String {
        semi_anusvara_re()
            .replace_all(p, "${1}ं")
            .replace('\u{a8f3}', "ं")
            .replace('ँ', "ं")
    };
    if parts.len() == 1 {
        return norm_part(parts[0]);
    }
    let mut joined_slp = deva_to_slp1(&norm_part(parts[0]));
    let pairs = provenance::padapatha_internal_sandhi_pairs();
    for nxt in &parts[1..] {
        let nxt_clean = norm_part(nxt);
        let cur_deva = slp1_to_deva(&joined_slp);
        let merged_deva = format!("{}{}", cur_deva, nxt_clean);
        let mut replaced_cons = false;
        for (pat, rep) in pairs.iter() {
            let m2 = pat.replace(&merged_deva, rep.as_str()).to_string();
            if m2 != merged_deva {
                joined_slp = deva_to_slp1(&m2);
                replaced_cons = true;
                break;
            }
        }
        if !replaced_cons {
            let nxt_slp = deva_to_slp1(&nxt_clean);
            joined_slp = join_slp_pair(&joined_slp, &nxt_slp);
        }
    }
    slp1_to_deva(&joined_slp).replace('ँ', "ं")
}

fn extract_tokens_from_pp_line(pp_line: &str, fallback_tok: &str) -> Vec<String> {
    let mut s = pp_line.trim();
    if let Some(rest) = s.strip_prefix("- ") {
        s = rest.trim();
    }
    let head = s
        .split(" (")
        .next()
        .unwrap_or("")
        .split(" +++")
        .next()
        .unwrap_or("")
        .trim();
    let mut out: Vec<String> = Vec::new();
    let push_uniq = |out: &mut Vec<String>, tok: String| {
        if !tok.is_empty() && !out.contains(&tok) {
            out.push(tok);
        }
    };
    if let Some((left, right)) = head.split_once('→') {
        for part in [right, left] {
            let cleaned = part.replace('*', "");
            let tok = cleaned.split_whitespace().next().unwrap_or("").to_string();
            push_uniq(&mut out, tok);
        }
    } else if !head.is_empty() {
        let cleaned = head.replace('*', "");
        let tok = cleaned.split_whitespace().next().unwrap_or("").to_string();
        push_uniq(&mut out, tok);
    }
    if !fallback_tok.is_empty() {
        let fb = fallback_tok.trim();
        if fb.starts_with("[[") && fb.contains('|') && fb.ends_with("]]") {
            if let Some(bar) = fb.find('|') {
                push_uniq(&mut out, fb[bar + 1..fb.len() - 2].trim().to_string());
                push_uniq(&mut out, fb[2..bar].trim().to_string());
            }
        } else {
            push_uniq(&mut out, fb.replace('*', "").trim().to_string());
        }
    }
    out
}

struct VidyutWorker {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

fn vidyut_python_bin() -> Option<PathBuf> {
    if let Some(home) = helpers::home_dir() {
        let cand = home.join("gitland/python_venv/bin/python");
        if cand.is_file() {
            return Some(cand);
        }
    }
    helpers::which_in_path("python3").or_else(|| helpers::which_in_path("python"))
}

fn spawn_vidyut_worker() -> Option<VidyutWorker> {
    let dir = std::env::var("VIDYUT_KOSHA_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_VIDYUT_KOSHA_DIR.to_string());
    if !Path::new(&dir).is_dir() {
        return None;
    }
    let py = vidyut_python_bin()?;
    let script = r#"
import json, sys
from vidyut.kosha import Kosha, PadaEntry, PratipadikaEntry
k = Kosha(sys.argv[1])
def get_slp(w):
    res = list(k.get(w))
    if not res and w.endswith("H"):
        res = list(k.get(w[:-1] + "s")) or list(k.get(w[:-1] + "r"))
    if not res and w.endswith("M"):
        res = list(k.get(w[:-1] + "m"))
    if not res and w.endswith("d"):
        res = list(k.get(w[:-1] + "t"))
    if not res and w.endswith("q"):
        res = list(k.get(w[:-1] + "w"))
    return res
for line in sys.stdin:
    slp = line.rstrip("\r\n")
    if not slp:
        sys.stdout.write("{}\n")
        sys.stdout.flush()
        continue
    basics, dhatus, avyayas, krts = [], [], [], []
    for e in get_slp(slp):
        if isinstance(e, PadaEntry.Subanta):
            if getattr(e, "is_avyaya", False) and getattr(e, "lemma", None):
                if e.lemma not in avyayas:
                    avyayas.append(e.lemma)
            pe = e.pratipadika_entry
            if isinstance(pe, PratipadikaEntry.Basic):
                t = pe.pratipadika.text
                if t and t not in basics:
                    basics.append(t)
            elif isinstance(pe, PratipadikaEntry.Krdanta):
                rt = pe.dhatu_entry.clean_text
                if rt and rt not in dhatus:
                    dhatus.append(rt)
                kn = str(pe.krt)
                if kn in ("kta", "Satf~") and kn not in krts:
                    krts.append(kn)
        elif isinstance(e, PadaEntry.Tinanta):
            rt = e.dhatu_entry.clean_text
            if rt and rt not in dhatus:
                dhatus.append(rt)
    sys.stdout.write(json.dumps({"basics": basics, "dhatus": dhatus, "avyayas": avyayas, "krts": krts}) + "\n")
    sys.stdout.flush()
"#;
    let mut child = Command::new(py)
        .args(["-u", "-c", script, &dir])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdin = child.stdin.take()?;
    let stdout = BufReader::new(child.stdout.take()?);
    Some(VidyutWorker {
        _child: child,
        stdin,
        stdout,
    })
}

#[derive(Default, Deserialize)]
struct KoshaSlpResult {
    #[serde(default)]
    basics: Vec<String>,
    #[serde(default)]
    dhatus: Vec<String>,
    #[serde(default)]
    avyayas: Vec<String>,
    #[serde(default)]
    krts: Vec<String>,
}

fn kosha_lookup_slp(slp: &str) -> Option<KoshaSlpResult> {
    static WORKER: OnceLock<Mutex<Option<VidyutWorker>>> = OnceLock::new();
    static INIT_TRIED: OnceLock<bool> = OnceLock::new();
    let mtx = WORKER.get_or_init(|| Mutex::new(None));
    let mut guard = mtx.lock().ok()?;
    if guard.is_none() {
        if INIT_TRIED.get().is_some() {
            return None;
        }
        let _ = INIT_TRIED.set(true);
        *guard = spawn_vidyut_worker();
    }
    let w = guard.as_mut()?;
    if writeln!(w.stdin, "{}", slp).is_err() || w.stdin.flush().is_err() {
        *guard = None;
        return None;
    }
    let mut line = String::new();
    if w.stdout.read_line(&mut line).ok()? == 0 {
        *guard = None;
        return None;
    }
    serde_json::from_str::<KoshaSlpResult>(&line).ok()
}

fn common_char_prefix_len(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(ca, cb)| ca == cb).count()
}

pub fn resolve_goldendict_lookup(pp_line: &str, fallback_tok: &str) -> Value {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), Value>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (pp_line.to_string(), fallback_tok.to_string());
    if let Ok(g) = cache.lock() {
        if let Some(hit) = g.get(&key) {
            return hit.clone();
        }
    }
    let val = resolve_goldendict_lookup_uncached(pp_line, fallback_tok);
    if let Ok(mut g) = cache.lock() {
        if g.len() >= 8192 {
            g.clear();
        }
        g.insert(key, val.clone());
    }
    val
}

fn resolve_goldendict_lookup_uncached(pp_line: &str, fallback_tok: &str) -> Value {
    const SARVANAMA_PRIORITY: &[&str] = &[
        "अदस्",
        "इदम्",
        "तद्",
        "यद्",
        "किम्",
        "एतद्",
        "अस्मद्",
        "युष्मद्",
    ];
    let raw_tokens = extract_tokens_from_pp_line(pp_line, fallback_tok);
    if raw_tokens.is_empty() {
        return json!({"word": "", "pratipadika": "", "primary": "", "alternatives": []});
    }
    let joined_forms: Vec<String> = raw_tokens
        .iter()
        .map(|t| join_hyphenated_deva(t))
        .filter(|j| !j.is_empty())
        .collect();
    let surface_word = if let Some(first) = joined_forms.first() {
        first.clone()
    } else {
        accent_strip_re()
            .replace_all(&raw_tokens[0], "")
            .trim()
            .to_string()
    };
    if surface_word.is_empty() {
        return json!({"word": "", "pratipadika": "", "primary": "", "alternatives": []});
    }

    let mut basics: Vec<String> = Vec::new();
    let mut krts_derived: Vec<String> = Vec::new();
    let mut dhatus: Vec<String> = Vec::new();
    let mut avyayas: Vec<String> = Vec::new();

    for jf in &joined_forms {
        let slp = deva_to_slp1(jf);
        let Some(kres) = kosha_lookup_slp(&slp) else {
            break;
        };
        for av_slp in &kres.avyayas {
            let av = slp1_to_deva(av_slp);
            if !av.is_empty() && !avyayas.contains(&av) {
                avyayas.push(av);
            }
        }
        for b_slp in &kres.basics {
            let p_deva = slp1_to_deva(b_slp);
            if !p_deva.is_empty() && !basics.contains(&p_deva) {
                basics.push(p_deva);
            }
        }
        for rt_slp in &kres.dhatus {
            let rt_deva = slp1_to_deva(rt_slp);
            if !rt_deva.is_empty() && !dhatus.contains(&rt_deva) {
                dhatus.push(rt_deva);
            }
        }
        for kn in &kres.krts {
            if kn == "kta" {
                for suf in [
                    "तानाम्", "तात्", "तस्य", "ताय", "तेन", "तेषु", "तैः", "तः", "तम्", "ता", "ते",
                ] {
                    if jf.ends_with(suf) && jf.len() > suf.len() {
                        let st = format!("{}त", &jf[..jf.len() - suf.len()]);
                        if !krts_derived.contains(&st) {
                            krts_derived.push(st);
                        }
                        break;
                    }
                }
            } else if kn == "Satf~" {
                for suf in [
                    "द्भ्यः", "द्भिः", "न्तः", "न्तम्", "न्ति", "ताम्", "त्सु", "तः", "ते", "ता",
                    "तम्", "त्", "न्",
                ] {
                    if jf.ends_with(suf) && jf.chars().count() > suf.chars().count() + 1 {
                        let st = format!("{}त्", &jf[..jf.len() - suf.len()]);
                        if !krts_derived.contains(&st) {
                            krts_derived.push(st);
                        }
                        break;
                    }
                }
            }
        }
        if !basics.is_empty()
            || !krts_derived.is_empty()
            || !avyayas.is_empty()
            || !dhatus.is_empty()
        {
            break;
        }
    }

    let mut primary_prat = String::new();
    let surf_chars = surface_word.chars().count();
    if !basics.is_empty() {
        basics.sort_by_key(|b| {
            let prio = if SARVANAMA_PRIORITY.contains(&b.as_str()) { 0 } else { 1 };
            let cp = -(common_char_prefix_len(b, &surface_word) as isize);
            let b_chars = b.chars().count() as isize;
            let len_key = if b_chars <= surf_chars as isize {
                -b_chars
            } else {
                b_chars
            };
            (prio, cp, len_key)
        });
        primary_prat = basics[0].clone();
    } else if !krts_derived.is_empty() {
        primary_prat = krts_derived[0].clone();
    } else if !avyayas.is_empty() {
        primary_prat = avyayas[0].clone();
    }

    let primary = if primary_prat.is_empty() {
        surface_word.clone()
    } else {
        primary_prat.clone()
    };
    let mut alternatives: Vec<String> = Vec::new();
    for cand in std::iter::once(&surface_word)
        .chain(basics.iter())
        .chain(krts_derived.iter())
        .chain(dhatus.iter())
    {
        if !cand.is_empty() && cand != &primary && !alternatives.contains(cand) {
            alternatives.push(cand.clone());
            if alternatives.len() >= 3 {
                break;
            }
        }
    }

    json!({
        "word": surface_word,
        "pratipadika": primary_prat,
        "primary": primary,
        "alternatives": alternatives,
    })
}

// ---------- Path & Git helpers ----------

pub fn infer_hugo_base_dir(path: &str) -> String {
    let abs_p = lexical_norm(Path::new(path));
    let cur = if abs_p.is_dir() {
        abs_p.clone()
    } else {
        abs_p.parent().map(|p| p.to_path_buf()).unwrap_or(abs_p)
    };
    for parent in cur.ancestors() {
        if let Some(name) = parent.file_name().and_then(|s| s.to_str()) {
            if name == "content" || name == "static" {
                if let Some(gp) = parent.parent().and_then(|p| p.parent()) {
                    return gp.to_string_lossy().to_string();
                }
            }
        }
    }
    if Path::new(DEFAULT_HUGO_BASE_DIR).is_dir() {
        DEFAULT_HUGO_BASE_DIR.to_string()
    } else {
        cur.parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| cur.to_string_lossy().to_string())
    }
}

pub fn vishvasa_rel_path(file_path: Option<&str>, hugo_base_dir: Option<&str>) -> String {
    let Some(fp) = file_path.filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let abs_f = lexical_norm(Path::new(fp));
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(hb) = hugo_base_dir {
        candidates.push(lexical_norm(Path::new(hb)));
    }
    let inf = lexical_norm(Path::new(&infer_hugo_base_dir(&abs_f.to_string_lossy())));
    if !candidates.contains(&inf) {
        candidates.push(inf);
    }
    let def_v = PathBuf::from(DEFAULT_HUGO_BASE_DIR);
    if def_v.is_dir() && !candidates.contains(&def_v) {
        candidates.push(def_v);
    }
    for root in candidates {
        if abs_f.starts_with(&root) && abs_f != root {
            return relpath(&abs_f, &root);
        }
    }
    abs_f.to_string_lossy().to_string()
}

pub fn find_git_root(
    file_or_dir: &str,
    cache: Option<&mut HashMap<String, Option<String>>>,
) -> Option<String> {
    let abs_p = lexical_norm(Path::new(file_or_dir));
    let d = if abs_p.is_dir() {
        abs_p
    } else {
        abs_p.parent().map(|p| p.to_path_buf()).unwrap_or(abs_p)
    };
    let d_str = d.to_string_lossy().to_string();
    if let Some(c) = &cache {
        if let Some(hit) = c.get(&d_str) {
            return hit.clone();
        }
    }
    let res = if d.is_dir() {
        helpers::find_git_root_str(&d_str).map(|s| norm_str(&s))
    } else {
        None
    };
    if let Some(c) = cache {
        c.insert(d_str, res.clone());
    }
    res
}

pub fn get_git_status_map(repo_root: &str) -> (HashMap<String, String>, Vec<String>) {
    match helpers::get_git_status_map_shared(repo_root) {
        Ok((smap, staged, _)) => (smap, staged),
        Err(_) => (HashMap::new(), Vec::new()),
    }
}

// ---------- Feedback formatting & markdown helpers ----------

fn strip_outer_parens(text: &str) -> String {
    if !(text.starts_with('(') && text.ends_with(')')) {
        return text.to_string();
    }
    let mut depth = 0i32;
    let chars: Vec<char> = text.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth -= 1;
            if depth == 0 && idx + 1 < chars.len() {
                return text.to_string();
            }
        }
    }
    if depth == 0 && chars.len() >= 2 {
        chars[1..chars.len() - 1]
            .iter()
            .collect::<String>()
            .trim()
            .to_string()
    } else {
        text.to_string()
    }
}

pub fn format_feedback_comment(feedback_text: &str) -> String {
    let mut raw = feedback_text.trim().to_string();
    if raw.is_empty() {
        return String::new();
    }
    if raw.starts_with("+++") && raw.ends_with("+++") && raw.len() >= 6 {
        raw = raw[3..raw.len() - 3].trim().to_string();
    }
    raw = strip_outer_parens(&raw);
    let ws_re = Regex::new(r"\s+").unwrap();
    raw = ws_re.replace_all(&raw, " ").replace("+++", "...");
    if raw.is_empty() {
        return String::new();
    }
    if !raw.ends_with("!!") {
        raw.push_str("!!");
    }
    format!("+++({})+++", raw)
}

pub fn extract_feedback_inner(comment_tail: &str) -> String {
    if comment_tail.is_empty() {
        return String::new();
    }
    match inline_feedback_at_re().captures(comment_tail) {
        Some(c) => strip_outer_parens(c.get(1).unwrap().as_str().trim()),
        None => String::new(),
    }
}

fn strip_frontmatter(text: &str) -> (&str, &str) {
    if let Some(m) = frontmatter_toml_re()
        .find(text)
        .or_else(|| frontmatter_yaml_re().find(text))
    {
        (&text[..m.end()], &text[m.end()..])
    } else {
        ("", text)
    }
}

fn find_all_js_include_blocks(markdown_text: &str) -> Vec<seeker::JsIncludeBlock> {
    seeker::parse_js_includes(markdown_text, true, None, None, true, false)
        .unwrap_or_default()
        .into_iter()
        .filter(|b| !b.url.trim().is_empty())
        .collect()
}

fn is_accent_suggestion_pair(old_s: &str, new_s: &str) -> bool {
    let combined = format!("{}{}", old_s, new_s);
    if !reconciler::has_us_accents(&combined) {
        return false;
    }
    dev_char_re().is_match(&combined)
}

fn paired_static_sibling(fp: &str, from_layer: &str, to_layer: &str) -> Option<String> {
    let needle = format!("/{}/", from_layer);
    let idx = fp.rfind(&needle)?;
    let cand = format!("{}/{}/{}", &fp[..idx], to_layer, &fp[idx + needle.len()..]);
    if Path::new(&cand).is_file() {
        Some(cand)
    } else {
        None
    }
}

const CANONICAL_PARALLEL_RK_TREES: &[(&str, &str)] = &[
    (
        "/vedAH_Rk/static/shAkalam/saMhitA/vishvAsa-prastutiH/",
        "शाकलम् (ऋक्)",
    ),
    (
        "/vedAH/static/atharva/shaunakam/rUDha-saMhitA/vishvAsa-prastutiH/",
        "शौनकम् (अथर्व)",
    ),
    (
        "/vedAH_yajuH/static/vAjasaneyam/mAdhyandinam/saMhitA/Rk/vishvAsa-prastutiH/",
        "माध्यन्दिनम् (ऋक्)",
    ),
    (
        "/vedAH_yajuH/static/vAjasaneyam/kANvam/saMhitA/Rk/vishvAsa-prastutiH/",
        "काण्वम् (ऋक्)",
    ),
    (
        "/vedAH_yajuH/static/taittirIyam/sArasvata-vibhAgaH/saMhitA/Rk/vishvAsa-prastutiH/",
        "तैत्तिरीय-संहिता (ऋक्)",
    ),
    (
        "/vedAH_yajuH/static/taittirIyam/sArasvata-vibhAgaH/brAhmaNam/Rk/vishvAsa-prastutiH/",
        "तैत्तिरीय-ब्राह्मणम् (ऋक्)",
    ),
];

fn canonical_parallel_rk_label(vp_path: &str, hugo_base_dir: Option<&str>) -> String {
    let norm_p = format!(
        "/{}",
        norm_str(vp_path).replace('\\', "/").trim_start_matches('/')
    );
    let rel_p = match hugo_base_dir {
        Some(hb) => format!(
            "/{}",
            vishvasa_rel_path(Some(vp_path), Some(hb))
                .replace('\\', "/")
                .trim_start_matches('/')
        ),
        None => String::new(),
    };
    for &(prefix, label) in CANONICAL_PARALLEL_RK_TREES {
        if norm_p.contains(prefix) || (!rel_p.is_empty() && rel_p.starts_with(prefix)) {
            return label.to_string();
        }
    }
    String::new()
}

fn resolve_rv_ref_to_vp(pp_body: &str, hugo_base_dir: Option<&str>) -> Option<String> {
    let hb = hugo_base_dir?;
    if pp_body.is_empty() {
        return None;
    }
    let caps = rv_inherited_ref_re().captures(pp_body)?;
    let mandala: u32 = caps.get(1)?.as_str().parse().ok()?;
    let sukta: u32 = caps.get(2)?.as_str().parse().ok()?;
    let rk: u32 = caps.get(3)?.as_str().parse().ok()?;
    let pat = Path::new(hb)
        .join("vedAH_Rk")
        .join("static")
        .join("shAkalam")
        .join("saMhitA")
        .join("vishvAsa-prastutiH")
        .join(format!("{:02}", mandala))
        .join(format!("{:03}", sukta))
        .join(format!("{:02}_*.md", rk));
    let mut matches: Vec<String> = glob::glob(&pat.to_string_lossy())
        .ok()?
        .flatten()
        .filter(|p| p.is_file())
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    matches.sort();
    matches.into_iter().next()
}

fn resolve_canonical_parallel_rk(
    candidate_tk_files: &[String],
    vp_file: Option<&str>,
    pp_body: &str,
    hugo_base_dir: Option<&str>,
    static_vp_cache: &mut HashMap<String, (String, String)>,
) -> (Option<String>, String, String) {
    let norm_vp = vp_file.map(norm_str).unwrap_or_default();
    let mut ordered_tks: Vec<String> = candidate_tk_files
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| norm_str(p))
        .collect();
    ordered_tks.sort_by_key(|p| {
        if p.replace('\\', "/").contains("/shAkalam/saMhitA/") {
            0
        } else {
            1
        }
    });
    let mut vp_cands: Vec<String> = Vec::new();
    let mut seen_tk: HashSet<String> = HashSet::new();
    for tk_fp in ordered_tks {
        if !seen_tk.insert(tk_fp.clone()) {
            continue;
        }
        if let Some(sib_vp) = paired_static_sibling(&tk_fp, "sarvASh_TIkAH", "vishvAsa-prastutiH") {
            vp_cands.push(sib_vp);
        }
    }
    if let Some(rv_fb) = resolve_rv_ref_to_vp(pp_body, hugo_base_dir) {
        vp_cands.push(rv_fb);
    }
    for cand in vp_cands {
        let norm_c = norm_str(&cand);
        if !norm_vp.is_empty() && norm_c == norm_vp {
            continue;
        }
        let label = canonical_parallel_rk_label(&norm_c, hugo_base_dir);
        if label.is_empty() {
            continue;
        }
        let (p_sum, p_body) = if let Some(hit) = static_vp_cache.get(&norm_c) {
            hit.clone()
        } else {
            let v = extract_static_vp_body(&norm_c);
            static_vp_cache.insert(norm_c.clone(), v.clone());
            v
        };
        let p_clean = p_body.trim().to_string();
        if p_clean.is_empty()
            || p_sum.contains("यन्त्र-स्वरः")
            || !reconciler::has_us_accents(&p_clean)
        {
            continue;
        }
        return (Some(norm_c), label, p_clean);
    }
    (None, String::new(), String::new())
}

fn strip_js_include_spans(body: &str) -> String {
    if !body.to_lowercase().contains("js_include") {
        return body.to_string();
    }
    let stripped = transformer::strip_js_includes(body, None, None, false, true, false, false)
        .unwrap_or_else(|_| body.to_string());
    if stripped != body {
        stripped.trim_matches('\n').to_string()
    } else {
        body.to_string()
    }
}

fn iter_plain_leaf_details(text: &str, skip_js_includes: bool) -> Vec<details_common::DetailBlock> {
    details_common::parse_details(text, None, skip_js_includes, false, true, true)
        .unwrap_or_default()
        .into_iter()
        .filter(|b| !b.title.contains('<'))
        .collect()
}

fn extract_static_vp_body_text(txt: &str) -> (String, String) {
    let (_, body) = strip_frontmatter(txt);
    let stripped = body.trim();
    let stripped_chars = stripped.chars().count();
    let top_blocks =
        details_common::parse_details(stripped, None, false, false, false, true).unwrap_or_default();
    if top_blocks.len() == 1
        && top_blocks[0].start == 0
        && top_blocks[0].end == stripped_chars
        && !top_blocks[0].title.contains('<')
        && top_blocks[0].title.starts_with("विश्वास-प्रस्तुतिः")
    {
        return (
            top_blocks[0].title.clone(),
            strip_js_include_spans(top_blocks[0].body_raw.trim_matches('\n')),
        );
    }
    let leaves: Vec<_> = iter_plain_leaf_details(body, false)
        .into_iter()
        .filter(|b| b.title.starts_with("विश्वास-प्रस्तुतिः"))
        .collect();
    if leaves.len() == 1 {
        return (
            leaves[0].title.clone(),
            strip_js_include_spans(leaves[0].body_raw.trim_matches('\n')),
        );
    }
    (
        "विश्वास-प्रस्तुतिः".to_string(),
        strip_js_include_spans(stripped),
    )
}

fn extract_static_vp_body(fp: &str) -> (String, String) {
    let txt = fs::read_to_string(fp).unwrap_or_default();
    extract_static_vp_body_text(&txt)
}

fn extract_pp_blocks_from_file(fp: &str) -> (Vec<(String, String, usize)>, String) {
    let txt = fs::read_to_string(fp).unwrap_or_default();
    let mut pp_blocks = Vec::new();
    let mut mula_parts = Vec::new();
    let mut pp_idx = 0usize;
    for blk in iter_plain_leaf_details(&txt, true) {
        let hdr = blk.title;
        let body = blk.body_raw.trim_matches('\n').to_string();
        if hdr.starts_with("पद-पाठः (यान्त्रिकः") {
            pp_blocks.push((hdr, body, pp_idx));
            pp_idx += 1;
        } else if hdr.starts_with("मूलम्") {
            mula_parts.push(format!("[{}] {}", hdr, body.trim()));
        }
    }
    let preview = mula_parts.into_iter().take(3).collect::<Vec<_>>().join("\n");
    (pp_blocks, preview)
}

fn nearest_heading(text: &str, pos_char: usize) -> String {
    let prefix = slice_char_range(text, 0, pos_char);
    let hs = section_helper::find_headings(prefix, 1, 6, false, false, false, false, false)
        .unwrap_or_default();
    if let Some(last) = hs.last() {
        format!("{} {}", "#".repeat(last.level), last.title)
    } else {
        String::new()
    }
}

fn outer_heading_positions(txt: &str) -> Vec<usize> {
    section_helper::find_headings(txt, 1, 3, false, true, false, false, false)
        .unwrap_or_default()
        .into_iter()
        .map(|h| h.start)
        .collect()
}

// ---------- Data structures ----------

#[derive(Debug, Clone)]
struct ClusterSpec {
    section_heading: String,
    cluster_idx: usize,
    vp_summary: String,
    vp_raw_body: String,
    vp_file: Option<String>,
    pp_summary: String,
    pp_body: String,
    pp_file: Option<String>,
    pp_block_idx: usize,
    pp_sh_akha_label: Option<String>,
    mula_preview: String,
    host_files: Vec<String>,
    parallel_rk_file: Option<String>,
    parallel_rk_label: String,
    parallel_rk_text: String,
}

#[derive(Debug, Clone)]
pub struct ReviewItem {
    pub item_id: String,
    pub display_file: String,
    pub rel_path: String,
    pub section_heading: String,
    pub cluster_idx: usize,
    pub kind: String,
    pub vp_file: Option<String>,
    pub pp_file: Option<String>,
    pub pp_block_idx: usize,
    pub pp_item_idx: Option<usize>,
    pub pp_line_core: String,
    pub relevant_files: Vec<String>,
    pub host_files: Vec<String>,
    pub vp_summary: String,
    pub vp_raw_body: String,
    pub vp_sug_old: String,
    pub vp_sug_new: String,
    pub vp_sug_occ_idx: usize,
    pub vp_highlight_ranges: Vec<(usize, usize)>,
    pub pp_summary: String,
    pub pp_sh_akha_label: Option<String>,
    pub pp_lines: Vec<String>,
    pub pp_target_idx: Option<usize>,
    pub mula_preview: String,
    pub existing_feedback: String,
    pub feedback_target: String,
    pub parallel_rk_file: Option<String>,
    pub parallel_rk_label: String,
    pub parallel_rk_text: String,
}

impl ReviewItem {
    pub fn to_json(
        &self,
        n_context: usize,
        decision: &str,
        file_statuses: &HashMap<String, String>,
        hugo_base_dir: Option<&str>,
    ) -> Value {
        let lines = &self.pp_lines;
        let (ctx_before, target_line, ctx_after): (Vec<String>, String, Vec<String>) =
            if let Some(idx) = self.pp_target_idx {
                if !lines.is_empty() && idx < lines.len() {
                    let start = idx.saturating_sub(n_context);
                    let end = (idx + n_context + 1).min(lines.len());
                    (
                        lines[start..idx].to_vec(),
                        lines[idx].clone(),
                        lines[idx + 1..end].to_vec(),
                    )
                } else {
                    (
                        Vec::new(),
                        String::new(),
                        lines.iter().take(n_context).cloned().collect(),
                    )
                }
            } else {
                (
                    Vec::new(),
                    String::new(),
                    lines.iter().take(n_context).cloned().collect(),
                )
            };

        let mut rel_infos: Vec<Value> = Vec::new();
        for rf in &self.relevant_files {
            let xy = file_statuses.get(rf).map(|s| s.as_str()).unwrap_or("clean");
            let v_rel = vishvasa_rel_path(Some(rf), hugo_base_dir);
            let role = if self.vp_file.as_deref().map(norm_str).as_deref() == Some(norm_str(rf).as_str()) {
                "विश्वास-प्रस्तुतिः"
            } else if self.pp_file.as_deref().map(norm_str).as_deref() == Some(norm_str(rf).as_str()) {
                "सर्वाष् टीकाः / पद-पाठः"
            } else {
                "File"
            };
            rel_infos.push(json!({
                "path": rf,
                "short": v_rel,
                "vishvasa_rel": v_rel,
                "role": role,
                "git_status": xy,
            }));
        }

        let vp_rel = vishvasa_rel_path(self.vp_file.as_deref(), hugo_base_dir);
        let pp_rel = vishvasa_rel_path(self.pp_file.as_deref(), hugo_base_dir);
        let host_rel: Vec<String> = self
            .host_files
            .iter()
            .map(|hf| vishvasa_rel_path(Some(hf), hugo_base_dir))
            .collect();
        let display_rel = vishvasa_rel_path(Some(&self.display_file), hugo_base_dir);
        let rel_path_out = if !vp_rel.is_empty() {
            vp_rel.clone()
        } else if !display_rel.is_empty() {
            display_rel.clone()
        } else {
            self.rel_path.clone()
        };
        let par_rel = self
            .parallel_rk_file
            .as_deref()
            .map(|p| vishvasa_rel_path(Some(p), hugo_base_dir))
            .unwrap_or_default();
        let lookup_line = if !target_line.is_empty() {
            target_line.as_str()
        } else {
            self.pp_line_core.as_str()
        };
        let fallback_tok = if !self.vp_sug_new.is_empty() {
            self.vp_sug_new.as_str()
        } else {
            self.vp_sug_old.as_str()
        };

        json!({
            "item_id": self.item_id,
            "display_file": self.display_file,
            "display_rel": display_rel,
            "rel_path": rel_path_out,
            "section_heading": self.section_heading,
            "cluster_idx": self.cluster_idx,
            "kind": self.kind,
            "vp_file": self.vp_file,
            "vp_rel": vp_rel,
            "pp_file": self.pp_file,
            "pp_rel": pp_rel,
            "pp_block_idx": self.pp_block_idx,
            "pp_item_idx": self.pp_item_idx,
            "relevant_files": rel_infos,
            "host_files": self.host_files,
            "host_files_rel": host_rel,
            "vp_summary": self.vp_summary,
            "vp_raw_body": self.vp_raw_body,
            "vp_sug_old": self.vp_sug_old,
            "vp_sug_new": self.vp_sug_new,
            "vp_highlight_ranges": self.vp_highlight_ranges,
            "pp_summary": self.pp_summary,
            "pp_shAkha_label": self.pp_sh_akha_label,
            "pp_total_lines": lines.len(),
            "pp_target_idx": self.pp_target_idx,
            "pp_context_before": ctx_before,
            "pp_target_line": target_line,
            "pp_context_after": ctx_after,
            "pp_all_lines": lines,
            "mula_preview": self.mula_preview,
            "parallel_rk_file": self.parallel_rk_file,
            "parallel_rk_rel": par_rel,
            "parallel_rk_label": self.parallel_rk_label,
            "parallel_rk_text": self.parallel_rk_text,
            "existing_feedback": self.existing_feedback,
            "feedback_target": self.feedback_target,
            "decision": decision,
            "pp_goldendict": resolve_goldendict_lookup(lookup_line, fallback_tok),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReviewState {
    #[serde(default)]
    pub dir_path: String,
    #[serde(default)]
    pub decisions: HashMap<String, String>,
    #[serde(default)]
    pub file_overrides: HashMap<String, bool>,
}

#[derive(Debug, Clone)]
pub struct ScanData {
    pub dir_path: String,
    pub hugo_base_dir: String,
    pub items: Vec<ReviewItem>,
    pub file_statuses: HashMap<String, String>,
    pub repo_roots: Vec<String>,
    pub repo_staged: HashMap<String, Vec<String>>,
    pub git_cache: HashMap<String, Option<String>>,
    pub substituted_counts: HashMap<String, usize>,
}

// ---------- Padapāṭha alignment ----------

fn bullet_lines_only(pp_body: &str) -> Vec<String> {
    pp_body
        .lines()
        .filter(|ln| ln.starts_with("- "))
        .map(|s| s.to_string())
        .collect()
}

fn fast_parse_pp_bullets(pp_lines: &[String]) -> Vec<(String, String, bool)> {
    let mut out = Vec::with_capacity(pp_lines.len());
    for raw_ln in pp_lines {
        let (ln, _) = reconciler::split_padapatha_line_comment(raw_ln);
        if let Some(c) = pp_arrow_re().captures(&ln) {
            out.push((
                c.get(1).unwrap().as_str().trim().to_string(),
                c.get(2).unwrap().as_str().trim().to_string(),
                true,
            ));
        } else if let Some(c) = pp_plain_re().captures(&ln) {
            let p = c.get(1).unwrap().as_str().trim().to_string();
            out.push((p.clone(), p, false));
        } else {
            let p = ln
                .strip_prefix("- ")
                .unwrap_or(&ln)
                .split(" (")
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            out.push((p.clone(), p, false));
        }
    }
    out
}

fn bare_deva_fast(s: &str) -> String {
    bare_deva_fast_re().replace_all(s, "").to_string()
}

fn trim_end_chars<'a>(s: &'a str, chars: &[char]) -> &'a str {
    s.trim_end_matches(|c| chars.contains(&c))
}

fn deva_cons_skel(s: &str) -> String {
    let s_clean = skel_strip_re().replace_all(s, "");
    if s_clean.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    if let Some(first) = s_clean.chars().next() {
        if ('\u{0904}'..='\u{0914}').contains(&first) {
            out.push(if first == 'आ' { 'अ' } else { first });
        }
    }
    for ch in s_clean.chars() {
        if ('\u{0915}'..='\u{0939}').contains(&ch) || ('\u{0958}'..='\u{095f}').contains(&ch) {
            out.push(ch);
        }
    }
    out
}

pub fn fallback_match_pp_index(
    old_s: &str,
    _new_s: &str,
    pp_items: &[reconciler::PadapathaItem],
) -> Option<usize> {
    if pp_items.is_empty() {
        return None;
    }
    let strip_tail = &['ः', 'म', '्', 'न', 'त'];
    let old_b_raw = bare_deva_fast(old_s);
    let old_b = trim_end_chars(&old_b_raw, strip_tail);
    let old_sk = deva_cons_skel(old_s);
    let old_sk_yan = skel_yan_re().replace_all(&old_sk, "${1}").to_string();

    for want_vyat in [true, false] {
        for (idx, it) in pp_items.iter().enumerate() {
            if want_vyat && !it.vyat {
                continue;
            }
            let cb_raw = bare_deva_fast(&it.r#ref);
            let cb = trim_end_chars(&cb_raw, strip_tail);
            if !cb.is_empty()
                && !old_b.is_empty()
                && (cb == old_b
                    || (cb.chars().count() >= 2 && old_b.contains(cb))
                    || (old_b.chars().count() >= 2 && cb.contains(old_b)))
            {
                return Some(idx);
            }
        }
    }

    if old_sk.chars().count() >= 3 {
        for want_vyat in [true, false] {
            for (idx, it) in pp_items.iter().enumerate() {
                if want_vyat && !it.vyat {
                    continue;
                }
                let sk = deva_cons_skel(&it.ar);
                if !sk.is_empty()
                    && (sk == old_sk || (sk.chars().count() >= 3 && old_sk.contains(&sk)))
                {
                    return Some(idx);
                }
            }
        }
    }

    if old_sk.chars().count() >= 3 && pp_items.len() >= 2 {
        for j in 0..(pp_items.len() - 1) {
            let sk1 = deva_cons_skel(&pp_items[j].ar);
            let sk2 = deva_cons_skel(&pp_items[j + 1].ar);
            let sk2_join = if let Some(rest) = sk2.strip_prefix('अ').or_else(|| sk2.strip_prefix('आ'))
            {
                rest.to_string()
            } else {
                sk2.clone()
            };
            let p1 = format!("{}{}", sk1, sk2);
            let p2 = format!("{}{}", sk1, sk2_join);
            let p1_y = skel_yan_re().replace_all(&p1, "${1}").to_string();
            let p2_y = skel_yan_re().replace_all(&p2, "${1}").to_string();
            if old_sk == p1
                || old_sk == p2
                || old_sk_yan == p1
                || old_sk_yan == p2
                || old_sk_yan == p1_y
                || old_sk_yan == p2_y
            {
                if pp_items[j].vyat {
                    return Some(j);
                }
                if pp_items[j + 1].vyat {
                    return Some(j + 1);
                }
                return Some(j);
            }
        }
    }
    None
}

fn align_cluster_to_items(
    spec: &ClusterSpec,
    display_file: &str,
    hugo_base_dir: Option<&str>,
) -> Vec<ReviewItem> {
    let vp_body = spec.vp_raw_body.as_str();
    let pp_lines = bullet_lines_only(&spec.pp_body);
    let fast_pp = if pp_lines.is_empty() {
        Vec::new()
    } else {
        fast_parse_pp_bullets(&pp_lines)
    };

    let mut relevant_files: Vec<String> = Vec::new();
    for p in [&spec.vp_file, &spec.pp_file].into_iter().flatten() {
        let n = norm_str(p);
        if !relevant_files.contains(&n) {
            relevant_files.push(n);
        }
    }
    if relevant_files.is_empty() {
        relevant_files.push(norm_str(display_file));
    }
    let rel_path = vishvasa_rel_path(
        Some(spec.vp_file.as_deref().unwrap_or(display_file)),
        hugo_base_dir,
    );

    let vyat_indices: Vec<usize> = fast_pp
        .iter()
        .enumerate()
        .filter_map(|(i, (_, _, v))| if *v { Some(i) } else { None })
        .collect();
    let mut fast_sugs: Vec<(usize, usize, String, String, usize)> = Vec::new();
    let mut occ_cnt: HashMap<String, usize> = HashMap::new();
    for caps in dev_sug_re().captures_iter(vp_body) {
        let m = caps.get(0).unwrap();
        let o_s = caps.get(1).unwrap().as_str().to_string();
        let n_s = caps.get(2).unwrap().as_str().to_string();
        if is_accent_suggestion_pair(&o_s, &n_s) {
            let raw_t = format!("[[{}|{}]]", o_s, n_s);
            let oi = *occ_cnt.get(&raw_t).unwrap_or(&0);
            occ_cnt.insert(raw_t, oi + 1);
            fast_sugs.push((
                byte_to_utf16_offset(vp_body, m.start()),
                byte_to_utf16_offset(vp_body, m.end()),
                o_s,
                n_s,
                oi,
            ));
        }
    }
    if fast_sugs.is_empty() {
        return Vec::new();
    }

    if !vp_body.is_empty() && fast_sugs.len() == vyat_indices.len() {
        let mut matched_fast = true;
        let mut items_fast = Vec::with_capacity(fast_sugs.len());
        for (&ii, (s_pos, e_pos, o_s, n_s, oi)) in vyat_indices.iter().zip(fast_sugs.iter()) {
            let (ar, _, _) = &fast_pp[ii];
            let ar_b_raw = bare_deva_fast(ar);
            let ar_b = trim_end_chars(&ar_b_raw, &['ः', 'म', '्', 'न', 'त']);
            let ob = bare_deva_fast(o_s);
            let ar_chars: Vec<char> = ar_b.chars().collect();
            let ob_chars: Vec<char> = ob.chars().collect();
            if ar_chars.len() >= 2 {
                let ar_pref: String = ar_chars.iter().take(3).collect();
                let ob_pref: String = ob_chars.iter().take(3).collect();
                if !ob.contains(&ar_pref) && !ar_b.contains(&ob_pref) {
                    matched_fast = false;
                    break;
                }
            }
            let raw_line = &pp_lines[ii];
            let (core_line, comment_tail) = reconciler::split_padapatha_line_comment(raw_line);
            let existing_fb = extract_feedback_inner(&comment_tail);
            let id_cluster = if spec
                .vp_file
                .as_deref()
                .map(|p| p.contains("/vishvAsa-prastutiH/"))
                .unwrap_or(false)
            {
                0
            } else {
                spec.cluster_idx
            };
            let id_src = format!(
                "vp|{}|{}|{}|{}|{}",
                spec.vp_file.as_deref().unwrap_or(display_file),
                id_cluster,
                o_s,
                n_s,
                oi
            );
            items_fast.push(ReviewItem {
                item_id: sha1_16(&id_src),
                display_file: norm_str(display_file),
                rel_path: rel_path.clone(),
                section_heading: spec.section_heading.clone(),
                cluster_idx: spec.cluster_idx,
                kind: "both".to_string(),
                vp_file: spec.vp_file.as_deref().map(norm_str),
                pp_file: spec.pp_file.as_deref().map(norm_str),
                pp_block_idx: spec.pp_block_idx,
                pp_item_idx: Some(ii),
                pp_line_core: core_line,
                relevant_files: relevant_files.clone(),
                host_files: spec.host_files.clone(),
                vp_summary: spec.vp_summary.clone(),
                vp_raw_body: vp_body.to_string(),
                vp_sug_old: o_s.clone(),
                vp_sug_new: n_s.clone(),
                vp_sug_occ_idx: *oi,
                vp_highlight_ranges: vec![(*s_pos, *e_pos)],
                pp_summary: spec.pp_summary.clone(),
                pp_sh_akha_label: spec.pp_sh_akha_label.clone(),
                pp_lines: pp_lines.clone(),
                pp_target_idx: Some(ii),
                mula_preview: spec.mula_preview.clone(),
                existing_feedback: existing_fb,
                feedback_target: if spec.pp_file.is_some() {
                    "pp".to_string()
                } else {
                    "vp".to_string()
                },
                parallel_rk_file: spec.parallel_rk_file.clone(),
                parallel_rk_label: spec.parallel_rk_label.clone(),
                parallel_rk_text: spec.parallel_rk_text.clone(),
            });
        }
        if matched_fast {
            return items_fast;
        }
    }

    let pp_items: Vec<reconciler::PadapathaItem> = fast_pp
        .iter()
        .map(|(ar, rf, vyat)| reconciler::PadapathaItem {
            ar: ar.clone(),
            r#ref: rf.clone(),
            prov: String::new(),
            vyat: *vyat,
            solid: true,
        })
        .collect();
    let vp_pieces = if vp_body.is_empty() {
        Vec::new()
    } else {
        reconciler::extract_vp_pieces(vp_body)
    };

    let mut pi_to_iis: HashMap<usize, Vec<usize>> = HashMap::new();
    if !vp_pieces.is_empty() && !pp_items.is_empty() {
        let (pp_keys, pp_meta, _, _) = reconciler::flatten_pp_syllables(&pp_items);
        let vp_keys: Vec<(String, String)> = vp_pieces
            .iter()
            .flat_map(|pc| pc.keys.iter().cloned())
            .collect();
        let vp_meta: Vec<(usize, usize)> = vp_pieces
            .iter()
            .enumerate()
            .flat_map(|(pi, pc)| (0..pc.keys.len()).map(move |si| (pi, si)))
            .collect();
        if !pp_keys.is_empty() && !vp_keys.is_empty() && pp_keys.len() <= 350 && vp_keys.len() <= 350
        {
            let mstarts = reconciler::pp_member_starts(&pp_items);
            let pc_syl_sources = reconciler::map_pp_to_vp_syllables(
                vp_body, &vp_pieces, &pp_keys, &pp_meta, &vp_keys, &vp_meta, &mstarts,
            );
            for (pi, syl_srcs) in pc_syl_sources.iter().enumerate() {
                let mut seen_ii: HashSet<usize> = HashSet::new();
                for srcs in syl_srcs {
                    for tup in srcs {
                        for &pp_si in tup {
                            if pp_si < pp_meta.len() {
                                let ii = pp_meta[pp_si].0;
                                if seen_ii.insert(ii) {
                                    pi_to_iis.entry(pi).or_default().push(ii);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let sug_pis: Vec<usize> = vp_pieces
        .iter()
        .enumerate()
        .filter_map(|(pi, pc)| {
            if pc.is_sug && is_accent_suggestion_pair(&pc.old, &pc.new) {
                Some(pi)
            } else {
                None
            }
        })
        .collect();
    let mut sug_occ_of_pi: HashMap<usize, usize> = HashMap::new();
    let mut occ_counter: HashMap<String, usize> = HashMap::new();
    for &pi in &sug_pis {
        let raw_tok = format!("[[{}|{}]]", vp_pieces[pi].old, vp_pieces[pi].new);
        let oi = *occ_counter.get(&raw_tok).unwrap_or(&0);
        sug_occ_of_pi.insert(pi, oi);
        occ_counter.insert(raw_tok, oi + 1);
    }

    let mut items_out = Vec::with_capacity(sug_pis.len());
    for pi in sug_pis {
        let pc = &vp_pieces[pi];
        let mapped_iis: Vec<usize> = pi_to_iis
            .get(&pi)
            .map(|v| v.iter().copied().filter(|&ii| ii < pp_items.len()).collect())
            .unwrap_or_default();
        let mut target_ii: Option<usize> = if !mapped_iis.is_empty() {
            mapped_iis
                .iter()
                .copied()
                .find(|&ii| pp_items[ii].vyat)
                .or_else(|| mapped_iis.first().copied())
        } else {
            None
        };
        if target_ii.is_none() && !pp_items.is_empty() {
            target_ii = fallback_match_pp_index(&pc.old, &pc.new, &pp_items);
        }

        let mut core_line = String::new();
        let mut existing_fb = String::new();
        let mut fb_target = "vp".to_string();
        if let Some(tii) = target_ii.filter(|&i| i < pp_lines.len()) {
            let (cl, tail) = reconciler::split_padapatha_line_comment(&pp_lines[tii]);
            core_line = cl;
            existing_fb = extract_feedback_inner(&tail);
            if spec.pp_file.is_some() {
                fb_target = "pp".to_string();
            }
        } else {
            let end_b = pc.end.min(vp_body.len());
            let mut slice_end = (end_b + 160).min(vp_body.len());
            while slice_end < vp_body.len() && !vp_body.is_char_boundary(slice_end) {
                slice_end += 1;
            }
            let after = &vp_body[end_b..slice_end];
            let re_after = Regex::new(r"^(?:\*\*)?\s*\+\+\+([^\n+]*?!![^\n+]*?)\+\+\+").unwrap();
            if let Some(c) = re_after.captures(after) {
                existing_fb = c.get(1).unwrap().as_str().trim().to_string();
            }
        }

        let occ_idx = sug_occ_of_pi[&pi];
        let id_cluster = if spec
            .vp_file
            .as_deref()
            .map(|p| p.contains("/vishvAsa-prastutiH/"))
            .unwrap_or(false)
        {
            0
        } else {
            spec.cluster_idx
        };
        let id_src = format!(
            "vp|{}|{}|{}|{}|{}",
            spec.vp_file.as_deref().unwrap_or(display_file),
            id_cluster,
            pc.old,
            pc.new,
            occ_idx
        );
        let hl_s = byte_to_utf16_offset(vp_body, pc.start);
        let hl_e = byte_to_utf16_offset(vp_body, pc.end);

        items_out.push(ReviewItem {
            item_id: sha1_16(&id_src),
            display_file: norm_str(display_file),
            rel_path: rel_path.clone(),
            section_heading: spec.section_heading.clone(),
            cluster_idx: spec.cluster_idx,
            kind: if target_ii.is_some() {
                "both".to_string()
            } else {
                "vp_only".to_string()
            },
            vp_file: spec.vp_file.as_deref().map(norm_str),
            pp_file: spec.pp_file.as_deref().map(norm_str),
            pp_block_idx: spec.pp_block_idx,
            pp_item_idx: target_ii,
            pp_line_core: core_line,
            relevant_files: relevant_files.clone(),
            host_files: spec.host_files.clone(),
            vp_summary: spec.vp_summary.clone(),
            vp_raw_body: vp_body.to_string(),
            vp_sug_old: pc.old.clone(),
            vp_sug_new: pc.new.clone(),
            vp_sug_occ_idx: occ_idx,
            vp_highlight_ranges: vec![(hl_s, hl_e)],
            pp_summary: spec.pp_summary.clone(),
            pp_sh_akha_label: spec.pp_sh_akha_label.clone(),
            pp_lines: pp_lines.clone(),
            pp_target_idx: target_ii,
            mula_preview: spec.mula_preview.clone(),
            existing_feedback: existing_fb,
            feedback_target: fb_target,
            parallel_rk_file: spec.parallel_rk_file.clone(),
            parallel_rk_label: spec.parallel_rk_label.clone(),
            parallel_rk_text: spec.parallel_rk_text.clone(),
        });
    }
    items_out
}

// ---------- Cluster extraction & directory scanning ----------

fn filter_pp_blocks_for_sh_akha(
    pp_blocks: Vec<(String, String, usize)>,
    ref_path: &str,
) -> Vec<(String, String, usize)> {
    if pp_blocks.len() <= 1 {
        return pp_blocks;
    }
    if ref_path.contains("/kANvam/") {
        let cand: Vec<_> = pp_blocks
            .iter()
            .filter(|b| {
                reconciler::parse_padapatha_header(&b.0)
                    .0
                    .as_deref()
                    .unwrap_or("")
                    .contains("काण्व")
            })
            .cloned()
            .collect();
        if !cand.is_empty() {
            return cand;
        }
    }
    if ref_path.contains("/ekAgnikANDam/") {
        let cand: Vec<_> = pp_blocks
            .iter()
            .filter(|b| {
                reconciler::parse_padapatha_header(&b.0)
                    .0
                    .as_deref()
                    .unwrap_or("")
                    .contains("एकाग्निकाण्ड")
            })
            .cloned()
            .collect();
        if !cand.is_empty() {
            return cand;
        }
    }
    let unqual: Vec<_> = pp_blocks
        .iter()
        .filter(|b| reconciler::parse_padapatha_header(&b.0).0.is_none())
        .cloned()
        .collect();
    if unqual.is_empty() {
        pp_blocks
    } else {
        unqual
    }
}

fn extract_clusters_from_static_sarvash(
    fp: &str,
    vp_file_override: Option<&str>,
    host_files: &[String],
    hugo_base_dir: Option<&str>,
    static_vp_cache: &mut HashMap<String, (String, String)>,
) -> Vec<ClusterSpec> {
    let (pp_blocks, mula_preview) = extract_pp_blocks_from_file(fp);
    let vp_file = match vp_file_override {
        Some(v) => v.to_string(),
        None => match paired_static_sibling(fp, "sarvASh_TIkAH", "vishvAsa-prastutiH") {
            Some(v) => v,
            None => return Vec::new(),
        },
    };
    let (vp_summary, vp_raw_body) = extract_static_vp_body(&vp_file);
    let has_vp_sug = dev_sug_re()
        .captures_iter(&vp_raw_body)
        .any(|c| is_accent_suggestion_pair(&c[1], &c[2]));
    if !has_vp_sug {
        return Vec::new();
    }
    let selected_pps = filter_pp_blocks_for_sh_akha(pp_blocks, &vp_file);
    let first_pp_body = selected_pps.first().map(|x| x.1.as_str()).unwrap_or("");
    let (par_file, par_label, par_text) = resolve_canonical_parallel_rk(
        &[fp.to_string()],
        Some(&vp_file),
        first_pp_body,
        hugo_base_dir,
        static_vp_cache,
    );
    let mut specs = Vec::new();
    if let Some((pp_hdr, pp_body, pp_idx)) = selected_pps.into_iter().next() {
        let (sh_akha, _, _) = reconciler::parse_padapatha_header(&pp_hdr);
        specs.push(ClusterSpec {
            section_heading: String::new(),
            cluster_idx: pp_idx,
            vp_summary,
            vp_raw_body,
            vp_file: Some(vp_file),
            pp_summary: pp_hdr,
            pp_body,
            pp_file: Some(fp.to_string()),
            pp_block_idx: pp_idx,
            pp_sh_akha_label: sh_akha,
            mula_preview,
            host_files: host_files.to_vec(),
            parallel_rk_file: par_file,
            parallel_rk_label: par_label,
            parallel_rk_text: par_text,
        });
    } else {
        specs.push(ClusterSpec {
            section_heading: String::new(),
            cluster_idx: 0,
            vp_summary,
            vp_raw_body,
            vp_file: Some(vp_file),
            pp_summary: String::new(),
            pp_body: String::new(),
            pp_file: None,
            pp_block_idx: 0,
            pp_sh_akha_label: None,
            mula_preview,
            host_files: host_files.to_vec(),
            parallel_rk_file: par_file,
            parallel_rk_label: par_label,
            parallel_rk_text: par_text,
        });
    }
    specs
}

#[derive(Debug, Clone)]
struct BlockEvent {
    start: usize,
    hdr: String,
    body: String,
    src_file: String,
    inc_url: Option<String>,
    pp_block_idx: usize,
}

#[derive(Debug, Clone)]
struct RawCluster {
    start: usize,
    vp_hdr: String,
    vp_body: String,
    vp_file: String,
    vp_inc_url: Option<String>,
    pps: Vec<BlockEvent>,
    mulas: Vec<BlockEvent>,
    sarvas_files: Vec<String>,
}

fn extract_clusters_from_content_or_mixed(
    fp: &str,
    txt: &str,
    hugo_base_dir: &str,
    extra_vp_to_tk: &HashMap<String, Vec<String>>,
    composite_targets_out: Option<&mut Vec<String>>,
) -> Vec<ClusterSpec> {
    let all_inc = find_all_js_include_blocks(txt);
    let outer_headings = outer_heading_positions(txt);
    let mut resolved_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut static_pp_cache: HashMap<String, (Vec<(String, String, usize)>, String)> =
        HashMap::new();
    let mut static_vp_cache: HashMap<String, (String, String)> = HashMap::new();

    let res_url = |u: &str, cache: &mut HashMap<String, Option<String>>| -> Option<String> {
        if let Some(hit) = cache.get(u) {
            return hit.clone();
        }
        let v = seeker::resolve_include_file_path(u, hugo_base_dir, Some(fp));
        cache.insert(u.to_string(), v.clone());
        v
    };

    let norm_fp = norm_str(fp);
    let mut composite_inc_spans: Vec<(usize, usize)> = Vec::new();
    let mut comp_tgts = composite_targets_out;
    for inc_blk in &all_inc {
        let u = inc_blk.url.trim();
        if u.contains("/vishvAsa-prastutiH/") || u.contains("/sarvASh_TIkAH/") {
            continue;
        }
        if let Some(tgt) = res_url(u, &mut resolved_cache) {
            if Path::new(&tgt).is_file() {
                let norm_tgt = norm_str(&tgt);
                if norm_tgt != norm_fp {
                    composite_inc_spans.push((inc_blk.start, inc_blk.end));
                    if let Some(out) = comp_tgts.as_deref_mut() {
                        if !out.contains(&norm_tgt) {
                            out.push(norm_tgt);
                        }
                    }
                }
            }
        }
    }

    let inside_composite_inc = |s: usize, e: usize| -> bool {
        composite_inc_spans.iter().any(|&(cs, ce)| cs <= s && e <= ce)
    };

    let mut events: Vec<BlockEvent> = Vec::new();
    let mut leaf_spans: Vec<(usize, usize)> = Vec::new();
    for blk in iter_plain_leaf_details(txt, false) {
        if inside_composite_inc(blk.start, blk.end) {
            continue;
        }
        let inc_url = seeker::innermost_js_include(blk.start, &all_inc)
            .map(|b| b.url.trim().to_string());
        let src_file = inc_url
            .as_deref()
            .and_then(|u| res_url(u, &mut resolved_cache))
            .unwrap_or_else(|| fp.to_string());
        leaf_spans.push((blk.start, blk.end));
        events.push(BlockEvent {
            start: blk.start,
            hdr: blk.title,
            body: blk.body_raw.trim_matches('\n').to_string(),
            src_file,
            inc_url,
            pp_block_idx: 0,
        });
    }

    for inc_blk in &all_inc {
        let s = inc_blk.start;
        let e = inc_blk.end;
        let u = inc_blk.url.trim();
        if !u.contains("/vishvAsa-prastutiH/") && !u.contains("/sarvASh_TIkAH/") {
            continue;
        }
        if inside_composite_inc(s, e) {
            continue;
        }
        if leaf_spans.iter().any(|&(ls, le)| s <= ls && le <= e) {
            continue;
        }
        let Some(tgt) = res_url(u, &mut resolved_cache) else {
            continue;
        };
        if !Path::new(&tgt).is_file() {
            continue;
        }
        if u.contains("/vishvAsa-prastutiH/") {
            let (v_hdr, v_body) = static_vp_cache
                .entry(tgt.clone())
                .or_insert_with(|| extract_static_vp_body(&tgt))
                .clone();
            events.push(BlockEvent {
                start: s,
                hdr: v_hdr,
                body: v_body,
                src_file: tgt,
                inc_url: Some(u.to_string()),
                pp_block_idx: 0,
            });
        } else if u.contains("/sarvASh_TIkAH/") {
            let (p_list, _) = static_pp_cache
                .entry(tgt.clone())
                .or_insert_with(|| extract_pp_blocks_from_file(&tgt))
                .clone();
            if p_list.is_empty() {
                events.push(BlockEvent {
                    start: s,
                    hdr: String::new(),
                    body: String::new(),
                    src_file: tgt.clone(),
                    inc_url: Some(u.to_string()),
                    pp_block_idx: 0,
                });
            } else {
                for (ph, pb, _) in p_list {
                    events.push(BlockEvent {
                        start: s,
                        hdr: ph,
                        body: pb,
                        src_file: tgt.clone(),
                        inc_url: Some(u.to_string()),
                        pp_block_idx: 0,
                    });
                }
            }
        }
    }

    events.sort_by_key(|ev| ev.start);
    let mut pp_idx_counter: HashMap<String, usize> = HashMap::new();
    for ev in &mut events {
        if ev.hdr.starts_with("पद-पाठः (यान्त्रिकः") {
            if ev.inc_url.is_none() {
                let c = pp_idx_counter.entry(ev.src_file.clone()).or_insert(0);
                ev.pp_block_idx = *c;
                *c += 1;
            } else {
                ev.pp_block_idx = 0;
            }
        }
    }

    let mut clusters_raw: Vec<RawCluster> = Vec::new();
    let mut last_heading_pos: Option<usize> = None;
    for ev in events {
        if ev.hdr.starts_with("विश्वास-प्रस्तुतिः") {
            let mut vp_hdr = ev.hdr.clone();
            let mut vp_body = ev.body.clone();
            if ev.inc_url.is_some() && Path::new(&ev.src_file).is_file() && ev.src_file != fp {
                let (sh, sb) = static_vp_cache
                    .entry(ev.src_file.clone())
                    .or_insert_with(|| extract_static_vp_body(&ev.src_file))
                    .clone();
                vp_hdr = sh;
                vp_body = sb;
            }
            last_heading_pos = Some(ev.start);
            clusters_raw.push(RawCluster {
                start: ev.start,
                vp_hdr,
                vp_body,
                vp_file: ev.src_file,
                vp_inc_url: ev.inc_url,
                pps: Vec::new(),
                mulas: Vec::new(),
                sarvas_files: Vec::new(),
            });
        } else if let (Some(cur), Some(lh)) = (clusters_raw.last_mut(), last_heading_pos) {
            if !outer_headings.iter().any(|&hb| lh < hb && hb < ev.start) {
                if let Some(iu) = &ev.inc_url {
                    if iu.contains("/sarvASh_TIkAH/")
                        && Path::new(&ev.src_file).is_file()
                        && !cur.sarvas_files.contains(&ev.src_file)
                    {
                        cur.sarvas_files.push(ev.src_file.clone());
                    }
                }
                if ev.hdr.starts_with("पद-पाठः (यान्त्रिकः") {
                    cur.pps.push(ev);
                } else if ev.hdr.starts_with("मूलम्") {
                    cur.mulas.push(ev);
                }
            }
        }
    }

    let mut specs = Vec::new();
    for (c_idx, cl) in clusters_raw.into_iter().enumerate() {
        let has_vp_sug = dev_sug_re()
            .captures_iter(&cl.vp_body)
            .any(|c| is_accent_suggestion_pair(&c[1], &c[2]));
        if !has_vp_sug {
            continue;
        }
        let mut pp_cands: Vec<(String, String, Option<String>, usize, bool)> = Vec::new();
        let mut mula_strs: Vec<String> = cl
            .mulas
            .iter()
            .take(3)
            .map(|m| format!("[{}] {}", m.hdr, m.body.trim()))
            .collect();

        let sib_tk = if cl.vp_inc_url.is_some() {
            paired_static_sibling(&cl.vp_file, "vishvAsa-prastutiH", "sarvASh_TIkAH")
        } else {
            None
        };
        if let Some(ref stk) = sib_tk {
            let (s_pps, s_mula) = static_pp_cache
                .entry(stk.clone())
                .or_insert_with(|| extract_pp_blocks_from_file(stk))
                .clone();
            if !s_mula.is_empty() && mula_strs.is_empty() {
                mula_strs = vec![s_mula];
            }
            for (sh, sb, s_idx) in s_pps {
                pp_cands.push((sh, sb, Some(stk.clone()), s_idx, false));
            }
        }
        if pp_cands.is_empty() && !cl.pps.is_empty() {
            let mut seen_pp_srcs: HashSet<String> = HashSet::new();
            for pe in &cl.pps {
                let sf = &pe.src_file;
                if pe.inc_url.is_some() && Path::new(sf).is_file() && sf != fp {
                    if !seen_pp_srcs.insert(sf.clone()) {
                        continue;
                    }
                    let (s_pps, s_mula) = static_pp_cache
                        .entry(sf.clone())
                        .or_insert_with(|| extract_pp_blocks_from_file(sf))
                        .clone();
                    if !s_mula.is_empty() && mula_strs.is_empty() {
                        mula_strs = vec![s_mula];
                    }
                    for (sh, sb, s_idx) in s_pps {
                        pp_cands.push((sh, sb, Some(sf.clone()), s_idx, false));
                    }
                } else {
                    pp_cands.push((
                        pe.hdr.clone(),
                        pe.body.clone(),
                        Some(sf.clone()),
                        pe.pp_block_idx,
                        true,
                    ));
                }
            }
        } else if pp_cands.is_empty() && cl.vp_inc_url.is_some() {
            if let Some(cands) = extra_vp_to_tk.get(&norm_str(&cl.vp_file)) {
                for pf_cand in cands {
                    let (s_pps, s_mula) = static_pp_cache
                        .entry(pf_cand.clone())
                        .or_insert_with(|| extract_pp_blocks_from_file(pf_cand))
                        .clone();
                    if !s_mula.is_empty() && mula_strs.is_empty() {
                        mula_strs = vec![s_mula];
                    }
                    for (sh, sb, s_idx) in s_pps {
                        pp_cands.push((sh, sb, Some(pf_cand.clone()), s_idx, false));
                    }
                    if !pp_cands.is_empty() {
                        break;
                    }
                }
            }
        }

        let ref_path = if fp.contains("/kANvam/") || fp.contains("/ekAgnikANDam/") {
            fp.to_string()
        } else {
            cl.vp_file.clone()
        };
        if pp_cands.len() > 1 {
            if ref_path.contains("/kANvam/") {
                let k_cands: Vec<_> = pp_cands
                    .iter()
                    .filter(|c| {
                        reconciler::parse_padapatha_header(&c.0)
                            .0
                            .as_deref()
                            .unwrap_or("")
                            .contains("काण्व")
                    })
                    .cloned()
                    .collect();
                if !k_cands.is_empty() {
                    pp_cands = k_cands;
                }
            } else if ref_path.contains("/ekAgnikANDam/") {
                let e_cands: Vec<_> = pp_cands
                    .iter()
                    .filter(|c| {
                        reconciler::parse_padapatha_header(&c.0)
                            .0
                            .as_deref()
                            .unwrap_or("")
                            .contains("एकाग्निकाण्ड")
                    })
                    .cloned()
                    .collect();
                if !e_cands.is_empty() {
                    pp_cands = e_cands;
                }
            } else {
                let u_cands: Vec<_> = pp_cands
                    .iter()
                    .filter(|c| reconciler::parse_padapatha_header(&c.0).0.is_none())
                    .cloned()
                    .collect();
                if !u_cands.is_empty() {
                    pp_cands = u_cands;
                }
            }
        }

        let sec_h = nearest_heading(txt, cl.start);
        let mula_preview = mula_strs.into_iter().take(3).collect::<Vec<_>>().join("\n");
        let extra_tks = extra_vp_to_tk
            .get(&norm_str(&cl.vp_file))
            .cloned()
            .unwrap_or_default();
        let mut cand_tks: Vec<String> = pp_cands.iter().filter_map(|c| c.2.clone()).collect();
        cand_tks.extend(cl.sarvas_files.iter().cloned());
        cand_tks.extend(extra_tks);
        let first_pp = pp_cands.first().map(|c| c.1.as_str()).unwrap_or("");
        let (par_file, par_label, par_text) = resolve_canonical_parallel_rk(
            &cand_tks,
            Some(&cl.vp_file),
            first_pp,
            Some(hugo_base_dir),
            &mut static_vp_cache,
        );

        if let Some((ph, pb, pf, pidx, pis_inline)) = pp_cands.into_iter().next() {
            let (sh_akha, _, _) = reconciler::parse_padapatha_header(&ph);
            let hf = if cl.vp_inc_url.is_some() || !pis_inline {
                vec![fp.to_string()]
            } else {
                Vec::new()
            };
            specs.push(ClusterSpec {
                section_heading: sec_h,
                cluster_idx: c_idx,
                vp_summary: cl.vp_hdr,
                vp_raw_body: cl.vp_body,
                vp_file: Some(cl.vp_file),
                pp_summary: ph,
                pp_body: pb,
                pp_file: pf,
                pp_block_idx: pidx,
                pp_sh_akha_label: sh_akha,
                mula_preview,
                host_files: hf,
                parallel_rk_file: par_file,
                parallel_rk_label: par_label,
                parallel_rk_text: par_text,
            });
        } else {
            let hf = if cl.vp_inc_url.is_some() {
                vec![fp.to_string()]
            } else {
                Vec::new()
            };
            specs.push(ClusterSpec {
                section_heading: sec_h,
                cluster_idx: c_idx,
                vp_summary: cl.vp_hdr,
                vp_raw_body: cl.vp_body,
                vp_file: Some(cl.vp_file),
                pp_summary: String::new(),
                pp_body: String::new(),
                pp_file: None,
                pp_block_idx: 0,
                pp_sh_akha_label: None,
                mula_preview,
                host_files: hf,
                parallel_rk_file: par_file,
                parallel_rk_label: par_label,
                parallel_rk_text: par_text,
            });
        }
    }
    specs
}

fn collect_md_files(root: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::from(root)];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file()
                && p.extension()
                    .map(|e| e.eq_ignore_ascii_case("md"))
                    .unwrap_or(false)
            {
                out.push(p.to_string_lossy().to_string());
            }
        }
    }
    out.sort();
    out
}

fn build_host_include_index(
    abs_dir: &str,
    hugo_base_dir: &str,
) -> (HashMap<String, Vec<String>>, HashMap<String, Vec<String>>) {
    let mut scan_roots: Vec<String> = vec![abs_dir.to_string()];
    let p_abs = Path::new(abs_dir);
    let parts: Vec<String> = p_abs
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    if let Some(st_idx) = parts.iter().position(|x| x == "static") {
        let mut trimmed = parts.clone();
        for layer in ["vishvAsa-prastutiH", "sarvASh_TIkAH"] {
            if let Some(rel_pos) = trimmed[st_idx..].iter().position(|x| x == layer) {
                trimmed.truncate(st_idx + rel_pos);
                break;
            }
        }
        let mut content_parts = trimmed;
        content_parts[st_idx] = "content".to_string();
        let mut cand_list = vec![content_parts.clone()];
        if content_parts.len() > st_idx + 1 {
            if let Some(last) = content_parts.last() {
                if matches!(last.as_str(), "Rk" | "yajuH" | "mantraH") {
                    cand_list.push(content_parts[..content_parts.len() - 1].to_vec());
                }
            }
        }
        for cand_parts in cand_list {
            let mut pb = PathBuf::new();
            for cp in cand_parts {
                pb.push(cp);
            }
            let s = pb.to_string_lossy().to_string();
            if pb.is_dir() && !scan_roots.contains(&s) {
                scan_roots.push(s);
            }
        }
    }

    let mut file_to_hosts: HashMap<String, Vec<String>> = HashMap::new();
    let mut vp_to_paired_tk: HashMap<String, Vec<String>> = HashMap::new();
    let mut res_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut seen_files: HashSet<String> = HashSet::new();

    for root in scan_roots {
        for hfp in collect_md_files(&root) {
            let nhfp = norm_str(&hfp);
            if !seen_files.insert(nhfp.clone()) || !Path::new(&nhfp).is_file() {
                continue;
            }
            let base = Path::new(&nhfp)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if base == "_index.md" || base == "file_list.md" {
                continue;
            }
            let txt = fs::read_to_string(&nhfp).unwrap_or_default();
            if !txt.contains("js_include")
                || (!txt.contains("vishvAsa-prastutiH") && !txt.contains("sarvASh_TIkAH"))
            {
                continue;
            }
            let mut spans = find_all_js_include_blocks(&txt);
            spans.sort_by(|a, b| {
                a.start
                    .cmp(&b.start)
                    .then_with(|| (b.end - b.start).cmp(&(a.end - a.start)))
            });
            let outer_h = outer_heading_positions(&txt);
            let mut last_vp: Option<String> = None;
            let mut last_vp_pos = 0usize;
            for b in spans {
                let s = b.start;
                let u = b.url.trim().to_string();
                let tgt = if let Some(hit) = res_cache.get(&u) {
                    hit.clone()
                } else {
                    let t = seeker::resolve_include_file_path(&u, hugo_base_dir, Some(&nhfp));
                    let val = t.map(|p| norm_str(&p)).filter(|p| Path::new(p).is_file());
                    res_cache.insert(u.clone(), val.clone());
                    val
                };
                let Some(tgt) = tgt else { continue };
                let hosts = file_to_hosts.entry(tgt.clone()).or_default();
                if !hosts.contains(&nhfp) {
                    hosts.push(nhfp.clone());
                }
                if u.contains("/vishvAsa-prastutiH/") {
                    last_vp = Some(tgt);
                    last_vp_pos = s;
                } else if u.contains("/sarvASh_TIkAH/") {
                    if let Some(ref lvp) = last_vp {
                        if !outer_h.iter().any(|&hb| last_vp_pos < hb && hb < s) {
                            let tks = vp_to_paired_tk.entry(lvp.clone()).or_default();
                            if !tks.contains(&tgt) {
                                tks.push(tgt);
                            }
                        }
                    }
                }
            }
        }
    }
    (file_to_hosts, vp_to_paired_tk)
}

fn append_specs_helper(
    specs: Vec<ClusterSpec>,
    display_fp: &str,
    hugo_base: &str,
    file_to_hosts: &HashMap<String, Vec<String>>,
    comp_host_map: &HashMap<String, Vec<String>>,
    idx_by_id: &mut HashMap<String, usize>,
    all_items: &mut Vec<ReviewItem>,
) {
    for sp in specs {
        for mut it in align_cluster_to_items(&sp, display_fp, Some(hugo_base)) {
            let vp_norm = it.vp_file.as_deref().map(norm_str).unwrap_or_default();
            let pp_norm = it.pp_file.as_deref().map(norm_str).unwrap_or_default();
            for ref_f in [it.vp_file.clone(), it.pp_file.clone()].into_iter().flatten() {
                let norm_ref = norm_str(&ref_f);
                for hf in file_to_hosts
                    .get(&norm_ref)
                    .into_iter()
                    .flatten()
                    .chain(comp_host_map.get(&norm_ref).into_iter().flatten())
                {
                    if !it.host_files.contains(hf) && hf != &vp_norm && hf != &pp_norm {
                        it.host_files.push(hf.clone());
                    }
                }
            }
            if let Some(&prev_idx) = idx_by_id.get(&it.item_id) {
                let prev = &mut all_items[prev_idx];
                let p_vp = prev.vp_file.as_deref().map(norm_str).unwrap_or_default();
                let p_pp = prev.pp_file.as_deref().map(norm_str).unwrap_or_default();
                for hf in it.host_files {
                    if !prev.host_files.contains(&hf) && hf != p_vp && hf != p_pp {
                        prev.host_files.push(hf);
                    }
                }
                continue;
            }
            let new_idx = all_items.len();
            idx_by_id.insert(it.item_id.clone(), new_idx);
            all_items.push(it);
        }
    }
}

pub fn scan_directory(dir_path: &str) -> ReviewResult<ScanData> {
    let abs_dir = norm_str(dir_path);
    if !Path::new(&abs_dir).is_dir() {
        return Err(ReviewError::NotFound(format!(
            "Directory not found: {}",
            dir_path
        )));
    }
    let hugo_base = infer_hugo_base_dir(&abs_dir);
    let (file_to_hosts, vp_to_paired_tk) = build_host_include_index(&abs_dir, &hugo_base);
    let mut pending_files = collect_md_files(&abs_dir);

    let mut all_items: Vec<ReviewItem> = Vec::new();
    let mut idx_by_id: HashMap<String, usize> = HashMap::new();
    let mut scan_vp_cache: HashMap<String, (String, String)> = HashMap::new();
    let mut comp_host_map: HashMap<String, Vec<String>> = HashMap::new();
    let mut visited_files: HashSet<String> = HashSet::new();

    let mut scan_idx = 0usize;
    while scan_idx < pending_files.len() {
        let fp = pending_files[scan_idx].clone();
        scan_idx += 1;
        let norm_fp = norm_str(&fp);
        if visited_files.contains(&norm_fp) || !Path::new(&fp).is_file() {
            continue;
        }
        visited_files.insert(norm_fp.clone());
        let base = Path::new(&fp)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if base == "_index.md" || base == "file_list.md" {
            continue;
        }

        let enqueue_comp = |host_fp: &str,
                            targets: &[String],
                            comp_host_map: &mut HashMap<String, Vec<String>>,
                            visited_files: &HashSet<String>,
                            pending_files: &mut Vec<String>| {
            let norm_host = norm_str(host_fp);
            for tgt in targets {
                let norm_tgt = norm_str(tgt);
                if norm_tgt != norm_host {
                    let h = comp_host_map.entry(norm_tgt.clone()).or_default();
                    if !h.contains(&norm_host) {
                        h.push(norm_host.clone());
                    }
                }
                let tbase = Path::new(&norm_tgt)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if !visited_files.contains(&norm_tgt)
                    && tbase != "_index.md"
                    && tbase != "file_list.md"
                {
                    pending_files.push(norm_tgt);
                }
            }
        };

        if fp.contains("/sarvASh_TIkAH/") {
            let Some(sib_vp) = paired_static_sibling(&fp, "sarvASh_TIkAH", "vishvAsa-prastutiH") else {
                continue;
            };
            let vp_raw = fs::read_to_string(&sib_vp).unwrap_or_default();
            if !vp_raw.contains("[[") {
                continue;
            }
            let specs = extract_clusters_from_static_sarvash(
                &fp,
                None,
                &[],
                Some(&hugo_base),
                &mut scan_vp_cache,
            );
            append_specs_helper(
                specs,
                &sib_vp,
                &hugo_base,
                &file_to_hosts,
                &comp_host_map,
                &mut idx_by_id,
                &mut all_items,
            );
        } else if fp.contains("/vishvAsa-prastutiH/") {
            let txt = fs::read_to_string(&fp).unwrap_or_default();
            if !txt.contains("[[") && !txt.contains("js_include") {
                continue;
            }
            if txt.contains("js_include") {
                let mut comp_tgts = Vec::new();
                let inc_specs = extract_clusters_from_content_or_mixed(
                    &fp,
                    &txt,
                    &hugo_base,
                    &vp_to_paired_tk,
                    Some(&mut comp_tgts),
                );
                enqueue_comp(
                    &fp,
                    &comp_tgts,
                    &mut comp_host_map,
                    &visited_files,
                    &mut pending_files,
                );
                append_specs_helper(
                    inc_specs,
                    &fp,
                    &hugo_base,
                    &file_to_hosts,
                    &comp_host_map,
                    &mut idx_by_id,
                    &mut all_items,
                );
            }
            let (vh, own_vb) = extract_static_vp_body(&fp);
            let has_own_sug = dev_sug_re()
                .captures_iter(&own_vb)
                .any(|c| is_accent_suggestion_pair(&c[1], &c[2]));
            if !has_own_sug {
                continue;
            }
            let sib_pp = paired_static_sibling(&fp, "vishvAsa-prastutiH", "sarvASh_TIkAH");
            if let Some(ref sp) = sib_pp {
                if lexical_norm(Path::new(sp)).starts_with(Path::new(&abs_dir)) {
                    continue;
                }
            }
            let mut specs = Vec::new();
            if let Some(ref sp) = sib_pp {
                specs = extract_clusters_from_static_sarvash(
                    sp,
                    Some(&fp),
                    &[],
                    Some(&hugo_base),
                    &mut scan_vp_cache,
                );
            } else if let Some(tks) = vp_to_paired_tk.get(&norm_str(&fp)) {
                for tk_fp in tks {
                    specs = extract_clusters_from_static_sarvash(
                        tk_fp,
                        Some(&fp),
                        &[],
                        Some(&hugo_base),
                        &mut scan_vp_cache,
                    );
                    if !specs.is_empty() {
                        break;
                    }
                }
            }
            if specs.is_empty() {
                specs.push(ClusterSpec {
                    section_heading: String::new(),
                    cluster_idx: 0,
                    vp_summary: vh,
                    vp_raw_body: own_vb,
                    vp_file: Some(fp.clone()),
                    pp_summary: String::new(),
                    pp_body: String::new(),
                    pp_file: None,
                    pp_block_idx: 0,
                    pp_sh_akha_label: None,
                    mula_preview: String::new(),
                    host_files: Vec::new(),
                    parallel_rk_file: None,
                    parallel_rk_label: String::new(),
                    parallel_rk_text: String::new(),
                });
            }
            append_specs_helper(
                specs,
                &fp,
                &hugo_base,
                &file_to_hosts,
                &comp_host_map,
                &mut idx_by_id,
                &mut all_items,
            );
        } else {
            let txt = fs::read_to_string(&fp).unwrap_or_default();
            if !txt.contains("[[") && !txt.contains("js_include") {
                continue;
            }
            let mut comp_tgts = Vec::new();
            let specs = extract_clusters_from_content_or_mixed(
                &fp,
                &txt,
                &hugo_base,
                &vp_to_paired_tk,
                Some(&mut comp_tgts),
            );
            enqueue_comp(
                &fp,
                &comp_tgts,
                &mut comp_host_map,
                &visited_files,
                &mut pending_files,
            );
            append_specs_helper(
                specs,
                &fp,
                &hugo_base,
                &file_to_hosts,
                &comp_host_map,
                &mut idx_by_id,
                &mut all_items,
            );
        }
    }

    let mut git_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut repo_roots_set: HashSet<String> = HashSet::new();
    if let Some(rr) = find_git_root(&abs_dir, Some(&mut git_cache)) {
        repo_roots_set.insert(rr);
    }
    for it in &all_items {
        for rf in &it.relevant_files {
            if let Some(rr) = find_git_root(rf, Some(&mut git_cache)) {
                repo_roots_set.insert(rr);
            }
        }
    }
    let mut repo_roots: Vec<String> = repo_roots_set.into_iter().collect();
    repo_roots.sort();
    let mut file_statuses: HashMap<String, String> = HashMap::new();
    let mut repo_staged: HashMap<String, Vec<String>> = HashMap::new();
    for rr in &repo_roots {
        let (smap, staged) = get_git_status_map(rr);
        file_statuses.extend(smap);
        repo_staged.insert(rr.clone(), staged);
    }

    Ok(ScanData {
        dir_path: abs_dir,
        hugo_base_dir: hugo_base,
        items: all_items,
        file_statuses,
        repo_roots,
        repo_staged,
        git_cache,
        substituted_counts: HashMap::new(),
    })
}

// ---------- State persistence & file summaries ----------

fn state_file_path(dir_path: &str, cache_dir: &str) -> PathBuf {
    let _ = fs::create_dir_all(cache_dir);
    let h = sha1_16(&norm_str(dir_path));
    Path::new(cache_dir).join(format!("state_{}.json", h))
}

pub fn load_review_state(dir_path: &str, cache_dir: &str) -> ReviewState {
    let p = state_file_path(dir_path, cache_dir);
    if p.is_file() {
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(st) = serde_json::from_str::<ReviewState>(&raw) {
                return st;
            }
        }
    }
    ReviewState::default()
}

pub fn save_review_state(dir_path: &str, state: &ReviewState, cache_dir: &str) {
    let p = state_file_path(dir_path, cache_dir);
    let payload = json!({
        "dir_path": norm_str(dir_path),
        "decisions": state.decisions,
        "file_overrides": state.file_overrides,
    });
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        let _ = fs::write(&p, text);
    }
}

fn xy_label(xy: &str) -> &'static str {
    if xy.is_empty() || xy == "clean" {
        return "clean";
    }
    if xy == "??" {
        return "untracked";
    }
    if xy.contains('M') || xy.contains('R') || xy.contains('A') {
        return "modified";
    }
    "modified"
}

fn pair_sort_key(fp: &str) -> (String, u8, String) {
    let stem = fp
        .replace("/vishvAsa-prastutiH/", "/<PAIR>/")
        .replace("/sarvASh_TIkAH/", "/<PAIR>/");
    let rank = if fp.contains("/vishvAsa-prastutiH/") {
        0
    } else if fp.contains("/sarvASh_TIkAH/") {
        1
    } else {
        2
    };
    (stem, rank, fp.to_string())
}

#[derive(Default, Clone, Serialize)]
pub struct FileCount {
    pub accepted: usize,
    pub rejected: usize,
    pub pending: usize,
    pub hold: usize,
    pub with_feedback: usize,
    pub total: usize,
}

pub fn compute_file_summaries(scan_data: &mut ScanData, state: &ReviewState) -> Vec<Value> {
    let mut by_file: HashMap<String, FileCount> = HashMap::new();
    let mut substituted_map: HashMap<String, usize> = HashMap::new();
    for (k, &v) in &scan_data.substituted_counts {
        if v > 0 {
            let nk = norm_str(k);
            substituted_map.insert(nk.clone(), v);
            by_file.entry(nk).or_default();
        }
    }
    for it in &scan_data.items {
        let raw_dec = state
            .decisions
            .get(&it.item_id)
            .map(|s| s.as_str())
            .unwrap_or("pending");
        let dec = match raw_dec {
            "pending" | "accept" | "reject" | "hold" => raw_dec,
            _ => "pending",
        };
        let has_fb = !it.existing_feedback.is_empty();
        let fb_file = if has_fb {
            if it.feedback_target == "pp" {
                it.pp_file
                    .as_deref()
                    .or(it.vp_file.as_deref())
                    .unwrap_or(&it.display_file)
            } else if it.feedback_target == "vp" {
                it.vp_file
                    .as_deref()
                    .or(it.pp_file.as_deref())
                    .unwrap_or(&it.display_file)
            } else {
                it.pp_file
                    .as_deref()
                    .or(it.vp_file.as_deref())
                    .unwrap_or(&it.display_file)
            }
            .pipe(norm_str)
        } else {
            String::new()
        };
        for rf in &it.relevant_files {
            let c = by_file.entry(rf.clone()).or_default();
            c.total += 1;
            match dec {
                "accept" => c.accepted += 1,
                "reject" => c.rejected += 1,
                "hold" => c.hold += 1,
                _ => {
                    if !has_fb {
                        c.pending += 1;
                    }
                }
            }
            if has_fb && norm_str(rf) == fb_file {
                c.with_feedback += 1;
            }
        }
    }
    let mut keys: Vec<String> = by_file.keys().cloned().collect();
    keys.sort_by_key(|fp| pair_sort_key(fp));
    let mut out = Vec::with_capacity(keys.len());
    for rf in keys {
        let counts = &by_file[&rf];
        let xy = scan_data
            .file_statuses
            .get(&rf)
            .map(|s| s.as_str())
            .unwrap_or("clean");
        let dirty = xy != "clean";
        let resolved = counts.accepted + counts.rejected + substituted_map.get(&rf).copied().unwrap_or(0);
        let auto_marked = dirty
            && resolved > 0
            && counts.pending == 0
            && counts.hold == 0
            && counts.with_feedback == 0;
        let marked = if let Some(&ov) = state.file_overrides.get(&rf) {
            dirty && ov
        } else {
            auto_marked
        };
        let repo_root = find_git_root(&rf, Some(&mut scan_data.git_cache));
        let rel_to_repo = match &repo_root {
            Some(rr) => relpath(Path::new(&rf), Path::new(rr)),
            None => rf.clone(),
        };
        let repo_name = repo_root
            .as_deref()
            .and_then(|rr| Path::new(rr).file_name().and_then(|s| s.to_str()))
            .unwrap_or("")
            .to_string();
        let rel_display = vishvasa_rel_path(Some(&rf), Some(&scan_data.hugo_base_dir));
        let label = if xy == "clean" || xy == "??" || xy.contains('M') || xy.contains('R') || xy.contains('A') {
            xy_label(xy).to_string()
        } else {
            let trimmed = xy.trim();
            if trimmed.is_empty() {
                "clean".to_string()
            } else {
                trimmed.to_string()
            }
        };
        out.push(json!({
            "file_path": rf,
            "rel_display": rel_display,
            "repo_root": repo_root,
            "repo_name": repo_name,
            "rel_to_repo": rel_to_repo,
            "git_xy": xy,
            "git_label": label,
            "dirty": dirty,
            "counts": counts,
            "auto_marked": auto_marked,
            "marked": marked,
        }));
    }
    out
}

trait PipeExt: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> PipeExt for T {}

// ---------- Edits: Accept/Reject/Pending, Feedback, Canonical Rk Substitution ----------

fn sync_prefills_for_edited(
    edited_files: &[String],
    item: &ReviewItem,
    hugo_base_dir: &str,
    scan_dir: Option<&str>,
) -> Vec<String> {
    if edited_files.is_empty() {
        return Vec::new();
    }
    let mut roots: Vec<String> = Vec::new();
    let mut push_dir = |d: Option<&str>| {
        if let Some(p) = d {
            if !p.is_empty() && Path::new(p).is_dir() && !roots.contains(&p.to_string()) {
                roots.push(p.to_string());
            }
        }
    };
    push_dir(scan_dir);
    push_dir(
        Path::new(&edited_files[0])
            .parent()
            .and_then(|p| p.to_str()),
    );
    for h in &item.host_files {
        push_dir(Path::new(h).parent().and_then(|p| p.to_str()));
    }
    let static_edited: Vec<String> = edited_files
        .iter()
        .filter(|f| f.contains("/static/"))
        .cloned()
        .collect();
    let sync_targets = if !static_edited.is_empty() {
        static_edited
    } else if !item.host_files.is_empty() {
        edited_files.to_vec()
    } else {
        Vec::new()
    };
    if !sync_targets.is_empty() && !roots.is_empty() {
        if let Ok(refreshed) = transformer::surgical_prefill_transitive(
            &roots,
            &sync_targets,
            hugo_base_dir,
            &[],
            false,
            true,
            true,
            10,
            false,
        ) {
            let mut v: Vec<String> = refreshed.into_iter().collect();
            v.sort();
            return v;
        }
    }
    Vec::new()
}

fn find_non_include_occurrences(txt: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let (fm, _) = strip_frontmatter(txt);
    let fm_end = fm.len();
    let inc_spans: Vec<(usize, usize)> = find_all_js_include_blocks(txt)
        .into_iter()
        .map(|b| (char_to_byte(txt, b.start), char_to_byte(txt, b.end)))
        .collect();
    let mut hits = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = txt[pos..].find(needle) {
        let ms = pos + rel;
        let me = ms + needle.len();
        pos = me;
        if ms < fm_end {
            continue;
        }
        if inc_spans.iter().any(|&(is, ie)| !(me <= is || ms >= ie)) {
            continue;
        }
        hits.push((ms, me));
    }
    hits
}

fn strip_feedback_for_compare(s: &str) -> String {
    inline_feedback_strip_re().replace_all(s, "").trim().to_string()
}

fn sync_sibling_vp_snapshots(
    items: &mut [ReviewItem],
    target_idx: usize,
    fp: &str,
    old_body: &str,
    new_body: &str,
    edit_end_u16: usize,
    delta_u16: isize,
    was_raw_sug: bool,
    will_be_raw_sug: bool,
    rescan_tokens: bool,
    item_old: &str,
    item_new: &str,
) {
    let norm_fp = norm_str(fp);
    for (idx, sib) in items.iter_mut().enumerate() {
        if idx == target_idx {
            continue;
        }
        let sib_fp = norm_str(sib.vp_file.as_deref().unwrap_or(&sib.display_file));
        if sib_fp != norm_fp || sib.vp_raw_body != old_body {
            continue;
        }
        sib.vp_raw_body = new_body.to_string();
        if rescan_tokens && (!sib.vp_sug_old.is_empty() || !sib.vp_sug_new.is_empty()) {
            let sib_tok = format!("[[{}|{}]]", sib.vp_sug_old, sib.vp_sug_new);
            let occs: Vec<_> = new_body.match_indices(&sib_tok).collect();
            if sib.vp_sug_occ_idx < occs.len() {
                let (bstart, matched) = occs[sib.vp_sug_occ_idx];
                sib.vp_highlight_ranges = vec![(
                    byte_to_utf16_offset(new_body, bstart),
                    byte_to_utf16_offset(new_body, bstart + matched.len()),
                )];
                continue;
            }
        }
        let mut shifted_ranges = Vec::with_capacity(sib.vp_highlight_ranges.len());
        let mut shifted_after = false;
        for &(ss, se) in &sib.vp_highlight_ranges {
            if ss >= edit_end_u16 {
                let nss = (ss as isize + delta_u16).max(0) as usize;
                let nse = (se as isize + delta_u16).max(0) as usize;
                shifted_ranges.push((nss, nse));
                shifted_after = true;
            } else {
                shifted_ranges.push((ss, se));
            }
        }
        sib.vp_highlight_ranges = shifted_ranges;
        if shifted_after && (sib.vp_sug_old.as_str(), sib.vp_sug_new.as_str()) == (item_old, item_new)
        {
            if was_raw_sug && !will_be_raw_sug && sib.vp_sug_occ_idx > 0 {
                sib.vp_sug_occ_idx -= 1;
            } else if !was_raw_sug && will_be_raw_sug {
                sib.vp_sug_occ_idx += 1;
            }
        }
    }
}

pub fn apply_vp_decision_for_item(
    items: &mut [ReviewItem],
    target_idx: usize,
    action: &str,
    sync_prefills: bool,
    hugo_base_dir: &str,
    scan_dir: Option<&str>,
) -> ReviewResult<Value> {
    if !matches!(action, "accept" | "reject" | "pending") {
        return Err(ReviewError::Invalid(format!(
            "Unsupported VP decision action: {:?}",
            action
        )));
    }
    let item_snapshot = items[target_idx].clone();
    let fp = item_snapshot
        .vp_file
        .as_deref()
        .unwrap_or(&item_snapshot.display_file)
        .to_string();
    if fp.is_empty() || !Path::new(&fp).is_file() {
        return Err(ReviewError::NotFound(format!(
            "Target विश्वास-प्रस्तुतिः file not found: {}",
            fp
        )));
    }
    let &(s_u16, e_u16) = item_snapshot.vp_highlight_ranges.first().ok_or_else(|| {
        ReviewError::Invalid(format!(
            "Missing VP highlight range for item {}",
            item_snapshot.item_id
        ))
    })?;
    let old_body = item_snapshot.vp_raw_body.clone();
    let sb = utf16_to_byte_offset(&old_body, s_u16).ok_or_else(|| {
        ReviewError::Invalid(format!(
            "Invalid VP range ({}, {}) for body",
            s_u16, e_u16
        ))
    })?;
    let eb = utf16_to_byte_offset(&old_body, e_u16).ok_or_else(|| {
        ReviewError::Invalid(format!(
            "Invalid VP range ({}, {}) for body",
            s_u16, e_u16
        ))
    })?;
    if sb > eb {
        return Err(ReviewError::Invalid(format!(
            "Invalid VP range ({}, {})",
            s_u16, e_u16
        )));
    }

    let rep = match action {
        "accept" => item_snapshot.vp_sug_new.clone(),
        "reject" => item_snapshot.vp_sug_old.clone(),
        _ => format!("[[{}|{}]]", item_snapshot.vp_sug_old, item_snapshot.vp_sug_new),
    };

    let mut new_body = format!("{}{}{}", &old_body[..sb], rep, &old_body[eb..]);
    if new_body == old_body {
        return Ok(json!({
            "edited_files": [],
            "refreshed_hosts": [],
            "vp_raw_body": item_snapshot.vp_raw_body,
            "vp_highlight_ranges": item_snapshot.vp_highlight_ranges,
        }));
    }

    let txt = fs::read_to_string(&fp)
        .map_err(|e| ReviewError::Runtime(format!("Failed reading {}: {}", fp, e)))?;
    let mut new_txt: Option<String> = None;
    let mut fallback_used = false;
    let raw_sug_tok = format!("[[{}|{}]]", item_snapshot.vp_sug_old, item_snapshot.vp_sug_new);

    if fp.contains("/vishvAsa-prastutiH/") {
        if txt.contains(&old_body) {
            new_txt = Some(txt.replacen(&old_body, &new_body, 1));
        } else {
            let stripped_old = old_body.trim();
            let stripped_new = new_body.trim();
            if !stripped_old.is_empty() && txt.contains(stripped_old) {
                new_txt = Some(txt.replacen(stripped_old, stripped_new, 1));
            } else {
                let old_tok = &old_body[sb..eb];
                let occ_idx = if old_tok == raw_sug_tok {
                    item_snapshot.vp_sug_occ_idx
                } else {
                    0
                };
                let occ_list = find_non_include_occurrences(&txt, old_tok);
                if occ_idx < occ_list.len() {
                    let (ts, te) = occ_list[occ_idx];
                    new_txt = Some(format!("{}{}{}", &txt[..ts], rep, &txt[te..]));
                    fallback_used = true;
                }
            }
        }
    } else {
        for vm in iter_plain_leaf_details(&txt, true) {
            if !vm.title.starts_with("विश्वास-प्रस्तुतिः") {
                continue;
            }
            let vb_raw = &vm.body_raw;
            let vb_cmp = vb_raw.trim_matches('\n');
            if vb_cmp == old_body
                || strip_feedback_for_compare(vb_cmp) == strip_feedback_for_compare(&old_body)
            {
                let new_vb = if vb_raw.contains(&old_body) {
                    vb_raw.replacen(&old_body, &new_body, 1)
                } else {
                    let old_tok = &old_body[sb..eb];
                    let occ_idx = if old_tok == raw_sug_tok {
                        item_snapshot.vp_sug_occ_idx
                    } else {
                        0
                    };
                    let occ_list: Vec<_> = vb_raw.match_indices(old_tok).collect();
                    if occ_idx >= occ_list.len() {
                        return Err(ReviewError::Invalid(format!(
                            "Could not locate {:?} in विश्वास-प्रस्तुतिः block of {} (file changed on disk — press Ctrl+R to rescan)",
                            old_tok, fp
                        )));
                    }
                    let (ts, matched) = occ_list[occ_idx];
                    fallback_used = true;
                    format!("{}{}{}", &vb_raw[..ts], rep, &vb_raw[ts + matched.len()..])
                };
                let new_block = format!(
                    "{}{}{}",
                    slice_char_range(&txt, vm.start, vm.body_start),
                    new_vb,
                    slice_char_range(&txt, vm.close_start, vm.end)
                );
                new_txt = Some(format!(
                    "{}{}{}",
                    slice_char_range(&txt, 0, vm.start),
                    new_block,
                    slice_char_range(&txt, vm.end, txt.chars().count())
                ));
                break;
            }
        }
    }

    let Some(new_txt) = new_txt else {
        return Err(ReviewError::Invalid(format!(
            "Could not locate target विश्वास-प्रस्तुतिः block in {} (file changed on disk since last scan — press Ctrl+R to rescan)",
            fp
        )));
    };
    if details_common::count_details_tags(&new_txt, false)
        != details_common::count_details_tags(&txt, false)
    {
        return Err(ReviewError::Runtime(format!(
            "Refused edit that would unbalance <details> in {}",
            fp
        )));
    }
    fs::write(&fp, &new_txt)
        .map_err(|e| ReviewError::Runtime(format!("Failed writing {}: {}", fp, e)))?;

    let rep_u16 = rep.encode_utf16().count();
    let delta_u16 = rep_u16 as isize - (e_u16 as isize - s_u16 as isize);
    let was_raw_sug = &old_body[sb..eb] == raw_sug_tok;
    let will_be_raw_sug = rep == raw_sug_tok;

    let new_ranges = if fallback_used && fp.contains("/vishvAsa-prastutiH/") {
        let (_, extracted) = extract_static_vp_body_text(&new_txt);
        new_body = extracted;
        let occ_idx_new = if will_be_raw_sug {
            item_snapshot.vp_sug_occ_idx
        } else {
            0
        };
        let occ_new: Vec<_> = new_body.match_indices(&rep).collect();
        if occ_idx_new < occ_new.len() {
            let (bs, matched) = occ_new[occ_idx_new];
            vec![(
                byte_to_utf16_offset(&new_body, bs),
                byte_to_utf16_offset(&new_body, bs + matched.len()),
            )]
        } else {
            vec![(s_u16, s_u16 + rep_u16)]
        }
    } else {
        vec![(s_u16, s_u16 + rep_u16)]
    };

    items[target_idx].vp_highlight_ranges = new_ranges.clone();
    items[target_idx].vp_raw_body = new_body.clone();

    sync_sibling_vp_snapshots(
        items,
        target_idx,
        &fp,
        &old_body,
        &new_body,
        e_u16,
        delta_u16,
        was_raw_sug,
        will_be_raw_sug,
        fallback_used,
        &item_snapshot.vp_sug_old,
        &item_snapshot.vp_sug_new,
    );

    let edited_files = vec![fp];
    let refreshed_hosts = if sync_prefills {
        sync_prefills_for_edited(&edited_files, &items[target_idx], hugo_base_dir, scan_dir)
    } else {
        Vec::new()
    };
    Ok(json!({
        "edited_files": edited_files,
        "refreshed_hosts": refreshed_hosts,
        "vp_raw_body": items[target_idx].vp_raw_body,
        "vp_highlight_ranges": items[target_idx].vp_highlight_ranges,
    }))
}

pub fn insert_feedback_for_item(
    items: &mut [ReviewItem],
    target_idx: usize,
    feedback_text: &str,
    target_mode: &str,
    sync_prefills: bool,
    hugo_base_dir: &str,
    scan_dir: Option<&str>,
) -> ReviewResult<Value> {
    let comment = format_feedback_comment(feedback_text);
    let item_snap = items[target_idx].clone();
    let mode = if target_mode == "auto" {
        if item_snap.pp_file.is_some()
            && !item_snap.pp_line_core.is_empty()
            && item_snap.pp_item_idx.is_some()
        {
            "pp"
        } else {
            "vp"
        }
    } else {
        target_mode
    };

    let mut edited_files: Vec<String> = Vec::new();
    let mut updated_line = item_snap.pp_line_core.clone();

    if matches!(mode, "pp" | "both") {
        if let (Some(fp), Some(pp_item_idx)) = (item_snap.pp_file.as_ref(), item_snap.pp_item_idx) {
            if !item_snap.pp_line_core.is_empty() {
                let txt = fs::read_to_string(fp)
                    .map_err(|e| ReviewError::Runtime(format!("Failed reading {}: {}", fp, e)))?;
                let pp_matches: Vec<_> = iter_plain_leaf_details(&txt, true)
                    .into_iter()
                    .filter(|b| b.title.starts_with("पद-पाठः (यान्त्रिकः"))
                    .collect();
                if item_snap.pp_block_idx >= pp_matches.len() {
                    return Err(ReviewError::Invalid(format!(
                        "Could not locate पद-पाठः block #{} in {}",
                        item_snap.pp_block_idx, fp
                    )));
                }
                let pm = &pp_matches[item_snap.pp_block_idx];
                let mut body_lines: Vec<String> = pm
                    .body_raw
                    .split_inclusive('\n')
                    .map(|s| s.to_string())
                    .collect();
                let bullet_pos: Vec<usize> = body_lines
                    .iter()
                    .enumerate()
                    .filter_map(|(i, l)| if l.starts_with("- ") { Some(i) } else { None })
                    .collect();
                if pp_item_idx >= bullet_pos.len() {
                    return Err(ReviewError::Invalid(format!(
                        "Could not locate bullet #{} in {}",
                        pp_item_idx, fp
                    )));
                }
                let b_idx = bullet_pos[pp_item_idx];
                let orig_ln = &body_lines[b_idx];
                let (raw_core, nl) = if let Some(s) = orig_ln.strip_suffix('\n') {
                    (s, "\n")
                } else {
                    (orig_ln.as_str(), "")
                };
                let (clean_core, _) = reconciler::split_padapatha_line_comment(raw_core);
                if clean_core != item_snap.pp_line_core {
                    return Err(ReviewError::Invalid(format!(
                        "Line mismatch in {}: expected {:?}, found {:?}",
                        fp, item_snap.pp_line_core, clean_core
                    )));
                }
                let new_raw = if comment.is_empty() {
                    clean_core
                } else {
                    format!("{} {}", clean_core, comment)
                };
                body_lines[b_idx] = format!("{}{}", new_raw, nl);
                updated_line = new_raw.clone();

                let new_block = format!(
                    "{}{}{}",
                    slice_char_range(&txt, pm.start, pm.body_start),
                    body_lines.join(""),
                    slice_char_range(&txt, pm.close_start, pm.end)
                );
                let new_txt = format!(
                    "{}{}{}",
                    slice_char_range(&txt, 0, pm.start),
                    new_block,
                    slice_char_range(&txt, pm.end, txt.chars().count())
                );
                if details_common::count_details_tags(&new_txt, false)
                    != details_common::count_details_tags(&txt, false)
                {
                    return Err(ReviewError::Runtime(format!(
                        "Refused edit that would unbalance <details> in {}",
                        fp
                    )));
                }
                fs::write(fp, &new_txt)
                    .map_err(|e| ReviewError::Runtime(format!("Failed writing {}: {}", fp, e)))?;
                edited_files.push(fp.clone());
                if let Some(tidx) = items[target_idx].pp_target_idx {
                    if tidx < items[target_idx].pp_lines.len() {
                        items[target_idx].pp_lines[tidx] = new_raw;
                    }
                }
            }
        }
    }

    if matches!(mode, "vp" | "both") {
        if let Some(fp) = item_snap.vp_file.as_ref() {
            let txt = fs::read_to_string(fp)
                .map_err(|e| ReviewError::Runtime(format!("Failed reading {}: {}", fp, e)))?;
            let mut target_m: Option<(usize, usize)> = None;
            if let (Some(&(shl, ehl)), false) = (
                item_snap.vp_highlight_ranges.first(),
                item_snap.vp_raw_body.is_empty(),
            ) {
                if let (Some(sb), Some(eb)) = (
                    utf16_to_byte_offset(&item_snap.vp_raw_body, shl),
                    utf16_to_byte_offset(&item_snap.vp_raw_body, ehl),
                ) {
                    if sb <= eb {
                        if let Some(base_pos) = txt.find(&item_snap.vp_raw_body) {
                            target_m = Some((base_pos + sb, base_pos + eb));
                        }
                    }
                }
            }

            if target_m.is_none()
                && (!item_snap.vp_sug_old.is_empty() || !item_snap.vp_sug_new.is_empty())
            {
                let token = format!("[[{}|{}]]", item_snap.vp_sug_old, item_snap.vp_sug_new);
                let occs: Vec<_> = txt.match_indices(&token).collect();
                if !occs.is_empty() {
                    if fp.contains("/vishvAsa-prastutiH/") {
                        if item_snap.vp_sug_occ_idx < occs.len() {
                            let (bs, m) = occs[item_snap.vp_sug_occ_idx];
                            target_m = Some((bs, bs + m.len()));
                        }
                    } else {
                        for vm in iter_plain_leaf_details(&txt, true) {
                            if !vm.title.starts_with("विश्वास-प्रस्तुतिः") {
                                continue;
                            }
                            let vb_inner = &vm.body_raw;
                            let inner_occ: Vec<_> = vb_inner.match_indices(&token).collect();
                            let pref40: String = item_snap.vp_raw_body.chars().take(40).collect();
                            if item_snap.vp_sug_occ_idx < inner_occ.len()
                                && (strip_feedback_for_compare(vb_inner.trim_matches('\n'))
                                    == strip_feedback_for_compare(&item_snap.vp_raw_body)
                                    || (!pref40.is_empty() && vb_inner.contains(&pref40)))
                            {
                                let (rs, rm) = inner_occ[item_snap.vp_sug_occ_idx];
                                let bstart = char_to_byte(&txt, vm.body_start);
                                target_m = Some((bstart + rs, bstart + rs + rm.len()));
                                break;
                            }
                        }
                    }
                }
            }

            let mut new_txt: Option<String> = None;
            if let Some((_, mut e_tok)) = target_m {
                if txt[e_tok..].starts_with("**") {
                    e_tok += 2;
                }
                let mut slice_end = (e_tok + 200).min(txt.len());
                while slice_end < txt.len() && !txt.is_char_boundary(slice_end) {
                    slice_end += 1;
                }
                let after = &txt[e_tok..slice_end];
                let re_ex = Regex::new(r"^[ \t]*\+\+\+[^\n+]*?!![^\n+]*?\+\+\+").unwrap();
                if let Some(m_ex) = re_ex.find(after) {
                    if !comment.is_empty() {
                        new_txt = Some(format!(
                            "{}{}{}",
                            &txt[..e_tok],
                            comment,
                            &txt[e_tok + m_ex.end()..]
                        ));
                    } else {
                        new_txt = Some(format!("{}{}", &txt[..e_tok], &txt[e_tok + m_ex.end()..]));
                    }
                } else if !comment.is_empty() {
                    new_txt = Some(format!("{}{}{}", &txt[..e_tok], comment, &txt[e_tok..]));
                } else {
                    new_txt = Some(txt.clone());
                }
            }

            if new_txt.is_none() {
                if fp.contains("/vishvAsa-prastutiH/") {
                    let base_body = txt.trim_end();
                    let (core_vp, _) = reconciler::split_padapatha_line_comment(base_body);
                    new_txt = Some(if comment.is_empty() {
                        format!("{}\n", core_vp)
                    } else {
                        format!("{} {}\n", core_vp, comment)
                    });
                } else {
                    for vm in iter_plain_leaf_details(&txt, true) {
                        if !vm.title.starts_with("विश्वास-प्रस्तुतिः") {
                            continue;
                        }
                        if strip_feedback_for_compare(vm.body_raw.trim_matches('\n'))
                            == strip_feedback_for_compare(&item_snap.vp_raw_body)
                        {
                            let (vb_core, _) = reconciler::split_padapatha_line_comment(
                                vm.body_raw.trim_end_matches('\n'),
                            );
                            let new_vb = if comment.is_empty() {
                                format!("{}\n", vb_core)
                            } else {
                                format!("{} {}\n", vb_core, comment)
                            };
                            let new_block = format!(
                                "{}{}{}",
                                slice_char_range(&txt, vm.start, vm.body_start),
                                new_vb,
                                slice_char_range(&txt, vm.close_start, vm.end)
                            );
                            new_txt = Some(format!(
                                "{}{}{}",
                                slice_char_range(&txt, 0, vm.start),
                                new_block,
                                slice_char_range(&txt, vm.end, txt.chars().count())
                            ));
                            break;
                        }
                    }
                }
            }

            let Some(new_txt) = new_txt else {
                return Err(ReviewError::Invalid(format!(
                    "Could not locate target विश्वास-प्रस्तुतिः span in {}",
                    fp
                )));
            };
            if details_common::count_details_tags(&new_txt, false)
                != details_common::count_details_tags(&txt, false)
            {
                return Err(ReviewError::Runtime(format!(
                    "Refused edit that would unbalance <details> in {}",
                    fp
                )));
            }
            if new_txt != txt {
                fs::write(fp, &new_txt)
                    .map_err(|e| ReviewError::Runtime(format!("Failed writing {}: {}", fp, e)))?;
                if !edited_files.contains(fp) {
                    edited_files.push(fp.clone());
                }
            }

            let old_vp_snap = items[target_idx].vp_raw_body.clone();
            let old_u16 = old_vp_snap.encode_utf16().count();
            if fp.contains("/vishvAsa-prastutiH/") {
                let (_, new_vp_snap) = extract_static_vp_body_text(&new_txt);
                let delta = new_vp_snap.encode_utf16().count() as isize - old_u16 as isize;
                items[target_idx].vp_raw_body = new_vp_snap.clone();
                sync_sibling_vp_snapshots(
                    items,
                    target_idx,
                    fp,
                    &old_vp_snap,
                    &new_vp_snap,
                    0,
                    delta,
                    false,
                    false,
                    true,
                    &item_snap.vp_sug_old,
                    &item_snap.vp_sug_new,
                );
            } else {
                for vm in iter_plain_leaf_details(&new_txt, true) {
                    if vm.title.starts_with("विश्वास-प्रस्तुतिः") {
                        let vb_inner = vm.body_raw.trim_matches('\n').to_string();
                        if strip_feedback_for_compare(&vb_inner)
                            == strip_feedback_for_compare(&old_vp_snap)
                        {
                            let delta = vb_inner.encode_utf16().count() as isize - old_u16 as isize;
                            items[target_idx].vp_raw_body = vb_inner.clone();
                            sync_sibling_vp_snapshots(
                                items,
                                target_idx,
                                fp,
                                &old_vp_snap,
                                &vb_inner,
                                0,
                                delta,
                                false,
                                false,
                                true,
                                &item_snap.vp_sug_old,
                                &item_snap.vp_sug_new,
                            );
                            break;
                        }
                    }
                }
            }
        }
    }

    let refreshed_hosts = if sync_prefills && !edited_files.is_empty() {
        sync_prefills_for_edited(&edited_files, &items[target_idx], hugo_base_dir, scan_dir)
    } else {
        Vec::new()
    };

    items[target_idx].existing_feedback = if comment.is_empty() {
        String::new()
    } else {
        extract_feedback_inner(&comment)
    };
    items[target_idx].feedback_target = if comment.is_empty() {
        String::new()
    } else if matches!(mode, "pp" | "both") {
        "pp".to_string()
    } else if mode == "vp" {
        "vp".to_string()
    } else {
        items[target_idx].feedback_target.clone()
    };

    Ok(json!({
        "edited_files": edited_files,
        "refreshed_hosts": refreshed_hosts,
        "comment": comment,
        "existing_feedback": items[target_idx].existing_feedback,
        "pp_target_line": updated_line,
    }))
}

pub fn submit_review_item(
    items: &mut [ReviewItem],
    target_idx: usize,
    decision: &str,
    feedback_text: &str,
    target_mode: &str,
    sync_prefills: bool,
    hugo_base_dir: &str,
    scan_dir: Option<&str>,
) -> ReviewResult<Value> {
    if !matches!(decision, "pending" | "accept" | "reject") {
        return Err(ReviewError::Invalid(format!(
            "Unsupported review decision: {:?}",
            decision
        )));
    }
    let mut edited_files: Vec<String> = Vec::new();
    let mut refreshed_hosts: Vec<String> = Vec::new();

    let vp_res = apply_vp_decision_for_item(
        items,
        target_idx,
        decision,
        sync_prefills,
        hugo_base_dir,
        scan_dir,
    )?;
    if let Some(arr) = vp_res.get("edited_files").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                edited_files.push(s.to_string());
            }
        }
    }
    if let Some(arr) = vp_res.get("refreshed_hosts").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                refreshed_hosts.push(s.to_string());
            }
        }
    }

    let fb_comment = format_feedback_comment(feedback_text);
    let mut out_comment = format_feedback_comment(&items[target_idx].existing_feedback);
    let mut out_existing = items[target_idx].existing_feedback.clone();
    let mut out_pp_line = items[target_idx]
        .pp_target_idx
        .and_then(|i| items[target_idx].pp_lines.get(i))
        .cloned()
        .unwrap_or_else(|| items[target_idx].pp_line_core.clone());

    if !fb_comment.is_empty() || !items[target_idx].existing_feedback.is_empty() {
        let fb_res = insert_feedback_for_item(
            items,
            target_idx,
            feedback_text,
            target_mode,
            sync_prefills,
            hugo_base_dir,
            scan_dir,
        )?;
        if let Some(arr) = fb_res.get("edited_files").and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    if !edited_files.contains(&s.to_string()) {
                        edited_files.push(s.to_string());
                    }
                }
            }
        }
        if let Some(arr) = fb_res.get("refreshed_hosts").and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    if !refreshed_hosts.contains(&s.to_string()) {
                        refreshed_hosts.push(s.to_string());
                    }
                }
            }
        }
        out_comment = fb_res["comment"].as_str().unwrap_or("").to_string();
        out_existing = fb_res["existing_feedback"].as_str().unwrap_or("").to_string();
        out_pp_line = fb_res["pp_target_line"].as_str().unwrap_or("").to_string();
    }

    Ok(json!({
        "edited_files": edited_files,
        "refreshed_hosts": refreshed_hosts,
        "decision": decision,
        "vp_raw_body": items[target_idx].vp_raw_body,
        "vp_highlight_ranges": items[target_idx].vp_highlight_ranges,
        "comment": out_comment,
        "existing_feedback": out_existing,
        "pp_target_line": out_pp_line,
    }))
}

// ---------- Canonical Rk substitution ----------

pub fn canonical_rk_url(rk_file: &str, hugo_base_dir: &str) -> String {
    let rel = vishvasa_rel_path(Some(rk_file), Some(hugo_base_dir))
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_string();
    let probe = format!("/{}", rel);
    if probe.contains("/static/") {
        if let Some((repo_part, rest)) = rel.split_once("/static/") {
            return format!("/{}/{}", repo_part, rest);
        }
    }
    format!("/{}", rel)
}

fn render_canonical_rk_stub(url: &str, heading_level: usize, nested_vp: bool) -> String {
    if nested_vp {
        format!(
            r#"<div class="js_include" includetitle="false" newlevelforh1="{}" unfilled url="{}"></div>"#,
            heading_level, url
        )
    } else {
        format!(
            "<div class=\"js_include\" newlevelforh1=\"{}\" title=\"विश्वास-प्रस्तुतिः\" unfilled url=\"{}\">\n<details open><summary><h{}>विश्वास-प्रस्तुतिः …{{Loading}}…</h{}></summary>\n</details>\n</div>",
            heading_level, url, heading_level, heading_level
        )
    }
}

fn heading_level_at(txt: &str, pos_char: usize) -> usize {
    let prefix = slice_char_range(txt, 0, pos_char);
    let hs = section_helper::find_headings(prefix, 1, 6, false, true, true, false, false)
        .unwrap_or_default();
    let enc_lvl = hs.last().map(|h| h.level).unwrap_or(0);
    if enc_lvl > 0 {
        (enc_lvl + 1).min(6)
    } else {
        2
    }
}

pub fn substitute_canonical_rk_for_item(
    item: &ReviewItem,
    sync_prefills: bool,
    hugo_base_dir: &str,
    scan_dir: Option<&str>,
) -> ReviewResult<Value> {
    let par_fp = item
        .parallel_rk_file
        .as_deref()
        .filter(|p| Path::new(p).is_file())
        .ok_or_else(|| {
            ReviewError::Invalid("No parallel canonically accented Ṛk file is linked for this item.".to_string())
        })?;
    let fp = norm_str(item.vp_file.as_deref().unwrap_or(&item.display_file));
    if fp.is_empty() || !Path::new(&fp).is_file() {
        return Err(ReviewError::NotFound(format!(
            "Target विश्वास-प्रस्तुतिः file not found: {}",
            fp
        )));
    }
    if fp == norm_str(par_fp) {
        return Err(ReviewError::Invalid(
            "Target file already is the canonical Ṛk file.".to_string(),
        ));
    }

    let par_url = canonical_rk_url(par_fp, hugo_base_dir);
    let orig_txt = fs::read_to_string(&fp)
        .map_err(|e| ReviewError::Runtime(format!("Failed reading {}: {}", fp, e)))?;
    let old_body = &item.vp_raw_body;
    let mut new_txt: Option<String> = None;

    if fp.contains("/vishvAsa-prastutiH/") {
        let (fm, body) = strip_frontmatter(&orig_txt);
        let stripped = body.trim();
        let stripped_chars = stripped.chars().count();
        let top_blocks =
            details_common::parse_details(stripped, None, false, false, false, true)
                .unwrap_or_default();
        let h1_lvl = heading_level_at(&orig_txt, fm.chars().count());
        let stub = render_canonical_rk_stub(&par_url, h1_lvl, true);
        if top_blocks.len() == 1
            && top_blocks[0].start == 0
            && top_blocks[0].end == stripped_chars
            && !top_blocks[0].title.contains('<')
            && top_blocks[0].title.starts_with("विश्वास-प्रस्तुतिः")
        {
            let body_only = &orig_txt[fm.len()..];
            let lead_ws = &body_only[..body_only.len() - body_only.trim_start().len()];
            let trail = &body_only[body_only.trim_end().len()..];
            let trail_ws = if trail.is_empty() { "\n" } else { trail };
            new_txt = Some(format!("{}{}{}{}", fm, lead_ws, stub, trail_ws));
        } else if orig_txt.contains(old_body.as_str()) {
            new_txt = Some(orig_txt.replacen(old_body.as_str(), &stub, 1));
        } else if !old_body.trim().is_empty() && orig_txt.contains(old_body.trim()) {
            new_txt = Some(orig_txt.replacen(old_body.trim(), &stub, 1));
        }
    } else {
        for vm in iter_plain_leaf_details(&orig_txt, true) {
            if !vm.title.starts_with("विश्वास-प्रस्तुतिः") {
                continue;
            }
            let vb_cmp = vm.body_raw.trim_matches('\n');
            if vb_cmp == old_body
                || strip_feedback_for_compare(vb_cmp) == strip_feedback_for_compare(old_body)
            {
                let h1_lvl = heading_level_at(&orig_txt, vm.start);
                let stub = render_canonical_rk_stub(&par_url, h1_lvl, false);
                new_txt = Some(format!(
                    "{}{}{}",
                    slice_char_range(&orig_txt, 0, vm.start),
                    stub,
                    slice_char_range(&orig_txt, vm.end, orig_txt.chars().count())
                ));
                break;
            }
        }
    }

    let mut new_txt = new_txt.ok_or_else(|| {
        ReviewError::Invalid(format!(
            "Could not locate target विश्वास-प्रस्तुतिः block in {} (file changed on disk — press Ctrl+R to rescan)",
            fp
        ))
    })?;

    let filter = transformer::UrlFilter::Callable(&|u: &str| u == par_url);
    if let Ok((prefilled_txt, n_pref)) = transformer::surgical_prefill_content(
        &new_txt,
        &fp,
        Some(&filter),
        hugo_base_dir,
        false,
        false,
        false,
    ) {
        if n_pref > 0 && seeker::has_balanced_tags(&prefilled_txt, false, false) {
            new_txt = prefilled_txt;
        }
    }

    if !seeker::has_balanced_tags(&new_txt, false, false) {
        return Err(ReviewError::Runtime(format!(
            "Refused canonical Ṛk substitution that would unbalance tags in {}",
            fp
        )));
    }
    fs::write(&fp, &new_txt)
        .map_err(|e| ReviewError::Runtime(format!("Failed writing {}: {}", fp, e)))?;

    let edited_files = vec![fp.clone()];
    let refreshed_hosts = if sync_prefills {
        sync_prefills_for_edited(&edited_files, item, hugo_base_dir, scan_dir)
    } else {
        Vec::new()
    };

    Ok(json!({
        "file_path": fp,
        "canonical_url": par_url,
        "orig_txt": orig_txt,
        "post_txt": new_txt,
        "edited_files": edited_files,
        "refreshed_hosts": refreshed_hosts,
    }))
}

pub fn restore_substituted_canonical_rk(
    file_path: &str,
    orig_txt: &str,
    expected_post_txt: &str,
    item: &ReviewItem,
    sync_prefills: bool,
    hugo_base_dir: &str,
    scan_dir: Option<&str>,
) -> ReviewResult<Value> {
    let fp = norm_str(file_path);
    if !Path::new(&fp).is_file() {
        return Err(ReviewError::NotFound(format!(
            "Target file not found for undo: {}",
            fp
        )));
    }
    let cur_txt = fs::read_to_string(&fp)
        .map_err(|e| ReviewError::Runtime(format!("Failed reading {}: {}", fp, e)))?;
    if cur_txt != expected_post_txt {
        return Err(ReviewError::Invalid(format!(
            "Cannot undo substitution: {} was modified afterwards.",
            fp
        )));
    }
    fs::write(&fp, orig_txt)
        .map_err(|e| ReviewError::Runtime(format!("Failed writing {}: {}", fp, e)))?;
    let edited = vec![fp.clone()];
    let refreshed_hosts = if sync_prefills {
        sync_prefills_for_edited(&edited, item, hugo_base_dir, scan_dir)
    } else {
        Vec::new()
    };
    Ok(json!({
        "edited_files": edited,
        "refreshed_hosts": refreshed_hosts,
    }))
}

// ---------- Git commit & diff ----------

pub fn commit_marked_files(
    file_paths: &[String],
    commit_message: &str,
    push: bool,
) -> ReviewResult<Vec<Value>> {
    let msg = {
        let m = commit_message.trim();
        if m.is_empty() {
            "Review accepted accent fix suggestions"
        } else {
            m
        }
    };
    let mut git_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut by_repo: HashMap<String, Vec<String>> = HashMap::new();
    for fp in file_paths {
        let abs_f = norm_str(fp);
        let rr = find_git_root(&abs_f, Some(&mut git_cache)).ok_or_else(|| {
            ReviewError::Invalid(format!("File is not inside a git repository: {}", fp))
        })?;
        let rel = relpath(Path::new(&abs_f), Path::new(&rr));
        by_repo.entry(rr).or_default().push(rel);
    }

    let mut repo_keys: Vec<String> = by_repo.keys().cloned().collect();
    repo_keys.sort();
    let mut results = Vec::new();
    for repo_root in repo_keys {
        let mut unique_rels = Vec::new();
        for r in &by_repo[&repo_root] {
            if !unique_rels.contains(r) {
                unique_rels.push(r.clone());
            }
        }
        let (st_map, pre_staged, rename_sources) = helpers::get_git_status_map_shared(&repo_root)
            .map_err(ReviewError::Runtime)?;

        let mut dirty_rels = Vec::new();
        let mut untracked_rels = Vec::new();
        let mut pathspec_rels = Vec::new();
        let mut seen_ps = HashSet::new();
        for rel in unique_rels {
            let abs_f = norm_str(&Path::new(&repo_root).join(&rel).to_string_lossy());
            let xy = st_map.get(&abs_f).map(|s| s.as_str()).unwrap_or("clean");
            if xy == "clean" {
                continue;
            }
            dirty_rels.push(rel.clone());
            if seen_ps.insert(rel.clone()) {
                pathspec_rels.push(rel.clone());
            }
            if let Some(orig_rel) = rename_sources.get(&rel) {
                if seen_ps.insert(orig_rel.clone()) {
                    pathspec_rels.push(orig_rel.clone());
                }
            }
            if xy == "??" {
                untracked_rels.push(rel);
            }
        }

        if dirty_rels.is_empty() {
            results.push(json!({
                "repo_root": repo_root,
                "committed": [],
                "sha": Value::Null,
                "pushed": false,
                "note": "No uncommitted changes among selected files.",
            }));
            continue;
        }

        if !untracked_rels.is_empty() {
            let flag: &[&str] = if pre_staged.is_empty() {
                &["--"]
            } else {
                &["-N", "--"]
            };
            for chunk in untracked_rels.chunks(200) {
                let mut cmd = Command::new("git");
                cmd.args(["-c", "core.quotePath=false", "-C", &repo_root, "add"]);
                cmd.args(flag);
                cmd.args(chunk);
                let out = cmd
                    .output()
                    .map_err(|e| ReviewError::Runtime(format!("git add failed: {}", e)))?;
                if !out.status.success() {
                    let err_txt = String::from_utf8_lossy(if out.stderr.is_empty() {
                        &out.stdout
                    } else {
                        &out.stderr
                    })
                    .trim()
                    .to_string();
                    return Err(ReviewError::Invalid(if err_txt.is_empty() {
                        format!("git add failed in {}", repo_root)
                    } else {
                        err_txt
                    }));
                }
            }
        }

        let mut tmp_fh = tempfile::NamedTempFile::new()
            .map_err(|e| ReviewError::Runtime(format!("tempfile error: {}", e)))?;
        for (i, p) in pathspec_rels.iter().enumerate() {
            if i > 0 {
                tmp_fh
                    .write_all(b"\x00")
                    .map_err(|e| ReviewError::Runtime(e.to_string()))?;
            }
            tmp_fh
                .write_all(p.as_bytes())
                .map_err(|e| ReviewError::Runtime(e.to_string()))?;
        }
        tmp_fh
            .write_all(b"\x00")
            .map_err(|e| ReviewError::Runtime(e.to_string()))?;
        tmp_fh
            .flush()
            .map_err(|e| ReviewError::Runtime(e.to_string()))?;
        let ps_arg = format!("--pathspec-from-file={}", tmp_fh.path().display());

        let commit_out = Command::new("git")
            .args([
                "-c",
                "core.quotePath=false",
                "-C",
                &repo_root,
                "commit",
                "--only",
                &ps_arg,
                "--pathspec-file-nul",
                "-m",
                msg,
            ])
            .output()
            .map_err(|e| ReviewError::Runtime(format!("git commit failed: {}", e)))?;
        let out_txt = format!(
            "{}\n{}",
            String::from_utf8_lossy(&commit_out.stdout),
            String::from_utf8_lossy(&commit_out.stderr)
        )
        .trim()
        .to_string();
        if !commit_out.status.success() {
            return Err(ReviewError::Invalid(if out_txt.is_empty() {
                format!("git commit failed in {}", repo_root)
            } else {
                out_txt
            }));
        }

        let sha_out = Command::new("git")
            .args(["-C", &repo_root, "rev-parse", "--short", "HEAD"])
            .output()
            .map_err(|e| ReviewError::Runtime(e.to_string()))?;
        let sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_string();
        let mut entry = serde_json::Map::new();
        entry.insert("repo_root".to_string(), json!(repo_root));
        entry.insert("committed".to_string(), json!(dirty_rels));
        entry.insert("sha".to_string(), json!(sha));
        entry.insert("output".to_string(), json!(out_txt));
        entry.insert("preserved_pre_staged".to_string(), json!(pre_staged.len()));
        entry.insert("pushed".to_string(), json!(false));

        if push {
            let push_out = Command::new("git")
                .args(["-c", "core.quotePath=false", "-C", &repo_root, "push"])
                .output()
                .map_err(|e| ReviewError::Runtime(e.to_string()))?;
            let push_txt = format!(
                "{}\n{}",
                String::from_utf8_lossy(&push_out.stdout),
                String::from_utf8_lossy(&push_out.stderr)
            )
            .trim()
            .to_string();
            if push_out.status.success() {
                entry.insert("pushed".to_string(), json!(true));
                entry.insert("push_output".to_string(), json!(push_txt));
            } else {
                entry.insert("pushed".to_string(), json!(false));
                entry.insert(
                    "push_error".to_string(),
                    json!(if push_txt.is_empty() {
                        format!(
                            "git push exited with code {:?}",
                            push_out.status.code()
                        )
                    } else {
                        push_txt
                    }),
                );
            }
        }
        results.push(Value::Object(entry));
    }
    Ok(results)
}

pub fn get_file_diff(file_path: &str) -> String {
    let abs_f = norm_str(file_path);
    let Some(rr) = find_git_root(&abs_f, None) else {
        return "(not in a git repository)".to_string();
    };
    let rel = relpath(Path::new(&abs_f), Path::new(&rr));
    let st = Command::new("git")
        .args(["-C", &rr, "status", "--porcelain", "-uall", "--", &rel])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    if st.starts_with("?? ") {
        let txt = fs::read_to_string(&abs_f).unwrap_or_default();
        let preview: String = txt.chars().take(8000).collect();
        return format!("=== NEW UNTRACKED FILE: {} ===\n{}", rel, preview);
    }
    let diff = Command::new("git")
        .args(["-C", &rr, "diff", "HEAD", "--", &rel])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    if diff.is_empty() {
        "(no diff vs HEAD)".to_string()
    } else {
        diff
    }
}
