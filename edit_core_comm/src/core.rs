//! Core scanner, block resolver, and surgical saver for edit-core-comm.
//! Rust port of `edit_core_comm/core.py`, built on md_curation's Rust core.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use diff_san_shared::helpers;
use md_curation::content_processor::details::common::{self as details_common, DetailBlock};
use md_curation::content_processor::include::{seeker, transformer};
use md_curation::content_processor::section_helper;
use regex::Regex;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};

pub const DEFAULT_HUGO_BASE_DIR: &str = "/home/vvasuki/gitland/vishvAsa";

#[derive(Debug, Clone)]
pub enum CoreError {
    Conflict(String),
    NotFound(String),
    Invalid(String),
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoreError::Conflict(m) | CoreError::NotFound(m) | CoreError::Invalid(m) => write!(f, "{}", m),
        }
    }
}
impl std::error::Error for CoreError {}
pub type CoreResult<T> = Result<T, CoreError>;

pub fn sha1_text(txt: &str) -> String {
    let mut h = Sha1::new();
    h.update(txt.as_bytes());
    let digest = h.finalize();
    let hex: String = digest.iter().map(|b| format!("{:02x}", b)).collect();
    hex.chars().take(16).collect()
}

fn frontmatter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\A(?:\+\+\+\r?\n(?:.*?\r?\n)?\+\+\+(?:\r?\n|\z)|---\r?\n(?:.*?\r?\n)?---(?:\r?\n|\z))").unwrap())
}
fn toml_title_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?m)^title\s*=\s*["'](.+?)["']\s*$"#).unwrap())
}
fn yaml_title_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?m)^title\s*:\s*["']?(.+?)["']?\s*$"#).unwrap())
}
fn volatile_svara_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s*\((?:\d+/\d+\s+व्यत्यस्त-स्वराः|स्वराः\s+पूर्याः|यन्त्र-स्वरः)\)\s*$").unwrap())
}
fn padapatha_clean_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(पद-?पाठः\s*\(यान्त्रिकः)\s*[-–—]\s*[^)]*\)$").unwrap())
}
fn trailing_numeric_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s*[-–—]\s*[०-९0-9]+(?:\s*[,–\-]\s*[०-९0-9]+)*\s*$").unwrap())
}
fn avatarika_summary_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:अवतारिका|विनियोग|प्रस्तावः?|भूमिका|^विषयः$|Note$)").unwrap())
}

const GENERIC_WRAPPERS: [&str; 2] = ["सर्वाष् टीकाः", "सर्वा अवतारिकाः"];

pub fn strip_frontmatter(txt: &str) -> (String, String) {
    match frontmatter_re().find(txt) {
        Some(m) if m.start() == 0 => (txt[..m.end()].to_string(), txt[m.end()..].to_string()),
        _ => (String::new(), txt.to_string()),
    }
}

fn extract_file_title(fm: &str, fp: &str) -> String {
    if !fm.is_empty() {
        if let Some(c) = toml_title_re().captures(fm) {
            return c[1].trim().to_string();
        }
        if let Some(c) = yaml_title_re().captures(fm) {
            return c[1].trim().to_string();
        }
    }
    Path::new(fp)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

pub fn find_git_root(path: &str, cache: &mut HashMap<String, Option<String>>) -> Option<String> {
    // Python: normpath(abspath(fspath)) — lexical absolute, no symlink resolution.
    let abs_p = lexical_norm(&helpers::expand_user_path(path));
    let key = if abs_p.is_dir() {
        abs_p.to_string_lossy().to_string()
    } else {
        abs_p.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()
    };
    if let Some(v) = cache.get(&key) {
        return v.clone();
    }
    let out = helpers::find_git_root_str(&abs_p.to_string_lossy());
    cache.insert(key, out.clone());
    out
}

pub fn lexical_norm_pub(p: &Path) -> PathBuf {
    lexical_norm(p)
}

fn lexical_norm(p: &Path) -> PathBuf {    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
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

pub fn get_git_status_map(repo_root: &str) -> (HashMap<String, String>, Vec<String>) {
    match helpers::get_git_status_map_shared(repo_root) {
        Ok((map, staged, _)) => (map, staged),
        Err(_) => (HashMap::new(), Vec::new()),
    }
}

pub fn infer_hugo_base_dir(scan_path: &str) -> String {
    let abs_p = lexical_norm(&helpers::expand_user_path(scan_path));
    let probe = if abs_p.is_dir() {
        abs_p.clone()
    } else {
        abs_p.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
    };
    let comps: Vec<std::path::Component> = probe.components().collect();
    for i in 1..comps.len() {
        if comps[i].as_os_str() == "vishvAsa" {
            let p: PathBuf = comps[..=i].iter().collect();
            return p.to_string_lossy().to_string();
        }
    }
    let mut cur = Some(probe.as_path());
    while let Some(dir) = cur {
        if dir.join("content").is_dir() || dir.join("static").is_dir() {
            return dir.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| DEFAULT_HUGO_BASE_DIR.to_string());
        }
        cur = dir.parent();
    }
    DEFAULT_HUGO_BASE_DIR.to_string()
}

pub fn vishvasa_rel_path(path: Option<&str>, hugo_base_dir: Option<&str>) -> String {
    let Some(path) = path else { return String::new() };
    if path.is_empty() {
        return String::new();
    }
    let norm_p = lexical_norm(&helpers::expand_user_path(path));
    let base_s = hugo_base_dir.unwrap_or(DEFAULT_HUGO_BASE_DIR);
    let base = lexical_norm(Path::new(base_s));
    if let Ok(rel) = norm_p.strip_prefix(&base) {
        let rel_s = rel.to_string_lossy().to_string();
        if !rel_s.is_empty() && rel_s != "." {
            return rel_s;
        }
    }
    let norm_s = norm_p.to_string_lossy().replace('\\', "/");
    for marker in ["/vishvAsa/", "/repo/"] {
        if let Some(idx) = norm_s.find(marker) {
            return norm_s[idx + marker.len()..].to_string();
        }
    }
    let parts: Vec<String> = norm_p.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
    for seg in ["vedAH", "vedAH_Rk", "vedAH_yajuH", "vedAH_sAma", "mahAbhAratam", "rAmAyaNam"] {
        if let Some(pos) = parts.iter().position(|p| p == seg) {
            return parts[pos..].join("/");
        }
    }
    norm_p.to_string_lossy().to_string()
}

pub fn normalize_commentary_key(group_title: &str, block_title: &str) -> String {
    let grp = volatile_svara_re().replace_all(group_title.trim(), "").trim().to_string();
    let mut blk = volatile_svara_re().replace_all(block_title.trim(), "").trim().to_string();
    if let Some(c) = padapatha_clean_re().captures(&blk) {
        blk = format!("{})", &c[1]);
    }
    if !blk.is_empty() && !blk.starts_with("मूलम्") && !blk.starts_with("विश्वास-प्रस्तुतिः") {
        let cleaned = trailing_numeric_re().replace_all(&blk, "").trim().to_string();
        if !cleaned.is_empty() {
            blk = cleaned;
        }
    }
    if !grp.is_empty() && !GENERIC_WRAPPERS.contains(&grp.as_str()) {
        if grp == "मूलम्" && blk.starts_with("मूलम्") {
            return blk;
        }
        if !blk.is_empty() && blk != grp {
            return format!("{} › {}", grp, blk);
        }
        return grp;
    }
    if !blk.is_empty() {
        blk
    } else if !grp.is_empty() {
        grp
    } else {
        "Comment".to_string()
    }
}

pub fn classify_block_role(group_title: &str, block_title: &str, filter_key: &str) -> String {
    let grp = group_title.trim();
    let blk = volatile_svara_re().replace_all(block_title.trim(), "").trim().to_string();
    if blk.starts_with("विश्वास-प्रस्तुतिः") || grp.starts_with("विश्वास-प्रस्तुतिः") {
        return "vp".to_string();
    }
    if blk.starts_with("पद-पाठः") || blk.starts_with("पदपाठः") {
        return "padapatha".to_string();
    }
    if blk == "मूलम्" || blk.starts_with("मूलम् -") || blk.starts_with("मूलम् (") || (grp == "मूलम्" && blk == "मूलम्") {
        return "mula".to_string();
    }
    if grp == "सर्वा अवतारिकाः" || (avatarika_summary_re().is_match(&blk) && !blk.contains("टीका")) {
        return "avatarika".to_string();
    }
    if filter_key == "मूलम्" {
        return "mula".to_string();
    }
    "commentary".to_string()
}

fn effective_wrapper_group(group_title: &str) -> String {
    let grp = group_title.trim();
    if GENERIC_WRAPPERS.contains(&grp) {
        String::new()
    } else {
        grp.to_string()
    }
}

fn match_details_pattern(pattern: &str, title: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }
    match fancy_regex::Regex::new(pattern) {
        Ok(re) => match re.find(title) {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(_) => title.contains(pattern),
        },
        Err(_) => title.contains(pattern),
    }
}

