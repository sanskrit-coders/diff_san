//! PR data models mirroring `pull_requests_san/models.py` JSON shapes.
//! (`AlignedDiffRow`/`DiffHunk` live in the shared crate.)

use diff_san_shared::diff::build_inline_flow_rows;
use diff_san_shared::models::{AlignedDiffRow, DiffHunk};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PullRequestSummary {
    pub owner: String,
    pub repo: String,
    pub repo_full_name: String,
    pub number: i64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
    pub author: String,
    pub created_at: String,
    pub updated_at: String,
    pub base_ref: String,
    pub base_sha: String,
    pub head_ref: String,
    pub head_sha: String,
    pub head_repo_full_name: String,
    pub additions: i64,
    pub deletions: i64,
    pub changed_files: i64,
    pub review_decision: Option<String>,
    pub merged: bool,
    pub mergeable: Option<bool>,
    pub mergeable_state: String,
    pub comment_count: i64,
    pub thread_count: i64,
    pub unresolved_comment_count: i64,
    #[serde(default)]
    pub github_pending_comment_count: i64,
}

impl Default for PullRequestSummary {
    fn default() -> Self {
        PullRequestSummary {
            owner: String::new(),
            repo: String::new(),
            repo_full_name: String::new(),
            number: 0,
            title: String::new(),
            url: String::new(),
            state: String::new(),
            is_draft: false,
            author: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
            base_ref: String::new(),
            base_sha: String::new(),
            head_ref: String::new(),
            head_sha: String::new(),
            head_repo_full_name: String::new(),
            additions: 0,
            deletions: 0,
            changed_files: 0,
            review_decision: None,
            merged: false,
            mergeable: None,
            mergeable_state: String::new(),
            comment_count: 0,
            thread_count: 0,
            unresolved_comment_count: 0,
            github_pending_comment_count: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReviewComment {
    pub id: i64,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub updated_at: String,
    pub url: String,
    pub in_reply_to_id: Option<i64>,
    #[serde(default)]
    pub is_pending: bool,
    #[serde(skip)]
    pub node_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PullRequestCommit {
    pub sha: String,
    pub short_sha: String,
    pub title: String,
    pub message: String,
    pub author: String,
    pub committed_at: String,
    pub url: String,
    pub parents: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReviewThread {
    pub id: String,
    pub path: String,
    pub line: Option<i64>,
    pub original_line: Option<i64>,
    pub side: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    #[serde(default)]
    pub is_pending: bool,
    pub comments: Vec<ReviewComment>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PullRequestFileDiff {
    pub filename: String,
    pub status: String,
    pub additions: i64,
    pub deletions: i64,
    pub changes: i64,
    pub previous_filename: Option<String>,
    pub sha: String,
    pub patch: Option<String>,
    pub is_binary: bool,
    pub is_full_file: bool,
    pub local_file_path: Option<String>,
    pub hunks: Vec<DiffHunk>,
}

impl PullRequestFileDiff {
    pub fn recompute_diff_mode(&mut self, mode: &str, normalize: &str, ignore_punct: bool) {
        for h in self.hunks.iter_mut() {
            for r in h.rows.iter_mut() {
                r.recompute_segments(mode, normalize, ignore_punct);
            }
            h.inline_rows = build_inline_flow_rows(&h.rows, mode, normalize, ignore_punct).unwrap_or_default();
        }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "filename": self.filename,
            "status": self.status,
            "additions": self.additions,
            "deletions": self.deletions,
            "changes": self.changes,
            "previous_filename": self.previous_filename,
            "sha": self.sha,
            "has_patch": self.patch.is_some(),
            "is_binary": self.is_binary,
            "is_full_file": self.is_full_file,
            "local_file_path": self.local_file_path,
            "hunks": self.hunks,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PullRequestDetail {
    pub summary: PullRequestSummary,
    pub body: String,
    pub commits_count: i64,
    pub merged: bool,
    pub mergeable: Option<bool>,
    pub mergeable_state: String,
    pub rebaseable: Option<bool>,
    pub behind_by: Option<i64>,
    pub ahead_by: Option<i64>,
    pub conflicts: Vec<Value>,
    pub char_diff_mode: String,
    pub normalize: String,
    pub ignore_punct: bool,
    pub commits: Vec<PullRequestCommit>,
    pub files: Vec<PullRequestFileDiff>,
    pub issue_comments: Vec<ReviewComment>,
    pub reviews: Vec<Value>,
    pub review_threads: Vec<ReviewThread>,
}

impl PullRequestDetail {
    pub fn recompute_diff_mode(&mut self, mode: &str, normalize: &str, ignore_punct: bool) {
        self.char_diff_mode = mode.to_string();
        self.normalize = normalize.to_string();
        self.ignore_punct = ignore_punct;
        for f in self.files.iter_mut() {
            f.recompute_diff_mode(mode, normalize, ignore_punct);
        }
        for conf in self.conflicts.iter_mut() {
            let Some(hunks) = conf.get_mut("hunks").and_then(|v| v.as_array_mut()) else { continue };
            for hunk in hunks.iter_mut() {
                let Some(rows) = hunk.get("rows").and_then(|v| v.as_array()).cloned() else { continue };
                let mut row_objs: Vec<AlignedDiffRow> = Vec::new();
                let mut new_rows: Vec<Value> = Vec::new();
                for row in &rows {
                    let left_text = row.get("left_text").and_then(|v| v.as_str()).map(|s| s.to_string());
                    let right_text = row.get("right_text").and_then(|v| v.as_str()).map(|s| s.to_string());
                    if left_text.is_some() && right_text.is_some() {
                        let mut tmp = AlignedDiffRow::new(
                            row.get("kind").and_then(|v| v.as_str()).unwrap_or("modify"),
                            row.get("left_num").and_then(|v| v.as_i64()),
                            row.get("right_num").and_then(|v| v.as_i64()),
                        );
                        tmp.left_text = left_text;
                        tmp.right_text = right_text;
                        tmp.in_diff_hunk = row.get("in_diff_hunk").and_then(|v| v.as_bool()).unwrap_or(true);
                        tmp.recompute_segments(mode, normalize, ignore_punct);
                        let mut new_row = row.clone();
                        if let Some(obj) = new_row.as_object_mut() {
                            obj.insert("kind".to_string(), json!(tmp.kind));
                            obj.insert("lhs_segments".to_string(), serde_json::to_value(&tmp.lhs_segments).unwrap_or(json!([])));
                            obj.insert("rhs_segments".to_string(), serde_json::to_value(&tmp.rhs_segments).unwrap_or(json!([])));
                        }
                        new_rows.push(new_row);
                        row_objs.push(tmp);
                    } else {
                        let mut tmp = AlignedDiffRow::new(
                            row.get("kind").and_then(|v| v.as_str()).unwrap_or("modify"),
                            row.get("left_num").and_then(|v| v.as_i64()),
                            row.get("right_num").and_then(|v| v.as_i64()),
                        );
                        tmp.left_text = left_text;
                        tmp.right_text = right_text;
                        tmp.lhs_segments = serde_json::from_value(row.get("lhs_segments").cloned().unwrap_or(json!([]))).unwrap_or_default();
                        tmp.rhs_segments = serde_json::from_value(row.get("rhs_segments").cloned().unwrap_or(json!([]))).unwrap_or_default();
                        tmp.in_diff_hunk = row.get("in_diff_hunk").and_then(|v| v.as_bool()).unwrap_or(true);
                        new_rows.push(row.clone());
                        row_objs.push(tmp);
                    }
                }
                if let Some(obj) = hunk.as_object_mut() {
                    obj.insert("rows".to_string(), Value::Array(new_rows));
                    obj.insert(
                        "inline_rows".to_string(),
                        Value::Array(build_inline_flow_rows(&row_objs, mode, normalize, ignore_punct).unwrap_or_default()),
                    );
                }
            }
        }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "summary": self.summary,
            "body": self.body,
            "commits_count": self.commits_count,
            "merged": self.merged,
            "mergeable": self.mergeable,
            "mergeable_state": self.mergeable_state,
            "rebaseable": self.rebaseable,
            "behind_by": self.behind_by,
            "ahead_by": self.ahead_by,
            "conflicts": self.conflicts,
            "char_diff_mode": self.char_diff_mode,
            "normalize": self.normalize,
            "ignore_punct": self.ignore_punct,
            "commits": self.commits,
            "files": self.files.iter().map(|f| f.to_value()).collect::<Vec<_>>(),
            "issue_comments": self.issue_comments,
            "reviews": self.reviews,
            "review_threads": self.review_threads,
        })
    }
}

pub fn count_unresolved_comments_in_threads(threads: &[ReviewThread]) -> i64 {
    threads.iter().filter(|t| !t.is_resolved).map(|t| t.comments.len() as i64).sum()
}
