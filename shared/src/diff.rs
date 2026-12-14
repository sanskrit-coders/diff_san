//! Unified diff parsing, line alignment, and character/grapheme-level
//! LHS/RHS diffing. Faithful Rust port of `pull_requests_san/diff.py`,
//! including a `difflib.SequenceMatcher`-compatible matcher.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;

use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

use crate::models::{AlignedDiffRow, DiffHunk, Segment};
use crate::punct_ranges::is_punctuation;

pub const VALID_DIFF_MODES: [&str; 3] = ["grapheme", "codepoint", "word"];
pub const VALID_NORMALIZATIONS: [&str; 5] = ["none", "nfc", "nfd", "nfkc", "nfkd"];
const PUNCT_KEY: &str = "\u{0}punct\u{0}";

pub type Chunk = (String, String, String);
type Opcode = (String, usize, usize, usize, usize);

fn cp_len(s: &str) -> usize {
    s.chars().count()
}

fn chars_of(s: &str) -> Vec<char> {
    s.chars().collect()
}

fn slice_chars(s: &str, start: usize, end: usize) -> String {
    s.chars().skip(start).take(end - start).collect()
}

fn substr_cp(s: &str, start: usize, len: usize) -> String {
    s.chars().skip(start).take(len).collect()
}

pub fn tokenize_for_diff(text: &str, mode: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    if mode == "codepoint" {
        return text.chars().map(|c| c.to_string()).collect();
    }
    if mode == "word" {
        // Matches regex `[^\S\n]+|\n|\S+`.
        let mut out: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut cur_kind: Option<u8> = None; // 0 = horizontal ws, 1 = non-ws
        for ch in text.chars() {
            if ch == '\n' {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                cur_kind = None;
                out.push("\n".to_string());
                continue;
            }
            let kind = if ch.is_whitespace() { 0 } else { 1 };
            if cur_kind == Some(kind) {
                cur.push(ch);
            } else {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                cur.push(ch);
                cur_kind = Some(kind);
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        return out;
    }
    // Extended grapheme clusters (regex \X); trailing combining/Vedic marks
    // are merged into the preceding token, mirroring `\X[marks]*` (some Vedic
    // signs such as U+1CD3 form their own UAX #29 cluster in Rust).
    fn is_trailing_mark(ch: char) -> bool {
        let cp = ch as u32;
        cp == 0x1cd3
            || (0x0951..=0x0954).contains(&cp)
            || (0x1cd0..=0x1ce8).contains(&cp)
            || cp == 0x1ced
            || cp == 0x1cf4
            || cp == 0x1cf8
            || cp == 0x1cf9
            || (0x0300..=0x036f).contains(&cp)
    }
    let mut out: Vec<String> = Vec::new();
    for g in text.graphemes(true) {
        if !out.is_empty() && !g.is_empty() && g.chars().all(is_trailing_mark) {
            out.last_mut().unwrap().push_str(g);
        } else {
            out.push(g.to_string());
        }
    }
    out
}

fn merge_segments(segs: Vec<Segment>) -> Vec<Segment> {
    let mut merged: Vec<Segment> = Vec::new();
    for seg in segs {
        if seg.text.is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if last.op == seg.op {
                last.text.push_str(&seg.text);
                continue;
            }
        }
        merged.push(Segment { op: seg.op, text: seg.text, sub_segments: None });
    }
    merged
}

fn trim_common_edges(lhs_keys: &[String], rhs_keys: &[String]) -> (usize, usize) {
    let mut pref = 0usize;
    let min_len = lhs_keys.len().min(rhs_keys.len());
    while pref < min_len && lhs_keys[pref] == rhs_keys[pref] {
        pref += 1;
    }
    let mut suff = 0usize;
    while suff < min_len - pref && lhs_keys[lhs_keys.len() - 1 - suff] == rhs_keys[rhs_keys.len() - 1 - suff] {
        suff += 1;
    }
    (pref, suff)
}

fn py_repr_str(s: &str) -> String {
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

pub fn apply_normalization(text: &str, form: &str) -> Result<String, String> {
    let norm = form.trim().to_lowercase();
    if !VALID_NORMALIZATIONS.contains(&norm.as_str()) {
        return Err(format!(
            "Unsupported normalization {}; expected one of ('none', 'nfc', 'nfd', 'nfkc', 'nfkd')",
            py_repr_str(form)
        ));
    }
    if text.is_empty() || norm == "none" {
        return Ok(text.to_string());
    }
    Ok(match norm.as_str() {
        "nfc" => text.nfc().collect(),
        "nfd" => text.nfd().collect(),
        "nfkc" => text.nfkc().collect(),
        _ => text.nfkd().collect(),
    })
}

pub fn strip_punctuation(text: &str) -> String {
    text.chars().filter(|ch| !is_punctuation(*ch)).collect()
}

fn tok_compare_key(tok: &str) -> String {
    if tok.trim().is_empty() {
        return tok.to_string();
    }
    let cleaned = strip_punctuation(tok);
    if cleaned.is_empty() {
        PUNCT_KEY.to_string()
    } else {
        cleaned
    }
}

fn tok_match_weight(tok: &str) -> usize {
    if tok.is_empty() {
        return 0;
    }
    if tok.contains('\n') {
        return 10;
    }
    if tok.trim().is_empty() {
        1
    } else {
        100
    }
}

fn lcs_matches_dp(
    a: &[String],
    a_start: usize,
    a_end: usize,
    b: &[String],
    b_start: usize,
    b_end: usize,
) -> Vec<(usize, usize)> {
    let m = a_end - a_start;
    let n = b_end - b_start;
    let stride = n + 1;
    let mut dp = vec![0usize; (m + 1) * stride];
    for i in (0..m).rev() {
        let a_val = &a[a_start + i];
        let w = tok_match_weight(a_val);
        let row_off = i * stride;
        let next_off = (i + 1) * stride;
        for j in (0..n).rev() {
            if a_val == &b[b_start + j] {
                dp[row_off + j] = w + dp[next_off + j + 1];
            } else {
                let down = dp[next_off + j];
                let right = dp[row_off + j + 1];
                dp[row_off + j] = down.max(right);
            }
        }
    }
    let mut matches = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if a[a_start + i] == b[b_start + j] {
            matches.push((a_start + i, b_start + j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    matches
}

fn bisect_left(tails: &[usize], x: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = tails.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if tails[mid] < x {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn unique_anchor_matches(
    a: &[String],
    a_start: usize,
    a_end: usize,
    b: &[String],
    b_start: usize,
    b_end: usize,
) -> Vec<(usize, usize)> {
    let mut a_counts: HashMap<&str, usize> = HashMap::new();
    let mut a_pos: HashMap<&str, usize> = HashMap::new();
    for i in a_start..a_end {
        let k = a[i].as_str();
        *a_counts.entry(k).or_insert(0) += 1;
        a_pos.insert(k, i);
    }
    let mut b_counts: HashMap<&str, usize> = HashMap::new();
    let mut b_pos: HashMap<&str, usize> = HashMap::new();
    for j in b_start..b_end {
        let k = b[j].as_str();
        *b_counts.entry(k).or_insert(0) += 1;
        b_pos.insert(k, j);
    }
    let mut cands: Vec<(usize, usize)> = a_counts
        .iter()
        .filter(|(k, cnt)| **cnt == 1 && b_counts.get(*k).copied() == Some(1))
        .map(|(k, _)| (a_pos[*k], b_pos[*k]))
        .collect();
    if cands.is_empty() {
        return Vec::new();
    }
    cands.sort_by_key(|x| x.0);
    let mut tails: Vec<usize> = Vec::new();
    let mut tail_cands: Vec<usize> = Vec::new();
    let mut prev = vec![-1i64; cands.len()];
    for (idx, &(_, b_idx)) in cands.iter().enumerate() {
        let lo = bisect_left(&tails, b_idx);
        if lo == tails.len() {
            tails.push(b_idx);
            tail_cands.push(idx);
        } else {
            tails[lo] = b_idx;
            tail_cands[lo] = idx;
        }
        if lo > 0 {
            prev[idx] = tail_cands[lo - 1] as i64;
        }
    }
    let mut lis = Vec::new();
    let mut cur = *tail_cands.last().unwrap() as i64;
    while cur != -1 {
        lis.push(cands[cur as usize]);
        cur = prev[cur as usize];
    }
    lis.reverse();
    lis
}

/// difflib-compatible SequenceMatcher over string slices (autojunk off).
pub struct SequenceMatcher {
    b2j: HashMap<String, Vec<usize>>,
}

impl SequenceMatcher {
    pub fn new(b: &[String]) -> Self {
        let mut b2j: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, tok) in b.iter().enumerate() {
            b2j.entry(tok.clone()).or_default().push(idx);
        }
        SequenceMatcher { b2j }
    }

    pub fn find_longest_match(
        &self,
        a: &[String],
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        let (mut best_i, mut best_j, mut best_size) = (alo, blo, 0usize);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut new_j2len: HashMap<usize, usize> = HashMap::new();
            if let Some(js) = self.b2j.get(&a[i]) {
                for &j in js {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let k = if j == 0 { 1 } else { j2len.get(&(j - 1)).copied().unwrap_or(0) + 1 };
                    new_j2len.insert(j, k);
                    if k > best_size {
                        best_i = i + 1 - k;
                        best_j = j + 1 - k;
                        best_size = k;
                    }
                }
            }
            j2len = new_j2len;
        }
        (best_i, best_j, best_size)
    }

    pub fn matching_blocks(&self, a: &[String], b_len: usize) -> Vec<(usize, usize, usize)> {
        let mut queue: Vec<(usize, usize, usize, usize)> = vec![(0, a.len(), 0, b_len)];
        let mut matching: Vec<(usize, usize, usize)> = Vec::new();
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.find_longest_match(a, alo, ahi, blo, bhi);
            if k > 0 {
                matching.push((i, j, k));
                if alo < i && blo < j {
                    queue.push((alo, i, blo, j));
                }
                if i + k < ahi && j + k < bhi {
                    queue.push((i + k, ahi, j + k, bhi));
                }
            }
        }
        matching.sort();
        // Collapse adjacent blocks (mirrors difflib exactly).
        let (mut i1, mut j1, mut k1) = (0usize, 0usize, 0usize);
        let mut collapsed: Vec<(usize, usize, usize)> = Vec::new();
        for (i, j, k) in matching {
            if i1 + k1 == i && j1 + k1 == j {
                k1 += k;
            } else {
                if k1 > 0 {
                    collapsed.push((i1, j1, k1));
                }
                i1 = i;
                j1 = j;
                k1 = k;
            }
        }
        if k1 > 0 {
            collapsed.push((i1, j1, k1));
        }
        collapsed.push((a.len(), b_len, 0));
        collapsed
    }

    pub fn opcodes(&self, a: &[String], b_len: usize) -> Vec<Opcode> {
        let mut out: Vec<Opcode> = Vec::new();
        let (mut ai, mut bj) = (0usize, 0usize);
        for (i, j, size) in self.matching_blocks(a, b_len) {
            let mut tag = "";
            if ai < i && bj < j {
                tag = "replace";
            } else if ai < i {
                tag = "delete";
            } else if bj < j {
                tag = "insert";
            }
            if !tag.is_empty() {
                out.push((tag.to_string(), ai, i, bj, j));
            }
            ai = i + size;
            bj = j + size;
            if size > 0 {
                out.push(("equal".to_string(), i, ai, j, bj));
            }
        }
        out
    }

    pub fn ratio(a: &[String], b: &[String]) -> f64 {
        let m = SequenceMatcher::new(b);
        let blocks = m.matching_blocks(a, b.len());
        let matches: usize = blocks.iter().map(|x| x.2).sum();
        let total = a.len() + b.len();
        if total == 0 {
            return 1.0;
        }
        2.0 * matches as f64 / total as f64
    }
}

fn collect_matches_range(
    a: &[String],
    mut a_start: usize,
    mut a_end: usize,
    b: &[String],
    mut b_start: usize,
    mut b_end: usize,
    out: &mut Vec<(usize, usize)>,
) {
    while a_start < a_end && b_start < b_end && a[a_start] == b[b_start] {
        out.push((a_start, b_start));
        a_start += 1;
        b_start += 1;
    }
    let mut tail: Vec<(usize, usize)> = Vec::new();
    while a_end > a_start && b_end > b_start && a[a_end - 1] == b[b_end - 1] {
        a_end -= 1;
        b_end -= 1;
        tail.push((a_end, b_end));
    }
    let m = a_end - a_start;
    let n = b_end - b_start;
    if m > 0 && n > 0 {
        if m * n <= 160_000 {
            out.extend(lcs_matches_dp(a, a_start, a_end, b, b_start, b_end));
        } else {
            let anchors = unique_anchor_matches(a, a_start, a_end, b, b_start, b_end);
            if !anchors.is_empty() {
                let (mut pa, mut pb) = (a_start, b_start);
                for (ai, bi) in anchors {
                    collect_matches_range(a, pa, ai, b, pb, bi, out);
                    out.push((ai, bi));
                    pa = ai + 1;
                    pb = bi + 1;
                }
                collect_matches_range(a, pa, a_end, b, pb, b_end, out);
            } else {
                let a_slice = &a[a_start..a_end];
                let b_slice = &b[b_start..b_end];
                let sm = SequenceMatcher::new(b_slice);
                for (ai, bi, ln) in sm.matching_blocks(a_slice, b_slice.len()) {
                    for k in 0..ln {
                        out.push((a_start + ai + k, b_start + bi + k));
                    }
                }
            }
        }
    }
    out.extend(tail.into_iter().rev());
}

fn sequence_opcodes(a: &[String], b: &[String]) -> Vec<Opcode> {
    let mut matches: Vec<(usize, usize)> = Vec::new();
    collect_matches_range(a, 0, a.len(), b, 0, b.len(), &mut matches);
    matches.push((a.len(), b.len()));
    let mut opcodes: Vec<Opcode> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    for (ai, bi) in matches {
        let tag = if i < ai && j < bi {
            "replace"
        } else if i < ai {
            "delete"
        } else if j < bi {
            "insert"
        } else {
            ""
        };
        if !tag.is_empty() {
            opcodes.push((tag.to_string(), i, ai, j, bi));
        }
        i = ai;
        j = bi;
        if ai < a.len() {
            if let Some(last) = opcodes.last_mut() {
                if last.0 == "equal" && last.2 == ai && last.4 == bi {
                    last.2 = ai + 1;
                    last.4 = bi + 1;
                    i = ai + 1;
                    j = bi + 1;
                    continue;
                }
            }
            opcodes.push(("equal".to_string(), ai, ai + 1, bi, bi + 1));
            i = ai + 1;
            j = bi + 1;
        }
    }
    opcodes
}

fn coalesce_word_chunks(chunks: Vec<Chunk>) -> Vec<Chunk> {
    let mut out = chunks;
    let mut changed = true;
    while changed && out.len() >= 3 {
        changed = false;
        let mut nxt_out: Vec<Chunk> = Vec::new();
        let mut idx = 0usize;
        while idx < out.len() {
            let (tag, lp, rp) = out[idx].clone();
            if tag == "equal"
                && !lp.contains('\n')
                && !rp.contains('\n')
                && !nxt_out.is_empty()
                && nxt_out.last().unwrap().0 != "equal"
                && idx + 1 < out.len()
                && out[idx + 1].0 != "equal"
            {
                let (_, pl, pr) = nxt_out.last().unwrap().clone();
                let (_, nl, nr) = out[idx + 1].clone();
                let is_ws = lp.trim().is_empty() && rp.trim().is_empty();
                let is_cross_nl_noise = cp_len(lp.trim()) <= 8
                    && cp_len(rp.trim()) <= 8
                    && (pl.trim().contains('\n') || pr.trim().contains('\n'))
                    && (nl.trim().contains('\n') || nr.trim().contains('\n'))
                    && cp_len(pl.trim()).min(cp_len(pr.trim())) >= 10
                    && cp_len(nl.trim()).min(cp_len(nr.trim())) >= 4;
                if is_ws || is_cross_nl_noise {
                    let last = nxt_out.last_mut().unwrap();
                    last.0 = "replace".to_string();
                    last.1 = format!("{}{}{}", pl, lp, nl);
                    last.2 = format!("{}{}{}", pr, rp, nr);
                    idx += 2;
                    changed = true;
                    continue;
                }
            }
            nxt_out.push((tag, lp, rp));
            idx += 1;
        }
        out = nxt_out;
    }
    out
}

fn diff_raw_tokens(lhs: &str, rhs: &str, mode: &str, ignore_punct: bool) -> Vec<Chunk> {
    let lhs_toks = tokenize_for_diff(lhs, mode);
    let rhs_toks = tokenize_for_diff(rhs, mode);
    let lhs_keys: Vec<String> = if ignore_punct {
        lhs_toks.iter().map(|t| tok_compare_key(t)).collect()
    } else {
        lhs_toks.clone()
    };
    let rhs_keys: Vec<String> = if ignore_punct {
        rhs_toks.iter().map(|t| tok_compare_key(t)).collect()
    } else {
        rhs_toks.clone()
    };
    let (pref, suff) = trim_common_edges(&lhs_keys, &rhs_keys);
    let l_end = if suff > 0 { lhs_toks.len() - suff } else { lhs_toks.len() };
    let r_end = if suff > 0 { rhs_toks.len() - suff } else { rhs_toks.len() };
    let lhs_mid = &lhs_toks[pref..l_end];
    let rhs_mid = &rhs_toks[pref..r_end];
    let lhs_mid_k = &lhs_keys[pref..l_end];
    let rhs_mid_k = &rhs_keys[pref..r_end];

    let mut chunks: Vec<Chunk> = Vec::new();
    if pref > 0 {
        chunks.push((
            "equal".to_string(),
            lhs_toks[..pref].concat(),
            rhs_toks[..pref].concat(),
        ));
    }
    if lhs_mid.len() * rhs_mid.len() > 4_000_000 {
        chunks.push(("replace".to_string(), lhs_mid.concat(), rhs_mid.concat()));
    } else if !lhs_mid.is_empty() || !rhs_mid.is_empty() {
        for (tag, i1, i2, j1, j2) in sequence_opcodes(lhs_mid_k, rhs_mid_k) {
            chunks.push((
                tag,
                lhs_mid[i1..i2].concat(),
                rhs_mid[j1..j2].concat(),
            ));
        }
    }
    if suff > 0 {
        chunks.push((
            "equal".to_string(),
            lhs_toks[lhs_toks.len() - suff..].concat(),
            rhs_toks[rhs_toks.len() - suff..].concat(),
        ));
    }
    if mode == "word" && chunks.len() >= 3 {
        chunks = coalesce_word_chunks(chunks);
    }
    chunks
}

fn refine_word_pure_edits(chunks: Vec<Chunk>, ignore_punct: bool) -> Vec<Chunk> {
    let mut out: Vec<Chunk> = Vec::new();
    for (tag, l_part, r_part) in chunks {
        if tag != "replace" || l_part.is_empty() || r_part.is_empty() || cp_len(&l_part).max(cp_len(&r_part)) > 4000 {
            out.push((tag, l_part, r_part));
            continue;
        }
        let sub = diff_raw_tokens(&l_part, &r_part, "grapheme", ignore_punct);
        let has_del = sub.iter().any(|c| c.0 == "delete");
        let has_ins = sub.iter().any(|c| c.0 == "insert");
        let has_rep = sub.iter().any(|c| c.0 == "replace");
        let has_non_ws_eq = sub.iter().any(|c| c.0 == "equal" && (!c.1.trim().is_empty() || !c.2.trim().is_empty()));
        if !has_rep && has_non_ws_eq && (has_del != has_ins) {
            out.extend(sub);
        } else {
            out.push((tag, l_part, r_part));
        }
    }
    out
}

fn iter_diff_chunks(
    lhs: &str,
    rhs: &str,
    mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> Result<Vec<Chunk>, String> {
    if !VALID_DIFF_MODES.contains(&mode) {
        return Err(format!(
            "Unsupported diff mode {}; expected one of ('grapheme', 'codepoint', 'word')",
            py_repr_str(mode)
        ));
    }
    let lhs_n = apply_normalization(lhs, normalize)?;
    let rhs_n = apply_normalization(rhs, normalize)?;
    let lhs_cmp = if ignore_punct { strip_punctuation(&lhs_n) } else { lhs_n.clone() };
    let rhs_cmp = if ignore_punct { strip_punctuation(&rhs_n) } else { rhs_n.clone() };
    if lhs_cmp == rhs_cmp {
        return Ok(if lhs_n.is_empty() && rhs_n.is_empty() {
            Vec::new()
        } else {
            vec![("equal".to_string(), lhs_n, rhs_n)]
        });
    }
    if lhs_n.is_empty() {
        return Ok(if rhs_n.is_empty() { Vec::new() } else { vec![("insert".to_string(), String::new(), rhs_n)] });
    }
    if rhs_n.is_empty() {
        return Ok(vec![("delete".to_string(), lhs_n, String::new())]);
    }
    if mode == "word" {
        let chunks = diff_raw_tokens(&lhs_n, &rhs_n, mode, ignore_punct);
        return Ok(refine_word_pure_edits(chunks, ignore_punct));
    }
    if cp_len(&lhs_n).max(cp_len(&rhs_n)) <= 120 {
        return Ok(diff_raw_tokens(&lhs_n, &rhs_n, mode, ignore_punct));
    }
    let word_chunks = diff_raw_tokens(&lhs_n, &rhs_n, "word", ignore_punct);
    let mut refined: Vec<Chunk> = Vec::new();
    for (tag, l_part, r_part) in word_chunks {
        if tag != "replace" {
            refined.push((tag, l_part, r_part));
            continue;
        }
        let max_chunk = cp_len(&l_part).max(cp_len(&r_part));
        if max_chunk <= 400 && (max_chunk <= 32 || line_similarity(&l_part, &r_part) >= 0.35) {
            refined.extend(diff_raw_tokens(&l_part, &r_part, mode, ignore_punct));
        } else {
            refined.push((tag, l_part, r_part));
        }
    }
    Ok(refined)
}

pub fn compute_char_diff(
    lhs: &str,
    rhs: &str,
    mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> Result<(Vec<Segment>, Vec<Segment>), String> {
    let mut lhs_segs: Vec<Segment> = Vec::new();
    let mut rhs_segs: Vec<Segment> = Vec::new();
    for (tag, l_part, r_part) in iter_diff_chunks(lhs, rhs, mode, normalize, ignore_punct)? {
        if tag == "equal" {
            if !l_part.is_empty() {
                lhs_segs.push(Segment::eq(&l_part));
            }
            if !r_part.is_empty() {
                rhs_segs.push(Segment::eq(&r_part));
            }
        } else {
            if !l_part.is_empty() {
                lhs_segs.push(Segment::new("del", &l_part));
            }
            if !r_part.is_empty() {
                rhs_segs.push(Segment::new("ins", &r_part));
            }
        }
    }
    Ok((merge_segments(lhs_segs), merge_segments(rhs_segs)))
}

pub fn compute_stream_diff(
    lhs: &str,
    rhs: &str,
    mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> Result<Vec<Segment>, String> {
    let mut segs: Vec<Segment> = Vec::new();
    for (tag, l_part, r_part) in iter_diff_chunks(lhs, rhs, mode, normalize, ignore_punct)? {
        if tag == "equal" {
            let out_txt = if !r_part.is_empty() { &r_part } else { &l_part };
            if !out_txt.is_empty() {
                segs.push(Segment::eq(out_txt));
            }
        } else {
            if !l_part.is_empty() {
                segs.push(Segment::new("del", &l_part));
            }
            if !r_part.is_empty() {
                segs.push(Segment::new("ins", &r_part));
            }
        }
    }
    Ok(merge_segments(segs))
}

pub fn line_similarity(a: &str, b: &str) -> f64 {
    let a_w = a.trim();
    let b_w = b.trim();
    if a_w.is_empty() && b_w.is_empty() {
        return if a == b { 0.08 } else { 0.04 };
    }
    if a_w.is_empty() || b_w.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let a_toks: Vec<String> = chars_of(&substr_cp(a, 0, 1500)).iter().map(|c| c.to_string()).collect();
    let b_toks: Vec<String> = chars_of(&substr_cp(b, 0, 1500)).iter().map(|c| c.to_string()).collect();
    SequenceMatcher::ratio(&a_toks, &b_toks)
}

type NumberedLine = (i64, String);
type LinePair = (Option<NumberedLine>, Option<NumberedLine>);

fn align_large_block(del_lines: &[NumberedLine], add_lines: &[NumberedLine]) -> Vec<LinePair> {
    let del_texts: Vec<String> = del_lines.iter().map(|x| x.1.clone()).collect();
    let add_texts: Vec<String> = add_lines.iter().map(|x| x.1.clone()).collect();
    let sm = SequenceMatcher::new(&add_texts);
    let mut paired: Vec<LinePair> = Vec::new();
    for (tag, i1, i2, j1, j2) in sm.opcodes(&del_texts, add_texts.len()) {
        if tag == "equal" {
            for k in 0..(i2 - i1) {
                paired.push((Some(del_lines[i1 + k].clone()), Some(add_lines[j1 + k].clone())));
            }
        } else if tag == "delete" {
            for di in i1..i2 {
                paired.push((Some(del_lines[di].clone()), None));
            }
        } else if tag == "insert" {
            for aj in j1..j2 {
                paired.push((None, Some(add_lines[aj].clone())));
            }
        } else {
            let common = (i2 - i1).min(j2 - j1);
            for k in 0..common {
                let dl = &del_lines[i1 + k];
                let al = &add_lines[j1 + k];
                if line_similarity(&dl.1, &al.1) >= 0.25 || (dl.1.trim().is_empty() && al.1.trim().is_empty()) {
                    paired.push((Some(dl.clone()), Some(al.clone())));
                } else {
                    paired.push((Some(dl.clone()), None));
                    paired.push((None, Some(al.clone())));
                }
            }
            for di in (i1 + common)..i2 {
                paired.push((Some(del_lines[di].clone()), None));
            }
            for aj in (j1 + common)..j2 {
                paired.push((None, Some(add_lines[aj].clone())));
            }
        }
    }
    paired
}

fn align_dp_block(del_lines: &[NumberedLine], add_lines: &[NumberedLine]) -> Vec<LinePair> {
    let m = del_lines.len();
    let n = add_lines.len();
    let min_pair_sim = 0.25f64;
    let mut scores = vec![vec![0.0f64; n + 1]; m + 1];
    let mut back = vec![vec![0u8; n + 1]; m + 1];
    for i in 1..=m {
        back[i][0] = 2;
    }
    for j in 1..=n {
        back[0][j] = 3;
    }
    for i in 1..=m {
        let d_text = &del_lines[i - 1].1;
        for j in 1..=n {
            let a_text = &add_lines[j - 1].1;
            let diag_delta = if d_text.trim().is_empty() && a_text.trim().is_empty() {
                if d_text == a_text { 0.08 } else { 0.04 }
            } else {
                let sim = line_similarity(d_text, a_text);
                if sim >= min_pair_sim { sim } else { -1.0 }
            };
            let diag = scores[i - 1][j - 1] + diag_delta;
            let up = scores[i - 1][j];
            let left = scores[i][j - 1];
            if diag >= up && diag >= left && diag_delta > 0.0 {
                scores[i][j] = diag;
                back[i][j] = 1;
            } else if up >= left {
                scores[i][j] = up;
                back[i][j] = 2;
            } else {
                scores[i][j] = left;
                back[i][j] = 3;
            }
        }
    }
    let mut aligned_rev: Vec<LinePair> = Vec::new();
    let (mut i, mut j) = (m, n);
    while i > 0 || j > 0 {
        let step = back[i][j];
        if i > 0 && j > 0 && step == 1 {
            aligned_rev.push((Some(del_lines[i - 1].clone()), Some(add_lines[j - 1].clone())));
            i -= 1;
            j -= 1;
        } else if i > 0 && (j == 0 || step == 2) {
            aligned_rev.push((Some(del_lines[i - 1].clone()), None));
            i -= 1;
        } else {
            aligned_rev.push((None, Some(add_lines[j - 1].clone())));
            j -= 1;
        }
    }
    aligned_rev.reverse();
    aligned_rev
}

pub fn align_change_block_lines(del_lines: &[NumberedLine], add_lines: &[NumberedLine]) -> Vec<LinePair> {
    let m = del_lines.len();
    let n = add_lines.len();
    if m == 0 {
        return add_lines.iter().map(|item| (None, Some(item.clone()))).collect();
    }
    if n == 0 {
        return del_lines.iter().map(|item| (Some(item.clone()), None)).collect();
    }
    if m == 1 && n == 1 {
        let d_txt = &del_lines[0].1;
        let a_txt = &add_lines[0].1;
        if (d_txt.trim().is_empty() && a_txt.trim().is_empty())
            || line_similarity(d_txt, a_txt) >= 0.22
            || cp_len(d_txt).max(cp_len(a_txt)) <= 24
        {
            return vec![(Some(del_lines[0].clone()), Some(add_lines[0].clone()))];
        }
        return vec![
            (Some(del_lines[0].clone()), None),
            (None, Some(add_lines[0].clone())),
        ];
    }
    if m * n > 2500 {
        return align_large_block(del_lines, add_lines);
    }
    align_dp_block(del_lines, add_lines)
}

pub fn build_rows_from_pairs(
    pairs: &[LinePair],
    char_diff_mode: &str,
    in_diff_hunk: bool,
    normalize: &str,
    ignore_punct: bool,
) -> Vec<AlignedDiffRow> {
    let mut rows = Vec::new();
    for (left, right) in pairs {
        let mut row = match (left, right) {
            (Some((lnum, ltxt)), Some((rnum, rtxt))) => {
                let mut r = AlignedDiffRow::new(if ltxt == rtxt { "context" } else { "modify" }, Some(*lnum), Some(*rnum));
                r.left_text = Some(ltxt.clone());
                r.right_text = Some(rtxt.clone());
                r
            }
            (Some((lnum, ltxt)), None) => {
                let mut r = AlignedDiffRow::new("del", Some(*lnum), None);
                r.left_text = Some(ltxt.clone());
                r
            }
            (None, Some((rnum, rtxt))) => {
                let mut r = AlignedDiffRow::new("add", None, Some(*rnum));
                r.right_text = Some(rtxt.clone());
                r
            }
            (None, None) => continue,
        };
        row.in_diff_hunk = in_diff_hunk;
        row.recompute_segments(char_diff_mode, normalize, ignore_punct);
        rows.push(row);
    }
    rows
}

fn has_eq_before_next_nl(segments: &[Segment], seg_idx: usize, cur_parts: &[&str], part_idx: usize) -> bool {
    if part_idx + 1 < cur_parts.len() - 1 {
        return false;
    }
    for seg in &segments[seg_idx + 1..] {
        let txt = &seg.text;
        if txt.contains('\n') {
            return seg.op == "eq" && !txt.split('\n').next().unwrap_or("").is_empty();
        }
        if seg.op == "eq" && !txt.is_empty() {
            return true;
        }
    }
    false
}

struct StreamRowState<'a> {
    left_entries: &'a [(Option<i64>, String)],
    right_entries: &'a [(Option<i64>, String)],
    l_idx: usize,
    r_idx: usize,
    cur_segs: Vec<Segment>,
    cur_l_num: Option<i64>,
    cur_r_num: Option<i64>,
    used_l: bool,
    used_r: bool,
    has_eq: bool,
    has_del: bool,
    has_ins: bool,
}

impl<'a> StreamRowState<'a> {
    fn touch_left(&mut self) {
        self.used_l = true;
        if self.cur_l_num.is_none() && self.l_idx < self.left_entries.len() {
            self.cur_l_num = self.left_entries[self.l_idx].0;
        }
    }
    fn touch_right(&mut self) {
        self.used_r = true;
        if self.cur_r_num.is_none() && self.r_idx < self.right_entries.len() {
            self.cur_r_num = self.right_entries[self.r_idx].0;
        }
    }
    fn flush_row(&mut self, rows: &mut Vec<Value>) {
        let kind = if self.has_del || self.has_ins {
            if self.has_eq || (self.used_l && self.used_r) {
                "modify"
            } else if self.has_del {
                "del"
            } else {
                "add"
            }
        } else {
            "context"
        };
        rows.push(json!({
            "kind": kind,
            "left_num": self.cur_l_num,
            "right_num": self.cur_r_num,
            "in_diff_hunk": true,
            "segments": merge_segments(std::mem::take(&mut self.cur_segs)),
        }));
        self.cur_l_num = None;
        self.cur_r_num = None;
        self.used_l = false;
        self.used_r = false;
        self.has_eq = false;
        self.has_del = false;
        self.has_ins = false;
    }
}

fn stream_segments_to_inline_rows(
    segments: &[Segment],
    left_entries: &[(Option<i64>, String)],
    right_entries: &[(Option<i64>, String)],
) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let mut st = StreamRowState {
        left_entries,
        right_entries,
        l_idx: 0,
        r_idx: 0,
        cur_segs: Vec::new(),
        cur_l_num: None,
        cur_r_num: None,
        used_l: false,
        used_r: false,
        has_eq: false,
        has_del: false,
        has_ins: false,
    };
    for (si, seg) in segments.iter().enumerate() {
        let op = seg.op.as_str();
        let parts: Vec<&str> = seg.text.split('\n').collect();
        for (pi, part) in parts.iter().enumerate() {
            if !part.is_empty() {
                match op {
                    "eq" => {
                        st.touch_left();
                        st.touch_right();
                        st.has_eq = true;
                    }
                    "del" => {
                        st.touch_left();
                        st.has_del = true;
                    }
                    _ => {
                        st.touch_right();
                        st.has_ins = true;
                    }
                }
                st.cur_segs.push(Segment::new(op, part));
            }
            if pi < parts.len() - 1 {
                match op {
                    "eq" => {
                        st.touch_left();
                        st.touch_right();
                        st.flush_row(&mut rows);
                        if st.l_idx < st.left_entries.len() {
                            st.l_idx += 1;
                        }
                        if st.r_idx < st.right_entries.len() {
                            st.r_idx += 1;
                        }
                    }
                    "del" => {
                        st.touch_left();
                        st.has_del = true;
                        if (st.has_eq || st.has_ins) && has_eq_before_next_nl(segments, si, &parts, pi) {
                            st.cur_segs.push(Segment::new("del_nl", "↵"));
                        } else {
                            st.flush_row(&mut rows);
                        }
                        if st.l_idx < st.left_entries.len() {
                            st.l_idx += 1;
                        }
                    }
                    _ => {
                        st.touch_right();
                        st.has_ins = true;
                        if (st.has_eq || st.has_del) && has_eq_before_next_nl(segments, si, &parts, pi) {
                            st.cur_segs.push(Segment::new("ins_nl", "↵"));
                        } else {
                            st.flush_row(&mut rows);
                        }
                        if st.r_idx < st.right_entries.len() {
                            st.r_idx += 1;
                        }
                    }
                }
            }
        }
    }
    if !st.cur_segs.is_empty() || st.used_l || st.used_r {
        st.flush_row(&mut rows);
    }
    rows
}

fn combine_aligned_pair_segments(r: &AlignedDiffRow) -> Vec<Segment> {
    let mut lhs: Vec<Segment> = r.lhs_segments.clone();
    let mut rhs: Vec<Segment> = r.rhs_segments.clone();
    let mut out: Vec<Segment> = Vec::new();
    let (mut li, mut ri) = (0usize, 0usize);
    while li < lhs.len() || ri < rhs.len() {
        if li < lhs.len() && lhs[li].op != "eq" {
            out.push(lhs[li].clone());
            li += 1;
            continue;
        }
        if ri < rhs.len() && rhs[ri].op != "eq" {
            out.push(rhs[ri].clone());
            ri += 1;
            continue;
        }
        if li < lhs.len() && ri < rhs.len() {
            let l_txt = lhs[li].text.clone();
            let r_txt = rhs[ri].text.clone();
            if l_txt == r_txt {
                out.push(Segment::eq(&l_txt));
                li += 1;
                ri += 1;
            } else if cp_len(&l_txt) <= cp_len(&r_txt) && r_txt.starts_with(&l_txt) {
                out.push(Segment::eq(&l_txt));
                rhs[ri] = Segment::eq(&r_txt[l_txt.len()..]);
                li += 1;
            } else if cp_len(&r_txt) < cp_len(&l_txt) && l_txt.starts_with(&r_txt) {
                out.push(Segment::eq(&r_txt));
                lhs[li] = Segment::eq(&l_txt[r_txt.len()..]);
                ri += 1;
            } else {
                out.push(Segment::new("del", &l_txt));
                out.push(Segment::new("ins", &r_txt));
                li += 1;
                ri += 1;
            }
        } else if li < lhs.len() {
            out.push(lhs[li].clone());
            li += 1;
        } else {
            out.push(rhs[ri].clone());
            ri += 1;
        }
    }
    merge_segments(out)
}

fn aligned_row_to_inline_dict(r: &AlignedDiffRow) -> Value {
    let segs: Vec<Segment> = match r.kind.as_str() {
        "context" => {
            let txt = r.left_text.as_deref().unwrap_or("");
            if txt.is_empty() { Vec::new() } else { vec![Segment::eq(txt)] }
        }
        "del" => {
            let txt = r.left_text.as_deref().unwrap_or("");
            if txt.is_empty() { Vec::new() } else { vec![Segment::new("del", txt)] }
        }
        "add" => {
            let txt = r.right_text.as_deref().unwrap_or("");
            if txt.is_empty() { Vec::new() } else { vec![Segment::new("ins", txt)] }
        }
        _ => combine_aligned_pair_segments(r),
    };
    json!({
        "kind": r.kind,
        "left_num": r.left_num,
        "right_num": r.right_num,
        "in_diff_hunk": r.in_diff_hunk,
        "segments": segs,
    })
}

fn split_outer_ws(text: &str) -> (String, String, String) {
    let lead_len = text.len() - text.trim_start_matches([' ', '\t']).len();
    let rest = &text[lead_len..];
    let trail_len = rest.len() - rest.trim_end_matches([' ', '\t']).len();
    (
        text[..lead_len].to_string(),
        rest[..rest.len() - trail_len].to_string(),
        rest[rest.len() - trail_len..].to_string(),
    )
}

fn seg_text_of(v: &Value) -> String {
    v.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string()
}

fn annotate_pair_sub_segments(
    del_seg: &mut Value,
    ins_seg: &mut Value,
    normalize: &str,
    ignore_punct: bool,
) -> bool {
    let (l_lead, l_core, l_trail) = split_outer_ws(&seg_text_of(del_seg));
    let (r_lead, r_core, r_trail) = split_outer_ws(&seg_text_of(ins_seg));
    if l_core.is_empty() || r_core.is_empty() {
        return false;
    }
    let (l_sub, r_sub) = match compute_char_diff(&l_core, &r_core, "grapheme", normalize, ignore_punct) {
        Ok(pair) => pair,
        Err(_) => return false,
    };
    if !l_sub.iter().any(|s| s.op == "eq" && !s.text.trim().is_empty()) {
        return false;
    }
    let mut full_l: Vec<Segment> = Vec::new();
    if !l_lead.is_empty() {
        full_l.push(Segment::eq(&l_lead));
    }
    full_l.extend(l_sub);
    if !l_trail.is_empty() {
        full_l.push(Segment::eq(&l_trail));
    }
    let mut full_r: Vec<Segment> = Vec::new();
    if !r_lead.is_empty() {
        full_r.push(Segment::eq(&r_lead));
    }
    full_r.extend(r_sub);
    if !r_trail.is_empty() {
        full_r.push(Segment::eq(&r_trail));
    }
    if let Some(obj) = del_seg.as_object_mut() {
        obj.insert("sub_segments".to_string(), serde_json::to_value(merge_segments(full_l)).unwrap());
    }
    if let Some(obj) = ins_seg.as_object_mut() {
        obj.insert("sub_segments".to_string(), serde_json::to_value(merge_segments(full_r)).unwrap());
    }
    true
}

fn annotate_word_sub_segments(flow_rows: &mut [Value], normalize: &str, ignore_punct: bool) {
    // Flatten (row_idx, seg_idx) refs with None separators after context rows.
    let mut flat: Vec<Option<(usize, usize)>> = Vec::new();
    for (ri, fr) in flow_rows.iter().enumerate() {
        if fr.get("kind").and_then(|x| x.as_str()) == Some("context") {
            flat.push(None);
            continue;
        }
        if let Some(segs) = fr.get("segments").and_then(|x| x.as_array()) {
            for (si, seg) in segs.iter().enumerate() {
                let op = seg.get("op").and_then(|x| x.as_str()).unwrap_or("");
                if op == "del_nl" || op == "ins_nl" {
                    continue;
                }
                flat.push(Some((ri, si)));
            }
        }
    }
    fn seg_op(rows: &[Value], ridx: Option<(usize, usize)>) -> String {
        match ridx {
            Some((r, s)) => rows[r]
                .get("segments")
                .and_then(|x| x.as_array())
                .and_then(|a| a.get(s))
                .and_then(|v| v.get("op"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            None => String::new(),
        }
    }
    fn seg_mut<'a>(rows: &'a mut [Value], ridx: (usize, usize)) -> &'a mut Value {
        &mut rows[ridx.0]["segments"][ridx.1]
    }
    let get_seg_mut = seg_mut;
    let mut i = 0usize;
    let n = flat.len();
    while i < n {
        let cur = flat[i];
        if cur.is_none() || seg_op(flow_rows, cur) != "del" {
            i += 1;
            continue;
        }
        let d_start = i;
        while i < n && flat[i].is_some() && seg_op(flow_rows, flat[i]) == "del" {
            i += 1;
        }
        let d_run: Vec<(usize, usize)> = flat[d_start..i].iter().filter_map(|x| *x).collect();
        let a_start = i;
        while i < n && flat[i].is_some() && seg_op(flow_rows, flat[i]) == "ins" {
            i += 1;
        }
        let a_run: Vec<(usize, usize)> = flat[a_start..i].iter().filter_map(|x| *x).collect();
        if d_run.is_empty() || a_run.is_empty() {
            continue;
        }
        if d_run.len() == a_run.len() {
            for k in 0..d_run.len() {
                // Take both segments out to satisfy the borrow checker.
                let mut d_val = std::mem::take(get_seg_mut(flow_rows, d_run[k]));
                let mut a_val = std::mem::take(get_seg_mut(flow_rows, a_run[k]));
                annotate_pair_sub_segments(&mut d_val, &mut a_val, normalize, ignore_punct);
                *get_seg_mut(flow_rows, d_run[k]) = d_val;
                *get_seg_mut(flow_rows, a_run[k]) = a_val;
            }
        } else {
            let mut used_ins: HashSet<usize> = HashSet::new();
            for &d_ref in &d_run {
                let d_text = seg_text_of(get_seg_mut(flow_rows, d_ref));
                let mut best_idx: Option<usize> = None;
                let mut best_sim = 0.25f64;
                for (idx, &a_ref) in a_run.iter().enumerate() {
                    if used_ins.contains(&idx) {
                        continue;
                    }
                    let a_text = seg_text_of(get_seg_mut(flow_rows, a_ref));
                    let sim = line_similarity(&d_text, &a_text);
                    if sim >= best_sim {
                        best_sim = sim;
                        best_idx = Some(idx);
                    }
                }
                if let Some(best) = best_idx {
                    used_ins.insert(best);
                    let a_ref = a_run[best];
                    let mut d_val = std::mem::take(get_seg_mut(flow_rows, d_ref));
                    let mut a_val = std::mem::take(get_seg_mut(flow_rows, a_ref));
                    annotate_pair_sub_segments(&mut d_val, &mut a_val, normalize, ignore_punct);
                    *get_seg_mut(flow_rows, d_ref) = d_val;
                    *get_seg_mut(flow_rows, a_ref) = a_val;
                }
            }
        }
    }
}

fn is_structural_context_boundary(text: &str) -> bool {
    let s = text.trim().to_lowercase();
    if s.is_empty() {
        return false;
    }
    s.contains("</details") || s.contains("<details") || s.contains("<div") || s.contains("</div>") || s.starts_with('#')
}

fn direction_has_shingle_overlap(src: &str, src_other: &str, dst: &str, dst_other: &str) -> bool {
    let (width, step) = (20usize, 6usize);
    if cp_len(src) < width || cp_len(dst) < width {
        return false;
    }
    let src_chars = chars_of(src);
    let dst_chars = chars_of(dst);
    let mut hits = 0usize;
    let mut pos = 0usize;
    while pos + width <= src_chars.len() {
        let sub: String = src_chars[pos..pos + width].iter().collect();
        if cp_len(sub.trim()) >= 12 && !src_other.contains(&sub) && !dst_other.contains(&sub) && dst.contains(&sub) {
            hits += 1;
            if hits >= 2 {
                return true;
            }
        }
        pos += step;
    }
    false
}

fn has_moved_text_across_gap(before: &[AlignedDiffRow], after: &[AlignedDiffRow]) -> bool {
    let join_side = |rows: &[AlignedDiffRow], left: bool| -> String {
        rows.iter()
            .filter_map(|r| if left { r.left_text.as_deref() } else { r.right_text.as_deref() })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let b_left = join_side(before, true);
    let b_right = join_side(before, false);
    let a_left = join_side(after, true);
    let a_right = join_side(after, false);
    direction_has_shingle_overlap(&b_left, &b_right, &a_right, &a_left)
        || direction_has_shingle_overlap(&b_right, &b_left, &a_left, &a_right)
}

fn can_bridge_inline_context(rows: &[AlignedDiffRow], start_idx: usize, island_start: usize) -> i64 {
    let n = rows.len();
    let mut k = start_idx;
    let mut non_ws_chars = 0usize;
    let mut has_boundary = false;
    while k < n && rows[k].kind == "context" {
        let line_txt = rows[k].left_text.as_deref().unwrap_or("");
        non_ws_chars += cp_len(line_txt.trim());
        if is_structural_context_boundary(line_txt) {
            has_boundary = true;
        }
        if (k - start_idx + 1) > 16 || non_ws_chars > 800 {
            return -1;
        }
        k += 1;
    }
    if k >= n || k == start_idx || (k - island_start) > 160 {
        return -1;
    }
    let mut total_chars = 0usize;
    for p in island_start..k {
        total_chars += cp_len(rows[p].left_text.as_deref().unwrap_or(rows[p].right_text.as_deref().unwrap_or("")));
        if total_chars > 32000 {
            return -1;
        }
    }
    let gap_len = k - start_idx;
    if gap_len <= 3 && non_ws_chars <= 80 {
        return k as i64;
    }
    if has_boundary {
        return -1;
    }
    let mut after_end = k;
    let mut after_chars = total_chars;
    while after_end < n && (after_end - k) < 24 && (after_end - island_start) <= 160 {
        let row = &rows[after_end];
        if row.kind == "context" && !row.left_text.as_deref().unwrap_or("").trim().is_empty() {
            break;
        }
        after_chars += cp_len(row.left_text.as_deref().unwrap_or(row.right_text.as_deref().unwrap_or("")));
        if after_chars > 32000 {
            break;
        }
        after_end += 1;
    }
    if after_end > k && has_moved_text_across_gap(&rows[island_start..start_idx], &rows[k..after_end]) {
        return k as i64;
    }
    -1
}

pub fn build_inline_flow_rows(
    rows: &[AlignedDiffRow],
    char_diff_mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> Result<Vec<Value>, String> {
    let mut out: Vec<Value> = Vec::new();
    let n = rows.len();
    let mut i = 0usize;
    while i < n {
        let r = &rows[i];
        if r.kind == "context" {
            out.push(aligned_row_to_inline_dict(r));
            i += 1;
            continue;
        }
        let mut j = i;
        while j < n {
            if rows[j].kind != "context" {
                j += 1;
            } else {
                let nxt = can_bridge_inline_context(rows, j, i);
                if nxt > j as i64 {
                    j = nxt as usize;
                } else {
                    break;
                }
            }
        }
        let island = &rows[i..j];
        i = j;
        let left_entries: Vec<(Option<i64>, String)> = island
            .iter()
            .filter_map(|cr| cr.left_text.as_ref().map(|t| (cr.left_num, t.clone())))
            .collect();
        let right_entries: Vec<(Option<i64>, String)> = island
            .iter()
            .filter_map(|cr| cr.right_text.as_ref().map(|t| (cr.right_num, t.clone())))
            .collect();
        if (!left_entries.is_empty() && right_entries.is_empty())
            || (!right_entries.is_empty() && left_entries.is_empty())
        {
            for cr in island {
                out.push(aligned_row_to_inline_dict(cr));
            }
            continue;
        }
        let old_block = left_entries.iter().map(|x| x.1.as_str()).collect::<Vec<_>>().join("\n");
        let new_block = right_entries.iter().map(|x| x.1.as_str()).collect::<Vec<_>>().join("\n");
        let segs = compute_stream_diff(&old_block, &new_block, char_diff_mode, normalize, ignore_punct)?;
        let mut flow_rows = stream_segments_to_inline_rows(&segs, &left_entries, &right_entries);
        let any_in_hunk = island.iter().any(|cr| cr.in_diff_hunk);
        for fr in flow_rows.iter_mut() {
            if let Some(obj) = fr.as_object_mut() {
                obj.insert("in_diff_hunk".to_string(), Value::Bool(any_in_hunk));
            }
        }
        out.extend(flow_rows);
    }
    if char_diff_mode == "word" {
        annotate_word_sub_segments(&mut out, normalize, ignore_punct);
    }
    Ok(out)
}

fn realign_rows_across_blanks(
    raw_rows: Vec<AlignedDiffRow>,
    char_diff_mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> Vec<AlignedDiffRow> {
    let mut out: Vec<AlignedDiffRow> = Vec::new();
    let n = raw_rows.len();
    let mut rows_iter = raw_rows.into_iter().peekable();
    let rows: Vec<AlignedDiffRow> = rows_iter.by_ref().collect();
    let mut i = 0usize;
    while i < n {
        let r = &rows[i];
        if r.kind == "context" && !r.left_text.as_deref().unwrap_or("").trim().is_empty() {
            out.push(r.clone());
            i += 1;
            continue;
        }
        let mut j = i;
        while j < n
            && !(rows[j].kind == "context" && !rows[j].left_text.as_deref().unwrap_or("").trim().is_empty())
        {
            j += 1;
        }
        let island = &rows[i..j];
        i = j;
        let mut lead = 0usize;
        while lead < island.len() && island[lead].kind == "context" {
            out.push(island[lead].clone());
            lead += 1;
        }
        let mut trail = island.len();
        while trail > lead && island[trail - 1].kind == "context" {
            trail -= 1;
        }
        let core = &island[lead..trail];
        if !core.is_empty() {
            let mut old_lines: Vec<NumberedLine> = core
                .iter()
                .filter_map(|cr| match (&cr.left_num, &cr.left_text) {
                    (Some(num), Some(txt)) => Some((*num, txt.clone())),
                    _ => None,
                })
                .collect();
            let mut new_lines: Vec<NumberedLine> = core
                .iter()
                .filter_map(|cr| match (&cr.right_num, &cr.right_text) {
                    (Some(num), Some(txt)) => Some((*num, txt.clone())),
                    _ => None,
                })
                .collect();
            old_lines.sort_by_key(|x| x.0);
            new_lines.sort_by_key(|x| x.0);
            let pairs = align_change_block_lines(&old_lines, &new_lines);
            let any_in_hunk = core.iter().any(|cr| cr.in_diff_hunk);
            out.extend(build_rows_from_pairs(&pairs, char_diff_mode, any_in_hunk, normalize, ignore_punct));
        }
        for row in &island[trail..] {
            out.push(row.clone());
        }
    }
    out
}

fn parse_hunk_header(line: &str) -> Option<(i64, i64, i64, i64, String)> {
    // @@ -<old_start>[,<old_count>] +<new_start>[,<new_count>] @@[context]
    let rest = line.strip_prefix("@@ -")?;
    let plus_idx = rest.find(" +")?;
    let old_part = &rest[..plus_idx];
    let after_plus = &rest[plus_idx + 2..];
    let ctx_idx = after_plus.find(" @@")?;
    let new_part = &after_plus[..ctx_idx];
    let context = after_plus[ctx_idx + 3..].trim().to_string();
    let parse_range = |s: &str| -> Option<(i64, i64)> {
        let mut it = s.split(',');
        let start: i64 = it.next()?.parse().ok()?;
        let count: i64 = match it.next() {
            Some(c) => c.parse().ok()?,
            None => 1,
        };
        Some((start, count))
    };
    let (old_start, old_count) = parse_range(old_part)?;
    let (new_start, new_count) = parse_range(new_part)?;
    Some((old_start, old_count, new_start, new_count, context))
}

struct HunkParseState {
    cur: Option<DiffHunk>,
    del_buf: Vec<NumberedLine>,
    add_buf: Vec<NumberedLine>,
    char_diff_mode: String,
    normalize: String,
    ignore_punct: bool,
}

impl HunkParseState {
    fn flush_changes(&mut self) {
        if self.cur.is_some() && (!self.del_buf.is_empty() || !self.add_buf.is_empty()) {
            let pairs = align_change_block_lines(&self.del_buf, &self.add_buf);
            let new_rows = build_rows_from_pairs(
                &pairs,
                &self.char_diff_mode,
                true,
                &self.normalize,
                self.ignore_punct,
            );
            if let Some(h) = self.cur.as_mut() {
                h.rows.extend(new_rows);
            }
        }
        self.del_buf.clear();
        self.add_buf.clear();
    }

    fn finalize_hunk(&mut self) {
        self.flush_changes();
        if let Some(h) = self.cur.as_mut() {
            if !h.rows.is_empty() {
                let taken = std::mem::take(&mut h.rows);
                h.rows = realign_rows_across_blanks(
                    taken,
                    &self.char_diff_mode.clone(),
                    &self.normalize.clone(),
                    self.ignore_punct,
                );
                match build_inline_flow_rows(&h.rows, &self.char_diff_mode.clone(), &self.normalize.clone(), self.ignore_punct) {
                    Ok(inline) => h.inline_rows = inline,
                    Err(_) => h.inline_rows = Vec::new(),
                }
            }
        }
    }
}

pub fn parse_patch_hunks(
    patch: &str,
    char_diff_mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> Vec<DiffHunk> {
    if patch.is_empty() {
        return Vec::new();
    }
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut st = HunkParseState {
        cur: None,
        del_buf: Vec::new(),
        add_buf: Vec::new(),
        char_diff_mode: char_diff_mode.to_string(),
        normalize: normalize.to_string(),
        ignore_punct,
    };
    let (mut old_ln, mut new_ln) = (0i64, 0i64);
    for raw_line in patch.lines() {
        if let Some((os, oc, ns, nc, context)) = parse_hunk_header(raw_line) {
            st.finalize_hunk();
            if let Some(finished) = st.cur.take() {
                hunks.push(finished);
            }
            old_ln = os;
            new_ln = ns;
            st.cur = Some(DiffHunk {
                header: raw_line.to_string(),
                old_start: os,
                old_count: oc,
                new_start: ns,
                new_count: nc,
                context,
                rows: Vec::new(),
                inline_rows: Vec::new(),
            });
            continue;
        }
        if st.cur.is_none() || raw_line.starts_with('\\') {
            continue;
        }
        if let Some(rest) = raw_line.strip_prefix('-') {
            st.del_buf.push((old_ln, rest.to_string()));
            old_ln += 1;
        } else if let Some(rest) = raw_line.strip_prefix('+') {
            st.add_buf.push((new_ln, rest.to_string()));
            new_ln += 1;
        } else if raw_line.starts_with(' ') || raw_line.is_empty() {
            st.flush_changes();
            let text = if let Some(rest) = raw_line.strip_prefix(' ') { rest.to_string() } else { String::new() };
            let mut row = AlignedDiffRow::new("context", Some(old_ln), Some(new_ln));
            row.left_text = Some(text.clone());
            row.right_text = Some(text);
            row.recompute_segments(char_diff_mode, normalize, ignore_punct);
            if let Some(h) = st.cur.as_mut() {
                h.rows.push(row);
            }
            old_ln += 1;
            new_ln += 1;
        }
    }
    st.finalize_hunk();
    if let Some(finished) = st.cur.take() {
        hunks.push(finished);
    }
    hunks
}

fn unescape_git_path(path: &str) -> String {
    if !path.contains('\\') {
        return path.to_string();
    }
    let mut buf: Vec<u8> = Vec::new();
    let chars: Vec<char> = path.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            let nxt = chars[i + 1];
            let esc = match nxt {
                'n' => Some(10u8),
                'r' => Some(13),
                't' => Some(9),
                '\\' => Some(92),
                '"' => Some(34),
                'a' => Some(7),
                'b' => Some(8),
                'f' => Some(12),
                'v' => Some(11),
                _ => None,
            };
            if let Some(b) = esc {
                buf.push(b);
                i += 2;
                continue;
            }
            if i + 3 < chars.len() {
                let oct: String = chars[i + 1..=i + 3].iter().collect();
                if oct.chars().all(|c| ('0'..='7').contains(&c)) {
                    if let Ok(v) = u32::from_str_radix(&oct, 8) {
                        buf.push(v as u8);
                        i += 4;
                        continue;
                    }
                }
            }
        }
        let mut tmp = [0u8; 4];
        buf.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        i += 1;
    }
    String::from_utf8_lossy(&buf).to_string()
}

fn clean_diff_header_path(raw: &str, prefix: &str) -> String {
    let mut val = raw.trim().to_string();
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        val = unescape_git_path(&val[1..val.len() - 1]);
    } else {
        val = unescape_git_path(&val);
    }
    if !prefix.is_empty() && val.starts_with(prefix) {
        val = val[prefix.len()..].to_string();
    }
    val
}

fn parse_diff_git_header(line: &str) -> Option<(String, String)> {
    // diff --git <a-path> <b-path> with optionally quoted paths.
    fn parse_token<'a>(s: &'a str) -> Option<(String, &'a str)> {
        if let Some(after) = s.strip_prefix('"') {
            let mut idx = 0usize;
            let bytes = after.as_bytes();
            while idx < bytes.len() {
                match bytes[idx] {
                    b'\\' => idx += 2,
                    b'"' => {
                        return Some((format!("\"{}\"", &after[..idx]), &after[idx + 1..]));
                    }
                    _ => idx += 1,
                }
            }
            None
        } else {
            let end = s.find(' ')?;
            Some((s[..end].to_string(), &s[end..]))
        }
    }
    let rest = line.strip_prefix("diff --git ")?;
    let (a_tok, rest2) = parse_token(rest)?;
    let rest2 = rest2.trim_start();
    let (b_tok, rest3) = parse_token(rest2)?;
    let _ = rest3;
    Some((a_tok, b_tok))
}

pub fn parse_full_diff_by_file(diff_text: &str) -> HashMap<String, String> {
    let mut patches: HashMap<String, String> = HashMap::new();
    if diff_text.is_empty() {
        return patches;
    }
    let mut current_paths: Option<(String, String)> = None;
    let mut collecting = false;
    let mut buf: Vec<String> = Vec::new();

    macro_rules! flush_file {
        () => {
            if let Some((a_path, b_path)) = &current_paths {
                if !buf.is_empty() {
                    let patch_str = buf.join("\n");
                    if !b_path.is_empty() {
                        patches.insert(b_path.clone(), patch_str.clone());
                    }
                    if !a_path.is_empty() && a_path != b_path {
                        patches.insert(a_path.clone(), patch_str);
                    }
                }
            }
        };
    }

    for line in diff_text.lines() {
        if line.starts_with("diff --git ") {
            flush_file!();
            current_paths = Some(match parse_diff_git_header(line) {
                Some((qa, qb)) => (
                    clean_diff_header_path(&qa, "a/"),
                    clean_diff_header_path(&qb, "b/"),
                ),
                None => (String::new(), String::new()),
            });
            collecting = false;
            buf = Vec::new();
            continue;
        }
        let Some(paths) = current_paths.clone() else { continue };
        if !collecting {
            if let Some(rest) = line.strip_prefix("rename from ") {
                current_paths = Some((clean_diff_header_path(rest, ""), paths.1.clone()));
            } else if let Some(rest) = line.strip_prefix("rename to ") {
                current_paths = Some((paths.0.clone(), clean_diff_header_path(rest, "")));
            } else if line.starts_with("--- ") && line != "--- /dev/null" {
                current_paths = Some((clean_diff_header_path(&line[4..], "a/"), paths.1.clone()));
            } else if line.starts_with("+++ ") && line != "+++ /dev/null" {
                current_paths = Some((paths.0.clone(), clean_diff_header_path(&line[4..], "b/")));
            }
        }
        if line.starts_with("@@ ") {
            collecting = true;
        }
        if collecting {
            buf.push(line.to_string());
        }
    }
    flush_file!();
    patches
}

/// Split like Python `str.splitlines(keepends=True)` (all Unicode line boundaries).
fn splitlines_keepends(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        cur.push(ch);
        let is_boundary = matches!(ch, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}');
        if ch == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
            cur.push('\n');
            i += 1;
        } else if is_boundary {
            out.push(std::mem::take(&mut cur));
            i += 1;
            continue;
        }
        i += 1;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn splitlines_any(text: &str) -> Vec<String> {
    splitlines_keepends(text)
        .iter()
        .map(|piece| {
            piece
                .trim_end_matches(['\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}'])
                .to_string()
        })
        .collect()
}

fn grouped_opcodes(opcodes: &[Opcode], n: usize) -> Vec<Vec<Opcode>> {
    if opcodes.is_empty() {
        return Vec::new();
    }
    let mut codes: Vec<Opcode> = opcodes.to_vec();
    if codes[0].0 == "equal" {
        let c = codes[0].clone();
        codes[0] = (c.0, c.1.max(c.2.saturating_sub(n)), c.2, c.3.max(c.4.saturating_sub(n)), c.4);
    }
    if codes.last().unwrap().0 == "equal" {
        let c = codes.last().unwrap().clone();
        let last = codes.len() - 1;
        codes[last] = (c.0.clone(), c.1, c.2.min(c.1 + n), c.3, c.4.min(c.3 + n));
    }
    let nn = n + n;
    let mut groups: Vec<Vec<Opcode>> = Vec::new();
    let mut group: Vec<Opcode> = Vec::new();
    for c in codes {
        if c.0 == "equal" && c.2 - c.1 > nn {
            group.push((c.0.clone(), c.1, (c.1 + n).min(c.2), c.3, (c.3 + n).min(c.4)));
            groups.push(std::mem::take(&mut group));
            group.push((c.0.clone(), c.2.saturating_sub(n), c.2, c.4.saturating_sub(n), c.4));
            continue;
        }
        group.push(c);
    }
    if !group.is_empty() && !(group.len() == 1 && group[0].0 == "equal") {
        groups.push(group);
    }
    groups
}

fn format_range_unified(start: usize, stop: usize) -> String {
    let mut beginning = start + 1;
    let length = stop - start;
    if length == 1 {
        return beginning.to_string();
    }
    if length == 0 {
        beginning -= 1;
    }
    format!("{},{}", beginning, length)
}

fn unified_diff_lines(a: &[String], b: &[String], fromfile: &str, tofile: &str, n: usize) -> Vec<String> {
    let sm = SequenceMatcher::new(b);
    let opcodes = sm.opcodes(a, b.len());
    let mut out: Vec<String> = Vec::new();
    let mut started = false;
    for group in grouped_opcodes(&opcodes, n) {
        if !started {
            out.push(format!("--- {}\n", fromfile));
            out.push(format!("+++ {}\n", tofile));
            started = true;
        }
        let first = &group[0];
        let last = &group[group.len() - 1];
        let file1_range = format_range_unified(first.1, last.2);
        let file2_range = format_range_unified(first.3, last.4);
        out.push(format!("@@ -{} +{} @@\n", file1_range, file2_range));
        for (tag, i1, i2, j1, j2) in &group {
            if tag == "equal" {
                for line in &a[*i1..*i2] {
                    out.push(format!(" {}", line));
                }
                continue;
            }
            if tag == "replace" || tag == "delete" {
                for line in &a[*i1..*i2] {
                    out.push(format!("-{}", line));
                }
            }
            if tag == "replace" || tag == "insert" {
                for line in &b[*j1..*j2] {
                    out.push(format!("+{}", line));
                }
            }
        }
    }
    out
}

pub fn build_unified_patch_from_texts(
    base_text: Option<&str>,
    head_text: Option<&str>,
    filename: &str,
    previous_filename: Option<&str>,
    context_lines: usize,
) -> String {
    let base_lines: Vec<String> = match base_text {
        Some(t) => splitlines_keepends(t),
        None => Vec::new(),
    };
    let head_lines: Vec<String> = match head_text {
        Some(t) => splitlines_keepends(t),
        None => Vec::new(),
    };
    let fromfile = format!("a/{}", previous_filename.unwrap_or(filename));
    let tofile = format!("b/{}", filename);
    let diff_lines = unified_diff_lines(&base_lines, &head_lines, &fromfile, &tofile, context_lines);
    if diff_lines.len() <= 2 {
        return String::new();
    }
    diff_lines[2..]
        .iter()
        .map(|ln| ln.trim_end_matches(['\r', '\n']).to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn build_full_file_hunk(
    base_text: Option<&str>,
    head_text: Option<&str>,
    existing_patch: Option<&str>,
    char_diff_mode: &str,
    normalize: &str,
    ignore_punct: bool,
) -> DiffHunk {
    let mut hunk_left: HashSet<i64> = HashSet::new();
    let mut hunk_right: HashSet<i64> = HashSet::new();
    if let Some(patch) = existing_patch {
        if !patch.is_empty() {
            for h in parse_patch_hunks(patch, char_diff_mode, normalize, ignore_punct) {
                for r in &h.rows {
                    if let Some(n) = r.left_num {
                        hunk_left.insert(n);
                    }
                    if let Some(n) = r.right_num {
                        hunk_right.insert(n);
                    }
                }
            }
        }
    }
    let base_lines: Vec<String> = base_text.map(splitlines_any).unwrap_or_default();
    let head_lines: Vec<String> = head_text.map(splitlines_any).unwrap_or_default();
    let mut rows: Vec<AlignedDiffRow> = Vec::new();
    let sm = SequenceMatcher::new(&head_lines);
    for (tag, i1, i2, j1, j2) in sm.opcodes(&base_lines, head_lines.len()) {
        match tag.as_str() {
            "equal" => {
                for k in 0..(i2 - i1) {
                    let di = i1 + k;
                    let aj = j1 + k;
                    let lnum = (di + 1) as i64;
                    let rnum = (aj + 1) as i64;
                    let in_hunk = existing_patch.is_none()
                        || existing_patch == Some("")
                        || hunk_left.contains(&lnum)
                        || hunk_right.contains(&rnum);
                    let mut row = AlignedDiffRow::new("context", Some(lnum), Some(rnum));
                    row.left_text = Some(base_lines[di].clone());
                    row.right_text = Some(head_lines[aj].clone());
                    row.in_diff_hunk = in_hunk;
                    row.recompute_segments(char_diff_mode, normalize, ignore_punct);
                    rows.push(row);
                }
            }
            "delete" => {
                let pairs: Vec<LinePair> = (i1..i2)
                    .map(|di| (Some(((di + 1) as i64, base_lines[di].clone())), None))
                    .collect();
                rows.extend(build_rows_from_pairs(&pairs, char_diff_mode, true, normalize, ignore_punct));
            }
            "insert" => {
                let pairs: Vec<LinePair> = (j1..j2)
                    .map(|aj| (None, Some(((aj + 1) as i64, head_lines[aj].clone()))))
                    .collect();
                rows.extend(build_rows_from_pairs(&pairs, char_diff_mode, true, normalize, ignore_punct));
            }
            _ => {
                let del_lines: Vec<NumberedLine> = (i1..i2)
                    .map(|di| ((di + 1) as i64, base_lines[di].clone()))
                    .collect();
                let add_lines: Vec<NumberedLine> = (j1..j2)
                    .map(|aj| ((aj + 1) as i64, head_lines[aj].clone()))
                    .collect();
                let pairs = align_change_block_lines(&del_lines, &add_lines);
                rows.extend(build_rows_from_pairs(&pairs, char_diff_mode, true, normalize, ignore_punct));
            }
        }
    }
    rows = realign_rows_across_blanks(rows, char_diff_mode, normalize, ignore_punct);
    let inline_rows = build_inline_flow_rows(&rows, char_diff_mode, normalize, ignore_punct).unwrap_or_default();
    DiffHunk {
        header: format!("@@ -1,{} +1,{} @@ (Full File)", base_lines.len(), head_lines.len()),
        old_start: if base_lines.is_empty() { 0 } else { 1 },
        old_count: base_lines.len() as i64,
        new_start: if head_lines.is_empty() { 0 } else { 1 },
        new_count: head_lines.len() as i64,
        context: "Full File".to_string(),
        rows,
        inline_rows,
    }
}

const CONFLICT_HEAD_LABEL: &str = "__DOC_CURATION_PR_HEAD__";
const CONFLICT_ANCESTOR_LABEL: &str = "__DOC_CURATION_MERGE_BASE__";
const CONFLICT_BASE_LABEL: &str = "__DOC_CURATION_BASE_BRANCH__";

fn make_conflict_hunk(
    base_lines: &[String],
    head_lines: &[String],
    ancestor_lines: &[String],
    char_diff_mode: &str,
) -> Value {
    let base_numbered: Vec<NumberedLine> = base_lines
        .iter()
        .enumerate()
        .map(|(i, ln)| ((i + 1) as i64, ln.clone()))
        .collect();
    let head_numbered: Vec<NumberedLine> = head_lines
        .iter()
        .enumerate()
        .map(|(i, ln)| ((i + 1) as i64, ln.clone()))
        .collect();
    let pairs = align_change_block_lines(&base_numbered, &head_numbered);
    let rows = build_rows_from_pairs(&pairs, char_diff_mode, true, "none", false);
    let inline_rows = build_inline_flow_rows(&rows, char_diff_mode, "none", false).unwrap_or_default();
    json!({
        "base_text": base_lines.join("\n"),
        "head_text": head_lines.join("\n"),
        "ancestor_text": ancestor_lines.join("\n"),
        "rows": rows,
        "inline_rows": inline_rows,
    })
}

pub fn extract_three_way_conflicts(
    base_tip_text: &str,
    ancestor_text: &str,
    head_text: &str,
    char_diff_mode: &str,
    max_hunks: usize,
) -> Vec<Value> {
    if base_tip_text == head_text {
        return Vec::new();
    }
    let git_bin = match which_git() {
        Some(p) => p,
        None => return Vec::new(),
    };
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let uniq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let tmpdir: PathBuf = std::env::temp_dir().join(format!("diff_san_conflict_{}_{}", std::process::id(), uniq));
    let _ = std::fs::remove_dir_all(&tmpdir);
    if std::fs::create_dir_all(&tmpdir).is_err() {
        return Vec::new();
    }
    let head_path = tmpdir.join("head.txt");
    let anc_path = tmpdir.join("ancestor.txt");
    let tip_path = tmpdir.join("base_tip.txt");
    let write_ok = std::fs::write(&head_path, head_text).is_ok()
        && std::fs::write(&anc_path, ancestor_text).is_ok()
        && std::fs::write(&tip_path, base_tip_text).is_ok();
    if !write_ok {
        let _ = std::fs::remove_dir_all(&tmpdir);
        return Vec::new();
    }
    let output = Command::new(&git_bin)
        .args([
            "merge-file",
            "-p",
            "--diff3",
            "-L",
            CONFLICT_HEAD_LABEL,
            "-L",
            CONFLICT_ANCESTOR_LABEL,
            "-L",
            CONFLICT_BASE_LABEL,
        ])
        .arg(&head_path)
        .arg(&anc_path)
        .arg(&tip_path)
        .output();
    let _ = std::fs::remove_dir_all(&tmpdir);
    let output = match output {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let code = output.status.code().unwrap_or(-1);
    if code == 0 || code < 0 || code > 127 {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let mut hunks: Vec<Value> = Vec::new();
    #[derive(PartialEq)]
    enum State {
        Normal,
        Head,
        Anc,
        Base,
    }
    let mut state = State::Normal;
    let (mut head_buf, mut anc_buf, mut base_buf): (Vec<String>, Vec<String>, Vec<String>) = (Vec::new(), Vec::new(), Vec::new());
    let head_marker = format!("<<<<<<< {}", CONFLICT_HEAD_LABEL);
    let anc_marker = format!("||||||| {}", CONFLICT_ANCESTOR_LABEL);
    let base_marker = format!(">>>>>>> {}", CONFLICT_BASE_LABEL);
    for line in stdout.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        match state {
            State::Normal => {
                if line == head_marker {
                    state = State::Head;
                    head_buf.clear();
                    anc_buf.clear();
                    base_buf.clear();
                }
            }
            State::Head => {
                if line == anc_marker {
                    state = State::Anc;
                } else if line == "=======" {
                    state = State::Base;
                } else {
                    head_buf.push(line.to_string());
                }
            }
            State::Anc => {
                if line == "=======" {
                    state = State::Base;
                } else {
                    anc_buf.push(line.to_string());
                }
            }
            State::Base => {
                if line == base_marker {
                    hunks.push(make_conflict_hunk(&base_buf, &head_buf, &anc_buf, char_diff_mode));
                    state = State::Normal;
                    if hunks.len() >= max_hunks {
                        break;
                    }
                } else {
                    base_buf.push(line.to_string());
                }
            }
        }
    }
    hunks
}

fn which_git() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join("git");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg_texts(segs: &[Segment], op: &str) -> Vec<String> {
        segs.iter().filter(|s| s.op == op).map(|s| s.text.clone()).collect()
    }

    #[test]
    fn grapheme_diff_keeps_vedic_accents_attached() {
        let lhs = "इमा᳓म् अ᳓रण्या ते᳓जसा";
        let rhs = "इमा᳓म् अर᳓ण्या ते᳓जसा";
        let (lhs_segs, rhs_segs) = compute_char_diff(lhs, rhs, "grapheme", "none", false).unwrap();
        assert_eq!(lhs_segs.iter().map(|s| s.text.as_str()).collect::<String>(), lhs);
        assert_eq!(rhs_segs.iter().map(|s| s.text.as_str()).collect::<String>(), rhs);
        assert_eq!(seg_texts(&lhs_segs, "del"), vec!["अ᳓र"]);
        assert_eq!(seg_texts(&rhs_segs, "ins"), vec!["अर᳓"]);
    }

    #[test]
    fn codepoint_diff_isolates_combining_marks() {
        let (lhs_segs, rhs_segs) =
            compute_char_diff("अ᳓रण्या", "अरण्या", "codepoint", "none", false).unwrap();
        assert_eq!(seg_texts(&lhs_segs, "del"), vec!["\u{1cd3}"]);
        assert!(seg_texts(&rhs_segs, "ins").is_empty());
    }

    #[test]
    fn normalization_and_punctuation() {
        // U+0958 is a composition exclusion: NFC/NFD both yield the decomposed form.
        assert_eq!(apply_normalization("\u{0958}", "nfc").unwrap(), "क\u{093c}");
        assert_eq!(apply_normalization("\u{0958}", "nfd").unwrap(), "क\u{093c}");
        assert_eq!(apply_normalization("क\u{093c}", "nfc").unwrap(), "क\u{093c}");
        assert_eq!(strip_punctuation("राम। (सः)"), "राम सः");
        assert!(apply_normalization("x", "bogus").is_err());
    }

    #[test]
    fn word_diff_basic() {
        let (lhs_segs, rhs_segs) = compute_char_diff("a b c", "a x c", "word", "none", false).unwrap();
        assert_eq!(lhs_segs.iter().map(|s| s.text.as_str()).collect::<String>(), "a b c");
        assert_eq!(rhs_segs.iter().map(|s| s.text.as_str()).collect::<String>(), "a x c");
        assert_eq!(seg_texts(&lhs_segs, "del"), vec!["b"]);
        assert_eq!(seg_texts(&rhs_segs, "ins"), vec!["x"]);
    }

    #[test]
    fn parse_patch_hunks_aligns_modify_pairs() {
        let patch = "@@ -1,2 +1,2 @@\n-old line\n+new line\n context\n";
        let hunks = parse_patch_hunks(patch, "word", "none", false);
        assert_eq!(hunks.len(), 1);
        let kinds: Vec<&str> = hunks[0].rows.iter().map(|r| r.kind.as_str()).collect();
        assert_eq!(kinds, vec!["modify", "context"]);
        assert_eq!(hunks[0].rows[0].left_text.as_deref(), Some("old line"));
        assert_eq!(hunks[0].rows[0].right_text.as_deref(), Some("new line"));
        assert_eq!(hunks[0].rows[1].left_num, Some(2));
    }

    #[test]
    fn line_similarity_matches_difflib_values() {
        assert!((line_similarity("line one", "second") - 0.42857142857142855).abs() < 1e-9);
        assert!((line_similarity("new tail", "brand new") - 0.35294117647058826).abs() < 1e-9);
        assert_eq!(line_similarity("same", "same"), 1.0);
        assert_eq!(line_similarity("  ", " "), 0.04);
    }

    #[test]
    fn unified_patch_roundtrip_shape() {
        let patch = build_unified_patch_from_texts(Some("a\nb\n"), Some("a\nc\n"), "f.md", None, 3);
        assert!(patch.starts_with("@@ -1,2 +1,2 @@"), "got: {}", patch);
        assert!(patch.contains("-b") && patch.contains("+c") && patch.contains(" a"));
        let hunks = parse_patch_hunks(&patch, "word", "none", false);
        assert_eq!(hunks.len(), 1);
    }
}