#[derive(Debug, Clone)]
pub struct EditableBlock {
    pub block_id: String,
    pub role: String,
    pub filter_key: String,
    pub group_title: String,
    pub block_title: String,
    pub source_file: String,
    pub display_file: String,
    pub storage_kind: String,
    pub leaf_idx: i64,
    pub body: String,
    pub orig_sha1: String,
    pub host_files: Vec<String>,
    pub include_url: String,
}

impl EditableBlock {
    pub fn to_value(&self, file_statuses: &HashMap<String, String>, hugo_base_dir: Option<&str>) -> Value {
        let src = lexical_norm(Path::new(&self.source_file)).to_string_lossy().to_string();
        json!({
            "block_id": self.block_id,
            "role": self.role,
            "filter_key": self.filter_key,
            "group_title": self.group_title,
            "block_title": self.block_title,
            "source_file": src,
            "source_rel": vishvasa_rel_path(Some(&src), hugo_base_dir),
            "source_git_xy": file_statuses.get(&src).cloned().unwrap_or_else(|| "clean".to_string()),
            "display_file": self.display_file,
            "storage_kind": self.storage_kind,
            "leaf_idx": self.leaf_idx,
            "body": self.body,
            "orig_sha1": self.orig_sha1,
            "host_files": self.host_files,
            "host_files_rel": self.host_files.iter().map(|hf| vishvasa_rel_path(Some(hf), hugo_base_dir)).collect::<Vec<_>>(),
            "include_url": self.include_url,
        })
    }
}

#[derive(Debug, Clone)]
pub struct EditUnit {
    pub unit_id: String,
    pub display_file: String,
    pub file_title: String,
    pub section_heading: String,
    pub unit_idx: i64,
    pub vp_block: Option<EditableBlock>,
    pub other_blocks: Vec<EditableBlock>,
}

impl EditUnit {
    pub fn to_value(&self, file_statuses: &HashMap<String, String>, hugo_base_dir: Option<&str>) -> Value {
        json!({
            "unit_id": self.unit_id,
            "display_file": self.display_file,
            "display_rel": vishvasa_rel_path(Some(&self.display_file), hugo_base_dir),
            "file_title": self.file_title,
            "section_heading": self.section_heading,
            "unit_idx": self.unit_idx,
            "vp_block": self.vp_block.as_ref().map(|b| b.to_value(file_statuses, hugo_base_dir)),
            "other_blocks": self.other_blocks.iter().map(|b| b.to_value(file_statuses, hugo_base_dir)).collect::<Vec<_>>(),
        })
    }
}

fn parse_details_rs(
    txt: &str,
    skip_js_includes: bool,
    recursive: bool,
    leaves_only: bool,
    require_summary: bool,
) -> CoreResult<Vec<DetailBlock>> {
    details_common::parse_details(txt, None, skip_js_includes, recursive, leaves_only, require_summary)
        .map_err(|e| CoreError::Invalid(e.to_string()))
}

fn leaf_index_map(txt: &str) -> CoreResult<HashMap<(usize, usize), usize>> {
    let leaves = parse_details_rs(txt, true, false, true, true)?;
    Ok(leaves
        .iter()
        .enumerate()
        .map(|(idx, b)| ((b.body_start, b.close_start), idx))
        .collect())
}

