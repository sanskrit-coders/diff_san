//! Shared data types mirroring `pull_requests_san.models` diff shapes.
//!
//! Field order and JSON keys intentionally match the Python dataclasses so
//! the existing JavaScript frontends consume Rust payloads unchanged.

use serde::{Deserialize, Serialize};

use crate::diff::{apply_normalization, compute_char_diff, strip_punctuation};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub op: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_segments: Option<Vec<Segment>>,
}

impl Segment {
    pub fn new(op: &str, text: &str) -> Self {
        Segment { op: op.to_string(), sub_segments: None, text: text.to_string() }
    }
    pub fn eq(text: &str) -> Self {
        Self::new("eq", text)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignedDiffRow {
    pub kind: String,
    pub left_num: Option<i64>,
    pub right_num: Option<i64>,
    pub left_text: Option<String>,
    pub right_text: Option<String>,
    #[serde(default)]
    pub lhs_segments: Vec<Segment>,
    #[serde(default)]
    pub rhs_segments: Vec<Segment>,
    #[serde(default = "default_true")]
    pub in_diff_hunk: bool,
}

fn default_true() -> bool {
    true
}

impl AlignedDiffRow {
    pub fn new(kind: &str, left_num: Option<i64>, right_num: Option<i64>) -> Self {
        AlignedDiffRow {
            kind: kind.to_string(),
            left_num,
            right_num,
            left_text: None,
            right_text: None,
            lhs_segments: Vec::new(),
            rhs_segments: Vec::new(),
            in_diff_hunk: true,
        }
    }

    pub fn recompute_segments(&mut self, mode: &str, normalize: &str, ignore_punct: bool) {
        let norm = |t: &str| apply_normalization(t, normalize).unwrap_or_else(|_| t.to_string());
        if self.left_text.is_some() && self.right_text.is_some() {
            let left_text = self.left_text.clone().unwrap();
            let right_text = self.right_text.clone().unwrap();
            let mut l_cmp = norm(&left_text);
            let mut r_cmp = norm(&right_text);
            if ignore_punct {
                l_cmp = strip_punctuation(&l_cmp);
                r_cmp = strip_punctuation(&r_cmp);
            }
            if l_cmp == r_cmp {
                self.kind = "context".to_string();
                let txt_l = norm(&left_text);
                let txt_r = norm(&right_text);
                self.lhs_segments = if txt_l.is_empty() { Vec::new() } else { vec![Segment::eq(&txt_l)] };
                self.rhs_segments = if txt_r.is_empty() { Vec::new() } else { vec![Segment::eq(&txt_r)] };
            } else {
                self.kind = "modify".to_string();
                let (lhs, rhs) = compute_char_diff(&left_text, &right_text, mode, normalize, ignore_punct)
                    .unwrap_or_default();
                self.lhs_segments = lhs;
                self.rhs_segments = rhs;
            }
        } else if self.kind == "del" {
            let txt = norm(self.left_text.as_deref().unwrap_or(""));
            self.lhs_segments = if txt.is_empty() { Vec::new() } else { vec![Segment::new("del", &txt)] };
            self.rhs_segments = Vec::new();
        } else if self.kind == "add" {
            let txt = norm(self.right_text.as_deref().unwrap_or(""));
            self.lhs_segments = Vec::new();
            self.rhs_segments = if txt.is_empty() { Vec::new() } else { vec![Segment::new("ins", &txt)] };
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: i64,
    pub old_count: i64,
    pub new_start: i64,
    pub new_count: i64,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub rows: Vec<AlignedDiffRow>,
    #[serde(default)]
    pub inline_rows: Vec<serde_json::Value>,
}
