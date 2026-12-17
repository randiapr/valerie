// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Unified diff rendering for `edit_file` tool calls (via `similar`) and head+tail truncation for
//! compact tool-output previews, shared between the `ratatui` TUI and plain CLI `render.rs`.

use similar::{ChangeTag, TextDiff};

/// Context lines kept around each changed hunk in an `edit_file` diff.
const DIFF_CONTEXT: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    Context,
    Delete,
    Insert,
    Separator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
}

/// Builds grouped unified diff lines between `old` and `new` with surrounding context.
pub fn unified_diff(old: &str, new: &str) -> Vec<DiffLine> {
    let diff = TextDiff::from_lines(old, new);
    let mut out = Vec::new();
    let groups = diff.grouped_ops(DIFF_CONTEXT);
    for (group_idx, group) in groups.iter().enumerate() {
        if group_idx > 0 {
            out.push(DiffLine {
                kind: DiffKind::Separator,
                old_line: None,
                new_line: None,
                text: "···".to_owned(),
            });
        }
        for op in group {
            for change in diff.iter_changes(op) {
                let kind = match change.tag() {
                    ChangeTag::Equal => DiffKind::Context,
                    ChangeTag::Delete => DiffKind::Delete,
                    ChangeTag::Insert => DiffKind::Insert,
                };
                out.push(DiffLine {
                    kind,
                    old_line: change.old_index().map(|i| i + 1),
                    new_line: change.new_index().map(|i| i + 1),
                    text: change.value().trim_end_matches(['\n', '\r']).to_owned(),
                });
            }
        }
    }
    out
}

/// Extracts `old_string` and `new_string` from an `edit_file` tool call's JSON arguments.
pub fn edit_file_diff(args: &serde_json::Value) -> Option<Vec<DiffLine>> {
    let old = args["old_string"].as_str()?;
    let new = args["new_string"].as_str()?;
    Some(unified_diff(old, new))
}

/// Compact head + tail window of `lines`. When `lines.len() <= head + tail`, returns all lines
/// with `omitted = 0`; otherwise keeps the first `head` and last `tail` lines so compiler errors
/// and test summaries at the bottom remain visible.
pub struct HeadTail<'a> {
    pub head: &'a [&'a str],
    pub omitted: usize,
    pub tail: &'a [&'a str],
}

pub fn head_tail_lines<'a>(lines: &'a [&'a str], head: usize, tail: usize) -> HeadTail<'a> {
    if lines.len() <= head.saturating_add(tail) {
        return HeadTail {
            head: lines,
            omitted: 0,
            tail: &[],
        };
    }
    let tail_start = lines.len().saturating_sub(tail);
    HeadTail {
        head: &lines[..head],
        omitted: tail_start.saturating_sub(head),
        tail: &lines[tail_start..],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_diff_marks_insertions_deletions_and_context() {
        let old = "a\nb\nc\nd\ne\nf\ng\n";
        let new = "a\nb\nC\nd\ne\nf\nG\n";
        let lines = unified_diff(old, new);
        assert!(
            lines
                .iter()
                .any(|l| l.kind == DiffKind::Delete && l.text == "c")
        );
        assert!(
            lines
                .iter()
                .any(|l| l.kind == DiffKind::Insert && l.text == "C")
        );
        assert!(
            lines
                .iter()
                .any(|l| l.kind == DiffKind::Delete && l.text == "g")
        );
        assert!(
            lines
                .iter()
                .any(|l| l.kind == DiffKind::Insert && l.text == "G")
        );
    }

    #[test]
    fn head_tail_preserves_both_ends_and_counts_omitted() {
        let owned: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let ht = head_tail_lines(&refs, 5, 7);
        assert_eq!(ht.head, &["line 1", "line 2", "line 3", "line 4", "line 5"]);
        assert_eq!(ht.omitted, 8);
        assert_eq!(ht.tail.first().copied(), Some("line 14"));
        assert_eq!(ht.tail.last().copied(), Some("line 20"));

        let small = head_tail_lines(&refs[..10], 5, 7);
        assert_eq!(small.omitted, 0);
        assert_eq!(small.head.len(), 10);
        assert!(small.tail.is_empty());
    }
}