fn read_text_lossy(path: &str) -> CoreResult<String> {
    let bytes = std::fs::read(path).map_err(|e| CoreError::NotFound(e.to_string()))?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

#[allow(clippy::too_many_arguments)]
fn extract_static_vp_blocks(
    tgt_fp: &str,
    display_fp: &str,
    host_files: &[String],
    details_pattern: &str,
    include_url: &str,
    cache: &mut HashMap<String, Vec<DetailBlock>>,
) -> CoreResult<Vec<EditableBlock>> {
    let txt = read_text_lossy(tgt_fp)?;
    let (_, body_after_fm) = strip_frontmatter(&txt);
    let stripped = body_after_fm.trim_matches('\n').to_string();
    if !cache.contains_key(tgt_fp) {
        let leaves = parse_details_rs(&txt, true, false, true, true)?;
        cache.insert(tgt_fp.to_string(), leaves);
    }
    let leaves = cache.get(tgt_fp).cloned().unwrap_or_default();
    let matching: Vec<(usize, &DetailBlock)> = leaves
        .iter()
        .enumerate()
        .filter(|(_, blk)| blk.title.starts_with("विश्वास-प्रस्तुतिः") && match_details_pattern(details_pattern, &blk.title))
        .collect();
    let src_norm = lexical_norm(Path::new(tgt_fp)).to_string_lossy().to_string();
    if !matching.is_empty() {
        let mut out = Vec::new();
        for (idx, blk) in matching {
            let b_txt = blk.body_raw.trim_matches('\n').to_string();
            out.push(EditableBlock {
                block_id: sha1_text(&format!("vp|{}|static_details|{}|{}", tgt_fp, idx, blk.title)),
                role: "vp".to_string(),
                filter_key: "विश्वास-प्रस्तुतिः".to_string(),
                group_title: String::new(),
                block_title: blk.title.clone(),
                source_file: src_norm.clone(),
                display_file: display_fp.to_string(),
                storage_kind: "static_details".to_string(),
                leaf_idx: idx as i64,
                orig_sha1: sha1_text(&b_txt),
                body: b_txt,
                host_files: host_files.to_vec(),
                include_url: include_url.to_string(),
            });
        }
        return Ok(out);
    }
    Ok(vec![EditableBlock {
        block_id: sha1_text(&format!("vp|{}|static_bare|0", tgt_fp)),
        role: "vp".to_string(),
        filter_key: "विश्वास-प्रस्तुतिः".to_string(),
        group_title: String::new(),
        block_title: "विश्वास-प्रस्तुतिः".to_string(),
        source_file: src_norm,
        display_file: display_fp.to_string(),
        storage_kind: "static_bare".to_string(),
        leaf_idx: 0,
        orig_sha1: sha1_text(&stripped),
        body: stripped,
        host_files: host_files.to_vec(),
        include_url: include_url.to_string(),
    }])
}

#[allow(clippy::too_many_arguments)]
fn extract_static_layer_blocks(
    tgt_fp: &str,
    display_fp: &str,
    group_title: &str,
    host_files: &[String],
    details_pattern: &str,
    include_url: &str,
    cache: &mut HashMap<String, Vec<DetailBlock>>,
) -> CoreResult<Vec<EditableBlock>> {
    let txt = read_text_lossy(tgt_fp)?;
    let (fm, body_after_fm) = strip_frontmatter(&txt);
    let stripped = body_after_fm.trim_matches('\n').to_string();
    if !cache.contains_key(tgt_fp) {
        let leaves = parse_details_rs(&txt, true, false, true, true)?;
        cache.insert(tgt_fp.to_string(), leaves);
    }
    let leaves = cache.get(tgt_fp).cloned().unwrap_or_default();
    let eff_group = effective_wrapper_group(group_title);
    let src_norm = lexical_norm(Path::new(tgt_fp)).to_string_lossy().to_string();
    if !leaves.is_empty() {
        let mut out = Vec::new();
        for (idx, blk) in leaves.iter().enumerate() {
            if !details_pattern.is_empty() && !match_details_pattern(details_pattern, &blk.title) {
                continue;
            }
            let fkey = normalize_commentary_key(&eff_group, &blk.title);
            let role = classify_block_role(group_title, &blk.title, &fkey);
            let b_txt = blk.body_raw.trim_matches('\n').to_string();
            out.push(EditableBlock {
                block_id: sha1_text(&format!("layer|{}|static_details|{}|{}", tgt_fp, idx, blk.title)),
                role,
                filter_key: fkey,
                group_title: eff_group.clone(),
                block_title: blk.title.clone(),
                source_file: src_norm.clone(),
                display_file: display_fp.to_string(),
                storage_kind: "static_details".to_string(),
                leaf_idx: idx as i64,
                orig_sha1: sha1_text(&b_txt),
                body: b_txt,
                host_files: host_files.to_vec(),
                include_url: include_url.to_string(),
            });
        }
        return Ok(out);
    }
    if stripped.is_empty() {
        return Ok(Vec::new());
    }
    let fallback_title = if !eff_group.is_empty() {
        eff_group.clone()
    } else {
        extract_file_title(&fm, tgt_fp)
    };
    let fkey = normalize_commentary_key("", &fallback_title);
    let role = classify_block_role(group_title, &fallback_title, &fkey);
    Ok(vec![EditableBlock {
        block_id: sha1_text(&format!("layer|{}|static_bare|0", tgt_fp)),
        role,
        filter_key: fkey,
        group_title: String::new(),
        block_title: fallback_title,
        source_file: src_norm,
        display_file: display_fp.to_string(),
        storage_kind: "static_bare".to_string(),
        leaf_idx: 0,
        orig_sha1: sha1_text(&stripped),
        body: stripped,
        host_files: host_files.to_vec(),
        include_url: include_url.to_string(),
    }])
}

fn is_multi_cluster_composite_target(tgt_fp: &str, url: &str) -> bool {
    if url.contains("/vishvAsa-prastutiH/") || url.contains("/sarvASh_TIkAH/") || url.contains("/mUlam/") {
        return false;
    }
    let Ok(tgt_txt) = read_text_lossy(tgt_fp) else { return false };
    if tgt_txt.contains("js_include") {
        return true;
    }
    match parse_details_rs(&tgt_txt, true, false, true, true) {
        Ok(leaves) => leaves.iter().any(|b| b.title.starts_with("विश्वास-प्रस्तुतिः")),
        Err(_) => false,
    }
}

#[derive(Clone)]
enum TimelineItem {
    Detail { pos: usize, blk: DetailBlock },
    Inc { pos: usize, blk: seeker::JsIncludeBlock, tgt: String, title_attr: String, det_pat: String },
}

impl TimelineItem {
    fn pos(&self) -> usize {
        match self {
            TimelineItem::Detail { pos, .. } => *pos,
            TimelineItem::Inc { pos, .. } => *pos,
        }
    }
}

struct UnitBuilder<'a> {
    txt: &'a str,
    norm_fp: String,
    file_title: String,
    headings: Vec<section_helper::HeadingMatch>,
    leaf_map: HashMap<(usize, usize), usize>,
    host_map: &'a HashMap<String, Vec<String>>,
    units: Vec<EditUnit>,
    cur_unit_idx: Option<usize>,
    cur_unit_has_post_tika: bool,
    pending_pre: Vec<EditableBlock>,
    pending_pre_heading: String,
    timeline: Vec<TimelineItem>,
}

impl<'a> UnitBuilder<'a> {
    fn heading_at(&self, pos: usize) -> String {
        let mut last = String::new();
        for h in &self.headings {
            if h.start <= pos {
                last = format!("{} {}", "#".repeat(h.level), h.title);
            } else {
                break;
            }
        }
        last
    }

    fn make_inline_block(&self, blk: &DetailBlock, group_title: &str) -> CoreResult<EditableBlock> {
        let eff_group = effective_wrapper_group(group_title);
        let fkey = normalize_commentary_key(&eff_group, &blk.title);
        let role = classify_block_role(group_title, &blk.title, &fkey);
        let mut l_idx = self.leaf_map.get(&(blk.body_start, blk.close_start)).copied().map(|v| v as i64).unwrap_or(-1);
        if l_idx < 0 {
            let all_det = parse_details_rs(self.txt, true, true, false, true)?;
            for (di, d) in all_det.iter().enumerate() {
                if d.body_start == blk.body_start && d.close_start == blk.close_start {
                    l_idx = di as i64;
                    break;
                }
            }
        }
        let b_txt = blk.body_raw.trim_matches('\n').to_string();
        Ok(EditableBlock {
            block_id: sha1_text(&format!("inline|{}|{}|{}|{}", self.norm_fp, blk.body_start, blk.close_start, blk.title)),
            role,
            filter_key: fkey,
            group_title: eff_group,
            block_title: blk.title.clone(),
            source_file: self.norm_fp.clone(),
            display_file: self.norm_fp.clone(),
            storage_kind: "inline_details".to_string(),
            leaf_idx: l_idx.max(0),
            orig_sha1: sha1_text(&b_txt),
            body: b_txt,
            host_files: self.host_map.get(&self.norm_fp).cloned().unwrap_or_default(),
            include_url: String::new(),
        })
    }

    fn is_timeline_vp_or_avatarika(&self, t_idx: i64) -> bool {
        if t_idx < 0 || t_idx as usize >= self.timeline.len() {
            return false;
        }
        match &self.timeline[t_idx as usize] {
            TimelineItem::Detail { blk, .. } => {
                let t = blk.title.trim();
                t.starts_with("विश्वास-प्रस्तुतिः") || t == "सर्वा अवतारिकाः" || classify_block_role("", t, "") == "avatarika"
            }
            TimelineItem::Inc { blk, title_attr, .. } => {
                let u = blk.url.trim();
                u.contains("/vishvAsa-prastutiH/") || title_attr.starts_with("विश्वास-प्रस्तुतिः") || title_attr == "सर्वा अवतारिकाः"
            }
        }
    }

    fn close_on_heading_change(&mut self, start_pos: usize) -> String {
        let h_now = self.heading_at(start_pos);
        if let Some(idx) = self.cur_unit_idx {
            if !h_now.is_empty() && h_now != self.units[idx].section_heading {
                self.cur_unit_idx = None;
                self.cur_unit_has_post_tika = false;
            }
        }
        if !self.pending_pre.is_empty()
            && !h_now.is_empty()
            && !self.pending_pre_heading.is_empty()
            && h_now != self.pending_pre_heading
        {
            let u_idx = self.units.len() as i64;
            let first_id = self.pending_pre[0].block_id.clone();
            let blocks = std::mem::take(&mut self.pending_pre);
            let heading = std::mem::take(&mut self.pending_pre_heading);
            self.units.push(EditUnit {
                unit_id: sha1_text(&format!("unit|{}|{}|standalone|{}", self.norm_fp, u_idx, first_id)),
                display_file: self.norm_fp.clone(),
                file_title: self.file_title.clone(),
                section_heading: heading,
                unit_idx: u_idx,
                vp_block: None,
                other_blocks: blocks,
            });
        }
        h_now
    }

    fn attach_layer_group(&mut self, blocks: Vec<EditableBlock>, start_pos: usize, is_avatarika_group: bool, t_idx: i64) {
        if blocks.is_empty() {
            return;
        }
        let h_now = self.close_on_heading_change(start_pos);
        if is_avatarika_group {
            let next_starts_unit = self.is_timeline_vp_or_avatarika(t_idx + 1);
            if self.cur_unit_idx.is_none() || self.cur_unit_has_post_tika || next_starts_unit {
                self.cur_unit_idx = None;
                self.cur_unit_has_post_tika = false;
                self.pending_pre.extend(blocks);
                if !h_now.is_empty() {
                    self.pending_pre_heading = h_now;
                }
                return;
            }
            let idx = self.cur_unit_idx.unwrap();
            self.units[idx].other_blocks.extend(blocks);
            return;
        }
        if let Some(idx) = self.cur_unit_idx {
            self.units[idx].other_blocks.extend(blocks);
            self.cur_unit_has_post_tika = true;
            return;
        }
        let u_idx = self.units.len() as i64;
        let mut attached = std::mem::take(&mut self.pending_pre);
        self.pending_pre_heading = String::new();
        attached.extend(blocks);
        let first_id = attached[0].block_id.clone();
        self.units.push(EditUnit {
            unit_id: sha1_text(&format!("unit|{}|{}|standalone|{}", self.norm_fp, u_idx, first_id)),
            display_file: self.norm_fp.clone(),
            file_title: self.file_title.clone(),
            section_heading: h_now,
            unit_idx: u_idx,
            vp_block: None,
            other_blocks: attached,
        });
        self.cur_unit_idx = Some(self.units.len() - 1);
        self.cur_unit_has_post_tika = true;
    }

    fn push_vp_block(&mut self, vp_eb: EditableBlock, start_pos: usize) {
        let h_now = self.close_on_heading_change(start_pos);
        let u_idx = self.units.len() as i64;
        let pre_attached = std::mem::take(&mut self.pending_pre);
        self.pending_pre_heading = String::new();
        let unit_id = sha1_text(&format!("unit|{}|{}|{}", self.norm_fp, u_idx, vp_eb.block_id));
        self.units.push(EditUnit {
            unit_id,
            display_file: self.norm_fp.clone(),
            file_title: self.file_title.clone(),
            section_heading: h_now,
            unit_idx: u_idx,
            vp_block: Some(vp_eb),
            other_blocks: pre_attached,
        });
        self.cur_unit_idx = Some(self.units.len() - 1);
        self.cur_unit_has_post_tika = false;
    }
}

fn extract_units_from_file(
    fp: &str,
    hugo_base_dir: &str,
    host_map: &HashMap<String, Vec<String>>,
    static_leaf_cache: &mut HashMap<String, Vec<DetailBlock>>,
    composite_targets_out: &mut Vec<String>,
) -> CoreResult<Vec<EditUnit>> {
    let txt = read_text_lossy(fp)?;
    let norm_fp = lexical_norm(Path::new(fp)).to_string_lossy().to_string();
    let (fm, _) = strip_frontmatter(&txt);
    let file_title = extract_file_title(&fm, fp);
    let all_headings = section_helper::find_headings(&txt, 1, 4, false, true, true, true, true)
        .map_err(|e| CoreError::Invalid(e.to_string()))?;

    let mut resolved_cache: HashMap<String, Option<String>> = HashMap::new();
    let all_inc = seeker::parse_js_includes(&txt, true, None, None, true, true)
        .map_err(|e| CoreError::Invalid(e.to_string()))?;
    let mut comp_spans: Vec<(usize, usize)> = Vec::new();
    let mut cand_layer_incs: Vec<(seeker::JsIncludeBlock, String, String, String)> = Vec::new();
    for inc_blk in all_inc {
        let u = inc_blk.url.trim().to_string();
        if !resolved_cache.contains_key(&u) {
            let r = seeker::resolve_include_file_path(&u, hugo_base_dir, Some(fp));
            resolved_cache.insert(u.clone(), r);
        }
        let Some(tgt) = resolved_cache.get(&u).cloned().flatten() else { continue };
        if !Path::new(&tgt).is_file() {
            continue;
        }
        let norm_tgt = lexical_norm(Path::new(&tgt)).to_string_lossy().to_string();
        if norm_tgt == norm_fp {
            continue;
        }
        if is_multi_cluster_composite_target(&norm_tgt, &u) {
            comp_spans.push((inc_blk.start, inc_blk.end));
            if !composite_targets_out.contains(&norm_tgt) {
                composite_targets_out.push(norm_tgt);
            }
            continue;
        }
        let title_attr = seeker::get_tag_attr_from_tag(&inc_blk.open_tag, "title").unwrap_or_default().trim().to_string();
        let det_pat = seeker::get_tag_attr_from_tag(&inc_blk.open_tag, "detailsPattern").unwrap_or_default().trim().to_string();
        cand_layer_incs.push((inc_blk, norm_tgt, title_attr, det_pat));
    }
    let resolved_incs: Vec<(seeker::JsIncludeBlock, String, String, String)> = cand_layer_incs
        .into_iter()
        .filter(|(blk, _, _, _)| !comp_spans.iter().any(|(cs, ce)| *cs <= blk.start && blk.end <= *ce))
        .collect();
    let leaf_map = leaf_index_map(&txt)?;
    let top_details = parse_details_rs(&txt, true, false, false, true)?;

    let mut timeline: Vec<TimelineItem> = Vec::new();
    for blk in &top_details {
        if comp_spans.iter().any(|(cs, ce)| *cs <= blk.start && blk.end <= *ce) {
            continue;
        }
        timeline.push(TimelineItem::Detail { pos: blk.start, blk: blk.clone() });
    }
    for (blk, tgt, title_attr, det_pat) in resolved_incs {
        timeline.push(TimelineItem::Inc { pos: blk.start, blk, tgt, title_attr, det_pat });
    }
    timeline.sort_by_key(|t| t.pos());

    let mut builder = UnitBuilder {
        txt: &txt,
        norm_fp: norm_fp.clone(),
        file_title: file_title.clone(),
        headings: all_headings,
        leaf_map,
        host_map,
        units: Vec::new(),
        cur_unit_idx: None,
        cur_unit_has_post_tika: false,
        pending_pre: Vec::new(),
        pending_pre_heading: String::new(),
        timeline,
    };

    for t_idx in 0..builder.timeline.len() {
        let (pos, kind_is_detail) = {
            let item = &builder.timeline[t_idx];
            (item.pos(), matches!(item, TimelineItem::Detail { .. }))
        };
        if kind_is_detail {
            let blk = match &builder.timeline[t_idx] {
                TimelineItem::Detail { blk, .. } => blk.clone(),
                _ => unreachable!(),
            };
            if blk.title.starts_with("विश्वास-प्रस्तुतिः") {
                if blk.has_children {
                    let children = parse_details_rs(&blk.body_raw, true, false, false, true)?;
                    for ch in children {
                        let mut adj = ch.clone();
                        adj.body_start += blk.body_start;
                        adj.close_start += blk.body_start;
                        let eb = builder.make_inline_block(&adj, "")?;
                        if eb.role == "vp" {
                            builder.push_vp_block(eb, pos);
                        } else {
                            let is_av = eb.role == "avatarika";
                            builder.attach_layer_group(vec![eb], pos, is_av, t_idx as i64);
                        }
                    }
                } else {
                    let eb = builder.make_inline_block(&blk, "")?;
                    builder.push_vp_block(eb, pos);
                }
            } else if blk.has_children || GENERIC_WRAPPERS.contains(&blk.title.as_str()) {
                let children = parse_details_rs(&blk.body_raw, true, false, false, true)?;
                if !children.is_empty() {
                    let mut group_ebs = Vec::new();
                    for ch in &children {
                        let mut adj = ch.clone();
                        adj.body_start += blk.body_start;
                        adj.close_start += blk.body_start;
                        group_ebs.push(builder.make_inline_block(&adj, &blk.title.clone())?);
                    }
                    let is_av = blk.title == "सर्वा अवतारिकाः" || group_ebs.iter().all(|eb| eb.role == "avatarika");
                    builder.attach_layer_group(group_ebs, pos, is_av, t_idx as i64);
                } else {
                    let eb = builder.make_inline_block(&blk, "")?;
                    let is_av = eb.role == "avatarika";
                    builder.attach_layer_group(vec![eb], pos, is_av, t_idx as i64);
                }
            } else {
                let eb = builder.make_inline_block(&blk, "")?;
                let is_av = eb.role == "avatarika";
                builder.attach_layer_group(vec![eb], pos, is_av, t_idx as i64);
            }
        } else {
            let (inc_blk, tgt_fp, title_attr, det_pat) = match &builder.timeline[t_idx] {
                TimelineItem::Inc { blk, tgt, title_attr, det_pat, .. } => (blk.clone(), tgt.clone(), title_attr.clone(), det_pat.clone()),
                _ => unreachable!(),
            };
            let mut hosts: Vec<String> = vec![norm_fp.clone()];
            if let Some(hs) = host_map.get(&tgt_fp) {
                for h in hs {
                    if !hosts.contains(h) {
                        hosts.push(h.clone());
                    }
                }
            }
            let u_url = inc_blk.url.trim().to_string();
            if u_url.contains("/vishvAsa-prastutiH/") || title_attr.starts_with("विश्वास-प्रस्तुतिः") {
                let vp_list = extract_static_vp_blocks(&tgt_fp, &norm_fp, &hosts, &det_pat, &u_url, static_leaf_cache)?;
                for vp_eb in vp_list {
                    builder.push_vp_block(vp_eb, pos);
                }
            } else {
                let layer_list = extract_static_layer_blocks(&tgt_fp, &norm_fp, &title_attr, &hosts, &det_pat, &u_url, static_leaf_cache)?;
                let is_av = title_attr == "सर्वा अवतारिकाः"
                    || (!layer_list.is_empty() && layer_list.iter().all(|eb| eb.role == "avatarika"));
                builder.attach_layer_group(layer_list, pos, is_av, t_idx as i64);
            }
        }
    }

    if !builder.pending_pre.is_empty() {
        let heading_differs = !builder.pending_pre_heading.is_empty()
            && builder
                .units
                .last()
                .map(|u| u.section_heading != builder.pending_pre_heading)
                .unwrap_or(false);
        if builder.units.is_empty() || heading_differs {
            let u_idx = builder.units.len() as i64;
            let heading = if !builder.pending_pre_heading.is_empty() {
                builder.pending_pre_heading.clone()
            } else {
                builder.heading_at(0)
            };
            builder.units.push(EditUnit {
                unit_id: sha1_text(&format!("unit|{}|{}|orphan", builder.norm_fp, u_idx)),
                display_file: builder.norm_fp.clone(),
                file_title: builder.file_title.clone(),
                section_heading: heading,
                unit_idx: u_idx,
                vp_block: None,
                other_blocks: std::mem::take(&mut builder.pending_pre),
            });
        } else {
            let blocks = std::mem::take(&mut builder.pending_pre);
            let last = builder.units.len() - 1;
            builder.units[last].other_blocks.extend(blocks);
        }
    }

    Ok(builder.units)
}

fn collect_md_files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            let p = entry.path();
            let ft = match entry.file_type() {
                Ok(f) => f,
                Err(_) => continue,
            };
            if ft.is_dir() && !ft.is_symlink() {
                walk(&p, out);
            } else if ft.is_file() && p.extension().map(|e| e == "md").unwrap_or(false) {
                out.push(p.to_string_lossy().to_string());
            }
        }
    }
    walk(root, &mut out);
    out.sort();
    out
}

fn build_host_map(scan_files: &[String], hugo_base_dir: &str) -> HashMap<String, Vec<String>> {
    let mut roots: Vec<String> = Vec::new();
    for sf in scan_files {
        let parent = Path::new(sf).parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let abs_parent = lexical_norm(&parent);
        let mut norm_parts: Vec<String> = abs_parent.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
        if let Some(st_idx) = norm_parts.iter().position(|p| p == "static") {
            for layer in ["vishvAsa-prastutiH", "sarvASh_TIkAH", "mUlam", "sarva-prastutiH"] {
                if let Some(lpos) = norm_parts[st_idx..].iter().position(|p| p == layer) {
                    norm_parts.truncate(st_idx + lpos);
                    break;
                }
            }
            let mut c_parts = norm_parts.clone();
            c_parts[st_idx] = "content".to_string();
            let cand = format!("/{}", c_parts.iter().filter(|p| !p.is_empty()).map(|p| p.as_str()).collect::<Vec<_>>().join("/"));
            if Path::new(&cand).is_dir() && !roots.contains(&cand) {
                roots.push(cand);
            }
        }
    }
    let mut host_map: HashMap<String, Vec<String>> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut res_cache: HashMap<String, Option<String>> = HashMap::new();
    fn scan_host(
        hfp: &str,
        hugo_base_dir: &str,
        host_map: &mut HashMap<String, Vec<String>>,
        seen: &mut HashSet<String>,
        res_cache: &mut HashMap<String, Option<String>>,
    ) {
        let nh = lexical_norm(Path::new(hfp)).to_string_lossy().to_string();
        if seen.contains(&nh) || !Path::new(&nh).is_file() {
            return;
        }
        seen.insert(nh.clone());
        let Ok(txt) = read_text_lossy(&nh) else { return };
        if !txt.contains("js_include") {
            return;
        }
        let Ok(blocks) = seeker::parse_js_includes(&txt, true, None, None, true, true) else { return };
        for blk in blocks {
            let u = blk.url.trim().to_string();
            if !res_cache.contains_key(&u) {
                let t = seeker::resolve_include_file_path(&u, hugo_base_dir, Some(&nh));
                let v = t.filter(|t| Path::new(t).is_file()).map(|t| lexical_norm(Path::new(&t)).to_string_lossy().to_string());
                res_cache.insert(u.clone(), v);
            }
            if let Some(tgt) = res_cache.get(&u).cloned().flatten() {
                if tgt != nh {
                    let lst = host_map.entry(tgt).or_default();
                    if !lst.contains(&nh) {
                        lst.push(nh.clone());
                    }
                }
            }
        }
    }
    for sf in scan_files {
        scan_host(sf, hugo_base_dir, &mut host_map, &mut seen, &mut res_cache);
    }
    for root in &roots {
        for hfp in collect_md_files(Path::new(root)) {
            let base = Path::new(&hfp).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if base != "_index.md" && base != "file_list.md" {
                scan_host(&hfp, hugo_base_dir, &mut host_map, &mut seen, &mut res_cache);
            }
        }
    }
    host_map
}

#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub key: String,
    pub role: String,
    pub block_count: i64,
    pub unit_count: i64,
    pub order: usize,
}

impl CatalogEntry {
    pub fn to_value(&self) -> Value {
        json!({
            "key": self.key,
            "role": self.role,
            "block_count": self.block_count,
            "unit_count": self.unit_count,
            "order": self.order,
        })
    }
}

fn choose_default_commentaries(catalog: &[CatalogEntry]) -> Vec<String> {
    for role in ["commentary", "avatarika", "mula"] {
        for entry in catalog {
            if entry.role == role {
                return vec![entry.key.clone()];
            }
        }
    }
    catalog.first().map(|e| vec![e.key.clone()]).unwrap_or_default()
}

#[derive(Debug, Clone)]
pub struct ScanData {
    pub target_path: String,
    pub scan_dir: String,
    pub is_file: bool,
    pub hugo_base_dir: String,
    pub units: Vec<EditUnit>,
    pub catalog: Vec<CatalogEntry>,
    pub default_commentaries: Vec<String>,
    pub file_summaries: Vec<Value>,
    pub file_statuses: HashMap<String, String>,
    pub dirty_files: Vec<String>,
}

pub fn scan_target(target_path: &str) -> CoreResult<ScanData> {
    let abs_target = lexical_norm(&helpers::expand_user_path(target_path));
    if !abs_target.exists() {
        return Err(CoreError::NotFound(format!("Path not found: {}", target_path)));
    }
    let hugo_base = infer_hugo_base_dir(&abs_target.to_string_lossy());
    let is_file = abs_target.is_file();
    let scan_dir = if is_file {
        abs_target.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()
    } else {
        abs_target.to_string_lossy().to_string()
    };
    let mut initial_files: Vec<String> = if is_file {
        vec![abs_target.to_string_lossy().to_string()]
    } else {
        collect_md_files(&abs_target)
            .into_iter()
            .filter(|fp| {
                let base = Path::new(fp).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                base != "_index.md" && base != "file_list.md"
            })
            .collect()
    };
    if !is_file && initial_files.is_empty() {
        let idx_md = abs_target.join("_index.md");
        if idx_md.is_file() {
            initial_files = vec![idx_md.to_string_lossy().to_string()];
        }
    }

    let host_map = build_host_map(&initial_files, &hugo_base);
    let mut static_leaf_cache: HashMap<String, Vec<DetailBlock>> = HashMap::new();
    let mut units: Vec<EditUnit> = Vec::new();
    let mut pending: Vec<String> = initial_files.clone();
    let mut visited: HashSet<String> = HashSet::new();
    let mut unit_offset_global: i64 = 0;
    let mut idx = 0usize;
    while idx < pending.len() {
        let fp = pending[idx].clone();
        idx += 1;
        let norm_fp = lexical_norm(Path::new(&fp)).to_string_lossy().to_string();
        if visited.contains(&norm_fp) || !Path::new(&norm_fp).is_file() {
            continue;
        }
        visited.insert(norm_fp.clone());
        if !is_file {
            let base = Path::new(&norm_fp).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if base == "_index.md" || base == "file_list.md" {
                continue;
            }
        }
        let mut comp_tgts: Vec<String> = Vec::new();
        let file_units = extract_units_from_file(&norm_fp, &hugo_base, &host_map, &mut static_leaf_cache, &mut comp_tgts)?;
        for tgt in &comp_tgts {
            if !visited.contains(tgt) {
                let base = Path::new(tgt).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if base != "_index.md" && base != "file_list.md" {
                    pending.push(tgt.clone());
                }
            }
        }
        for mut u in file_units {
            u.unit_idx = unit_offset_global;
            unit_offset_global += 1;
            units.push(u);
        }
    }

    let role_rank = |role: &str| -> i64 {
        match role {
            "commentary" => 0,
            "avatarika" => 1,
            "mula" => 2,
            "padapatha" => 3,
            _ => 9,
        }
    };
    let mut cat_counts: HashMap<String, CatalogEntry> = HashMap::new();
    let mut cat_order: Vec<String> = Vec::new();
    for u in &units {
        let mut seen_in_unit: HashSet<String> = HashSet::new();
        for b in &u.other_blocks {
            if !cat_counts.contains_key(&b.filter_key) {
                cat_order.push(b.filter_key.clone());
            }
            let ent = cat_counts.entry(b.filter_key.clone()).or_insert_with(|| CatalogEntry {
                key: b.filter_key.clone(),
                role: b.role.clone(),
                block_count: 0,
                unit_count: 0,
                order: cat_order.len(),
            });
            ent.block_count += 1;
            if seen_in_unit.insert(b.filter_key.clone()) {
                ent.unit_count += 1;
            }
        }
    }
    let mut catalog: Vec<CatalogEntry> = cat_counts.into_values().collect();
    catalog.sort_by(|a, b| {
        let ra = role_rank(&a.role);
        let rb = role_rank(&b.role);
        if ra != rb {
            return ra.cmp(&rb);
        }
        let ka = if a.role == "commentary" { -a.unit_count } else { a.order as i64 };
        let kb = if b.role == "commentary" { -b.unit_count } else { b.order as i64 };
        ka.cmp(&kb).then(a.order.cmp(&b.order))
    });

    let mut git_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut repo_roots: HashSet<String> = HashSet::new();
    if let Some(tr) = find_git_root(&abs_target.to_string_lossy(), &mut git_cache) {
        repo_roots.insert(tr);
    }
    let mut all_ref_files: HashSet<String> = HashSet::new();
    for u in &units {
        all_ref_files.insert(lexical_norm(Path::new(&u.display_file)).to_string_lossy().to_string());
        for b in std::iter::once(u.vp_block.as_ref()).chain(u.other_blocks.iter().map(Some)).flatten() {
            all_ref_files.insert(lexical_norm(Path::new(&b.source_file)).to_string_lossy().to_string());
            for hf in &b.host_files {
                all_ref_files.insert(lexical_norm(Path::new(hf)).to_string_lossy().to_string());
            }
        }
    }
    for rf in &all_ref_files {
        if let Some(rr) = find_git_root(rf, &mut git_cache) {
            repo_roots.insert(rr);
        }
    }
    let mut file_statuses: HashMap<String, String> = HashMap::new();
    let mut sorted_roots: Vec<String> = repo_roots.into_iter().collect();
    sorted_roots.sort();
    for rr in &sorted_roots {
        let (smap, _) = get_git_status_map(rr);
        file_statuses.extend(smap);
    }
    let abs_target_s = abs_target.to_string_lossy().to_string();
    let scope_prefix = format!("{}/", abs_target_s.trim_end_matches('/'));
    let mut dirty_in_scope: Vec<String> = file_statuses
        .iter()
        .filter(|(p, xy)| *xy != "clean" && (**p == abs_target_s || p.starts_with(&scope_prefix) || all_ref_files.contains(*p)))
        .map(|(p, _)| p.clone())
        .collect();
    dirty_in_scope.sort();

    let mut by_disp: Vec<(String, Vec<usize>)> = Vec::new();
    for (ui, u) in units.iter().enumerate() {
        if let Some(entry) = by_disp.iter_mut().find(|(df, _)| *df == u.display_file) {
            entry.1.push(ui);
        } else {
            by_disp.push((u.display_file.clone(), vec![ui]));
        }
    }
    let mut file_summaries: Vec<Value> = Vec::new();
    for (df, unit_idxs) in &by_disp {
        let mut dirty_cnt = 0i64;
        for &ui in unit_idxs {
            let u = &units[ui];
            let mut blocks: Vec<&EditableBlock> = Vec::new();
            if let Some(vp) = &u.vp_block {
                blocks.push(vp);
            }
            blocks.extend(u.other_blocks.iter());
            if blocks.iter().any(|b| file_statuses.get(&lexical_norm(Path::new(&b.source_file)).to_string_lossy().to_string()).map(|xy| xy != "clean").unwrap_or(false)) {
                dirty_cnt += 1;
            }
        }
        file_summaries.push(json!({
            "file_path": df,
            "rel_path": vishvasa_rel_path(Some(df), Some(&hugo_base)),
            "file_title": units[unit_idxs[0]].file_title,
            "unit_count": unit_idxs.len(),
            "dirty_units": dirty_cnt,
            "git_xy": file_statuses.get(&lexical_norm(Path::new(df)).to_string_lossy().to_string()).cloned().unwrap_or_else(|| "clean".to_string()),
        }));
    }

    Ok(ScanData {
        target_path: abs_target_s,
        scan_dir,
        is_file,
        hugo_base_dir: hugo_base,
        units,
        catalog: catalog.clone(),
        default_commentaries: choose_default_commentaries(&catalog),
        file_summaries,
        file_statuses,
        dirty_files: dirty_in_scope,
    })
}

fn find_matching_detail_block(txt: &str, block: &EditableBlock) -> CoreResult<Option<DetailBlock>> {
    let leaves = parse_details_rs(txt, true, false, true, true)?;
    if block.leaf_idx >= 0 && (block.leaf_idx as usize) < leaves.len() && leaves[block.leaf_idx as usize].title == block.block_title {
        return Ok(Some(leaves[block.leaf_idx as usize].clone()));
    }
    let all_det = parse_details_rs(txt, true, true, false, true)?;
    if block.leaf_idx >= 0 && (block.leaf_idx as usize) < all_det.len() && all_det[block.leaf_idx as usize].title == block.block_title {
        return Ok(Some(all_det[block.leaf_idx as usize].clone()));
    }
    let mut same_title: Vec<&DetailBlock> = leaves.iter().filter(|b| b.title == block.block_title).collect();
    if same_title.is_empty() {
        same_title = all_det.iter().filter(|b| b.title == block.block_title).collect();
    }
    for cand in &same_title {
        if sha1_text(cand.body_raw.trim_matches('\n')) == block.orig_sha1 {
            return Ok(Some((*cand).clone()));
        }
    }
    if same_title.len() == 1 {
        return Ok(Some(same_title[0].clone()));
    }
    Ok(None)
}

fn char_slice(chars: &[char], start: usize, end: usize) -> String {
    chars[start.min(chars.len())..end.min(chars.len())].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(repo: &Path, args: &[&str]) {
        let out = Command::new("git").args(args).current_dir(repo).output().unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    }

    fn write_fixture() -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("edit_core_rust_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("vedAH_yajuH");
        let folder = repo.join("content/vaikhAnasaH/sarva-prastutiH/07");
        std::fs::create_dir_all(&folder).unwrap();
        let f1 = folder.join("01.md");
        let text = "+++\ntitle = \"०१\"\n+++\n\n## 1.1 विष्णु\n\n<details open><summary>विश्वास-प्रस्तुतिः - ०१ (4/13 व्यत्यस्त-स्वराः)</summary>\n\nॐ वि᳓ष्णुः  \nपरमः᳓ पुराणः᳓ ॥\n</details>\n\n<details><summary>सर्वाष् टीकाः</summary>\n\n<details><summary>मूलम्</summary>\n\nॐ विष्णुः परमः ॥\n</details>\n\n<details><summary>मूलम् - १९४५ (भास्करीयम्)</summary>\n\nविष्णुस्सर्वेषाम् ॥\n</details>\n\n<details><summary>पद-पाठः (यान्त्रिकः - 4/13 व्यत्यस्त-स्वराः)</summary>\n\n- वि᳓ष्णुः\n</details>\n\n<details><summary>श्रीनिवास-यज्वा</summary>\n\nव्याप्नोतीति विष्णुः  \nसर्वव्यापकः [[??]] ॥\n</details>\n</details>\n\n## 1.2 पुरुषः\n\n<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nपु᳓रुषः शा᳓श्वतः ॥\n</details>\n\n<details><summary>सर्वाष् टीकाः</summary>\n\n<details><summary>मूलम्</summary>\n\nपुरुषः शाश्वतः ॥\n</details>\n</details>\n";
        std::fs::write(&f1, text).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "initial"]);
        (folder, f1)
    }

    #[test]
    fn inline_sarva_prastuti_scan_and_surgical_save() {
        let (folder, f1) = write_fixture();
        let data = scan_target(&folder.to_string_lossy()).expect("scan");
        assert_eq!(data.units.len(), 2);
        assert_eq!(data.default_commentaries, vec!["श्रीनिवास-यज्वा".to_string()]);
        let cat_roles: HashMap<String, String> = data.catalog.iter().map(|c| (c.key.clone(), c.role.clone())).collect();
        assert_eq!(cat_roles.get("श्रीनिवास-यज्वा").map(|s| s.as_str()), Some("commentary"));
        assert_eq!(cat_roles.get("मूलम्").map(|s| s.as_str()), Some("mula"));
        assert_eq!(cat_roles.get("मूलम् - १९४५ (भास्करीयम्)").map(|s| s.as_str()), Some("mula"));
        assert_eq!(cat_roles.get("पद-पाठः (यान्त्रिकः)").map(|s| s.as_str()), Some("padapatha"));

        // Save VP block.
        let mut vp = data.units[0].vp_block.clone().expect("vp block");
        assert_eq!(vp.role, "vp");
        let res = save_block(&mut vp, "ॐ वि᳓ष्णुः  \nपरमः᳓ पुराणः᳓ स᳓दा ॥", &mut [], true, None, Some(&folder.to_string_lossy()), false).unwrap();
        assert_eq!(res.get("saved").and_then(|v| v.as_bool()), Some(true));

        // Save commentary block.
        let mut comm = data.units[0]
            .other_blocks
            .iter()
            .find(|b| b.filter_key == "श्रीनिवास-यज्वा")
            .cloned()
            .expect("commentary block");
        let res_c = save_block(&mut comm, "व्याप्नोतीति विष्णुः  \nसर्वव्यापकः सर्वेश्वरः ॥", &mut [], true, None, Some(&folder.to_string_lossy()), false).unwrap();
        assert_eq!(res_c.get("saved").and_then(|v| v.as_bool()), Some(true));

        let after = std::fs::read_to_string(&f1).unwrap();
        assert!(after.contains("ॐ वि᳓ष्णुः  \nपरमः᳓ पुराणः᳓ स᳓दा ॥"));
        assert!(after.contains("सर्वव्यापकः सर्वेश्वरः ॥"));
        assert!(after.contains("विष्णुस्सर्वेषाम् ॥"));
        assert!(after.contains("- वि᳓ष्णुः"));
        assert!(after.contains("पु᳓रुषः शा᳓श्वतः ॥"));

        // Unbalanced tags rejected.
        let bad = save_block(&mut comm, "<details><summary>broken</summary>unclosed", &mut [], true, None, Some(&folder.to_string_lossy()), false);
        assert!(matches!(bad, Err(CoreError::Invalid(_))), "expected Invalid, got {:?}", bad);

        // External change -> conflict on next save with stale orig_sha1.
        let tampered = after.replace("सर्वेश्वरः", "ईश्वरः");
        std::fs::write(&f1, tampered).unwrap();
        let conflict = save_block(&mut comm, "another edit", &mut [], true, None, Some(&folder.to_string_lossy()), false);
        assert!(matches!(conflict, Err(CoreError::Conflict(_))), "expected Conflict, got {:?}", conflict);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn save_block(
    block: &mut EditableBlock,
    new_body: &str,
    sibling_blocks: &mut [EditableBlock],
    sync_prefills: bool,
    hugo_base_dir: Option<&str>,
    scan_dir: Option<&str>,
    force: bool,
) -> CoreResult<Value> {
    let fp = lexical_norm(Path::new(&block.source_file)).to_string_lossy().to_string();
    if fp.is_empty() || !Path::new(&fp).is_file() {
        return Err(CoreError::NotFound(format!("Source file not found: {}", fp)));
    }
    let hbase = hugo_base_dir.map(|s| s.to_string()).unwrap_or_else(|| infer_hugo_base_dir(&fp));
    let clean_body = new_body.replace("\r\n", "\n").trim_matches('\n').to_string();
    let orig_txt = std::fs::read_to_string(&fp).map_err(|e| CoreError::Invalid(e.to_string()))?;
    let orig_chars: Vec<char> = orig_txt.chars().collect();

    let new_txt: String;
    let cur_stripped: String;
    let cur_sha: String;
    if block.storage_kind == "static_bare" {
        let (fm, cur_body_raw) = strip_frontmatter(&orig_txt);
        cur_stripped = cur_body_raw.trim_matches('\n').to_string();
        cur_sha = sha1_text(&cur_stripped);
        if !force && cur_sha != block.orig_sha1 && cur_stripped != clean_body {
            return Err(CoreError::Conflict(format!("{} changed on disk since last scan — rescan before saving.", fp)));
        }
        if cur_stripped == clean_body {
            return Ok(json!({
                "saved": false,
                "source_file": fp,
                "refreshed_hosts": [],
                "affected_files": [],
                "body": cur_stripped,
                "orig_sha1": cur_sha,
            }));
        }
        let mut lead_nl = if !fm.is_empty() && !fm.ends_with("\n\n") && cur_body_raw.starts_with('\n') {
            "\n".to_string()
        } else {
            String::new()
        };
        if !fm.is_empty() && !fm.ends_with('\n') {
            lead_nl = format!("\n{}", lead_nl);
        }
        new_txt = if clean_body.is_empty() {
            fm.clone()
        } else {
            format!("{}{}{}\n", fm, lead_nl, clean_body)
        };
    } else {
        let Some(target_blk) = find_matching_detail_block(&orig_txt, block)? else {
            return Err(CoreError::Conflict(format!(
                "Could not locate <details><summary>{}</summary> in {} — rescan before saving.",
                block.block_title, fp
            )));
        };
        cur_stripped = target_blk.body_raw.trim_matches('\n').to_string();
        cur_sha = sha1_text(&cur_stripped);
        if !force && cur_sha != block.orig_sha1 && cur_stripped != clean_body {
            return Err(CoreError::Conflict(format!(
                "Block '{}' in {} changed on disk since last scan.",
                block.block_title, fp
            )));
        }
        if cur_stripped == clean_body {
            return Ok(json!({
                "saved": false,
                "source_file": fp,
                "refreshed_hosts": [],
                "affected_files": [],
                "body": cur_stripped,
                "orig_sha1": cur_sha,
            }));
        }
        let lead_count = target_blk.body_raw.chars().take_while(|c| *c == '\n').count();
        let lead_ws = if lead_count > 0 {
            "\n".repeat(lead_count)
        } else {
            "\n\n".to_string()
        };
        let inner = if clean_body.is_empty() {
            "\n".to_string()
        } else {
            format!("{}{}\n", lead_ws, clean_body)
        };
        let new_blk_raw = format!(
            "{}{}{}",
            char_slice(&orig_chars, target_blk.start, target_blk.body_start),
            inner,
            char_slice(&orig_chars, target_blk.close_start, target_blk.end)
        );
        new_txt = format!(
            "{}{}{}",
            char_slice(&orig_chars, 0, target_blk.start),
            new_blk_raw,
            char_slice(&orig_chars, target_blk.end, orig_chars.len())
        );
    }

    if !seeker::has_balanced_tags(&new_txt, false, true) {
        return Err(CoreError::Invalid(format!("Edited block would unbalance <details>/<div> tags in {}", fp)));
    }
    if details_common::count_details_tags(&new_txt, false) != details_common::count_details_tags(&orig_txt, false) {
        return Err(CoreError::Invalid(format!("Edited block changed <details> nesting balance in {}", fp)));
    }

    std::fs::write(&fp, &new_txt).map_err(|e| CoreError::Invalid(e.to_string()))?;
    let new_sha = sha1_text(&clean_body);
    block.body = clean_body.clone();
    block.orig_sha1 = new_sha.clone();
    for sib in sibling_blocks.iter_mut() {
        if lexical_norm(Path::new(&sib.source_file)).to_string_lossy() == fp
            && sib.storage_kind == block.storage_kind
            && sib.leaf_idx == block.leaf_idx
            && sib.block_title == block.block_title
        {
            sib.body = clean_body.clone();
            sib.orig_sha1 = new_sha.clone();
        }
    }

    let mut refreshed_hosts: Vec<String> = Vec::new();
    if sync_prefills {
        let mut sync_roots: Vec<String> = Vec::new();
        let mut candidates: Vec<String> = Vec::new();
        if let Some(sd) = scan_dir {
            candidates.push(sd.to_string());
        }
        if let Some(parent) = Path::new(&fp).parent() {
            candidates.push(parent.to_string_lossy().to_string());
        }
        for h in &block.host_files {
            if let Some(parent) = Path::new(h).parent() {
                candidates.push(parent.to_string_lossy().to_string());
            }
        }
        for r in candidates {
            if !r.is_empty() && Path::new(&r).is_dir() && !sync_roots.contains(&r) {
                sync_roots.push(r);
            }
        }
        if (fp.contains("/static/") || !block.host_files.is_empty()) && !sync_roots.is_empty() {
            let refreshed = transformer::surgical_prefill_transitive(
                &sync_roots,
                &[fp.clone()],
                &hbase,
                &[],
                true,
                true,
                true,
                6,
                false,
            )
            .map_err(|e| CoreError::Invalid(e.to_string()))?;
            refreshed_hosts = refreshed.iter().map(|r| lexical_norm(Path::new(r)).to_string_lossy().to_string()).collect();
            refreshed_hosts.sort();
            refreshed_hosts.dedup();
        }
    }

    let mut affected_files: Vec<String> = vec![fp.clone()];
    for h in &refreshed_hosts {
        if !affected_files.contains(h) {
            affected_files.push(h.clone());
        }
    }
    Ok(json!({
        "saved": true,
        "source_file": fp,
        "refreshed_hosts": refreshed_hosts,
        "affected_files": affected_files,
        "body": clean_body,
        "orig_sha1": new_sha,
    }))
}
