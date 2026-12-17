// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Rendering a shortened preview of a block. One strategy per [`Shape`], each a deterministic
//! function of the text: no model, no randomness, no clock.
//!
//! - a repeat pass first folds runs of near-identical lines; if that alone gets the block under
//!   the floor, nothing is cut;
//! - `outline` (nested text) keeps the outermost lines and the lines that open a block;
//! - `head-tail` (logs, listings, everything else) keeps the start, the end and the lines in
//!   between that look like errors or warnings;
//! - `json` describes a JSON value's structure with its first items;
//! - `char-window` (one dense line) keeps the first and last characters.
//!
//! Every cut is replaced by an elision note saying how much went, so the model knows the block
//! is incomplete (and the marker after it says how to get the rest).

use std::borrow::Cow;

use serde_json::Value;

use super::shape::{Shape, indent};
use super::tokens::estimate;

/// Lines kept from the start and end by `head-tail`.
const HEAD_LINES: usize = 20;
const TAIL_LINES: usize = 20;
/// Lines kept from the middle by `head-tail` because they look like errors or warnings.
const MAX_SIGNAL_LINES: usize = 24;
/// Words that make a line worth keeping from the middle of a log (matched lowercase).
const SIGNALS: [&str; 18] = [
    "error",
    "fail",
    "panic",
    "fatal",
    "critical",
    "severe",
    "emerg",
    "exception",
    "traceback",
    "warning",
    "denied",
    "not found",
    "cannot find",
    "assert",
    "abort",
    "[stderr]",
    "timed out",
    "timeout",
];
/// Lines `outline` may keep before it gives up in favour of `head-tail`.
const OUTLINE_MAX_LINES: usize = 60;
/// Deepest indentation (columns past the outermost level) an `outline` keeps block openers at.
const OUTLINE_MAX_DEPTH: u64 = 8;
/// A gap shorter than this is kept verbatim: a note would cost as much as the lines.
const MIN_GAP: usize = 3;
/// Characters `char-window` keeps from the start and end.
const HEAD_CHARS: usize = 600;
const TAIL_CHARS: usize = 300;
/// Budget for a JSON skeleton.
const JSON_MAX_CHARS: usize = 1_200;
/// Characters of a string value a JSON skeleton shows.
const JSON_STRING_CHARS: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub body: String,
    pub strategy: &'static str,
}

/// A preview of `text` (already normalized), or `None` when no strategy shortens it.
pub fn render(text: &str, shape: Shape, floor_tokens: u64) -> Option<Rendered> {
    let (lines, folded) = fold_similar(text);
    if folded {
        let body = lines.join("\n");
        if estimate(&body) < floor_tokens {
            return Some(Rendered {
                body,
                strategy: "fold",
            });
        }
    }
    let line_based = |lines: &[String]| head_tail(lines).map(|b| (b, "head-tail"));
    let picked = match shape {
        Shape::Json => json_skeleton(text).map(|b| (b, "json")),
        Shape::Dense => None,
        Shape::Nested => outline(&lines)
            .map(|b| (b, "outline"))
            .or_else(|| line_based(&lines)),
        Shape::Repetitive | Shape::Flat | Shape::Mixed => line_based(&lines),
    };
    picked
        .or_else(|| char_window(text).map(|b| (b, "char-window")))
        .map(|(body, strategy)| Rendered { body, strategy })
}

/// Runs of 3+ lines that are equal once trimmed become the first line plus a count.
fn fold_similar(text: &str) -> (Vec<String>, bool) {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut folded = false;
    let mut i = 0;
    while i < lines.len() {
        let key = lines[i].trim();
        let run = lines[i..]
            .iter()
            .take_while(|l| !key.is_empty() && l.trim() == key)
            .count()
            .max(1);
        out.push(lines[i].to_owned());
        if run >= MIN_GAP {
            out.push(format!("[… {} more identical lines …]", run - 1));
            folded = true;
        } else {
            out.extend(lines[i + 1..i + run].iter().map(|l| (*l).to_owned()));
        }
        i += run;
    }
    (out, folded)
}

/// Joins the kept lines, replacing each gap of [`MIN_GAP`]+ dropped lines with a note. Returns
/// `None` when nothing was dropped.
fn assemble(lines: &[String], keep: &[bool]) -> Option<String> {
    let mut out: Vec<Cow<'_, str>> = Vec::new();
    let mut elided_any = false;
    let mut i = 0;
    while i < lines.len() {
        if keep[i] {
            out.push(Cow::Borrowed(&lines[i]));
            i += 1;
            continue;
        }
        let gap = keep[i..].iter().take_while(|k| !**k).count();
        if gap < MIN_GAP {
            out.extend(lines[i..i + gap].iter().map(|l| Cow::Borrowed(l.as_str())));
        } else {
            out.push(Cow::Owned(format!("[… {gap} lines elided …]")));
            elided_any = true;
        }
        i += gap;
    }
    elided_any.then(|| out.join("\n"))
}

fn is_signal(line: &str) -> bool {
    let lower = line.to_lowercase();
    SIGNALS.iter().any(|s| lower.contains(s))
}

/// The first and last lines, plus error-looking lines from the middle.
fn head_tail(lines: &[String]) -> Option<String> {
    if lines.len() <= HEAD_LINES + TAIL_LINES + MIN_GAP {
        return None;
    }
    let tail_start = lines.len() - TAIL_LINES;
    let mut keep = vec![false; lines.len()];
    keep[..HEAD_LINES].fill(true);
    keep[tail_start..].fill(true);
    let mut signals = 0;
    for (i, line) in lines.iter().enumerate().take(tail_start).skip(HEAD_LINES) {
        if signals >= MAX_SIGNAL_LINES {
            break;
        }
        if is_signal(line) {
            keep[i] = true;
            signals += 1;
            // Keep one trailing context line (e.g. a file:line pointer or assertion diff)
            // when it isn't blank and we still have budget.
            if signals < MAX_SIGNAL_LINES
                && i + 1 < tail_start
                && !lines[i + 1].trim().is_empty()
                && !keep[i + 1]
            {
                keep[i + 1] = true;
                signals += 1;
            }
        }
    }
    assemble(lines, &keep)
}

/// The outermost lines, plus the lines that open a more indented block.
fn outline(lines: &[String]) -> Option<String> {
    let indents: Vec<Option<u64>> = lines
        .iter()
        .map(|l| (!l.trim().is_empty()).then(|| indent(l)))
        .collect();
    let base = indents.iter().flatten().min().copied()?;
    let next_deeper = |i: usize, own: u64| {
        indents[i + 1..]
            .iter()
            .flatten()
            .next()
            .is_some_and(|next| *next > own)
    };
    // Ever tighter: openers down to OUTLINE_MAX_DEPTH plus every outermost line; every outermost
    // line; only the outermost lines that open a block (`fn …`, `class …`, `- name:`).
    let mask = |max_depth: u64, all_outermost: bool| -> Vec<bool> {
        (0..lines.len())
            .map(|i| match indents[i] {
                Some(own) if own == base => all_outermost || next_deeper(i, own),
                Some(own) => own <= base + max_depth && next_deeper(i, own),
                None => false,
            })
            .collect()
    };
    let cap = OUTLINE_MAX_LINES.max(lines.len() / 4);
    [(OUTLINE_MAX_DEPTH, true), (0, true), (0, false)]
        .into_iter()
        .map(|(depth, all)| mask(depth, all))
        .find(|keep| (1..=cap).contains(&keep.iter().filter(|k| **k).count()))
        .and_then(|keep| assemble(lines, &keep))
}

/// The first and last characters of one long value.
fn char_window(text: &str) -> Option<String> {
    let total = text.chars().count();
    if total <= HEAD_CHARS + TAIL_CHARS + 64 {
        return None;
    }
    let head_end = text
        .char_indices()
        .nth(HEAD_CHARS)
        .map_or(text.len(), |(i, _)| i);
    let tail_start = text
        .char_indices()
        .nth(total - TAIL_CHARS)
        .map_or(text.len(), |(i, _)| i);
    let elided = total - HEAD_CHARS - TAIL_CHARS;
    Some(format!(
        "{}\n[… {elided} chars elided …]\n{}",
        &text[..head_end],
        &text[tail_start..]
    ))
}

/// A JSON value's structure: sizes, keys and the first item of each array.
fn json_skeleton(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    let kind = match &value {
        Value::Array(a) => format!("JSON array of {} items", a.len()),
        Value::Object(o) => format!("JSON object with {} keys", o.len()),
        _ => return None,
    };
    let mut out = String::new();
    skeleton(&value, 0, &mut out);
    if out.chars().count() > JSON_MAX_CHARS {
        out = out.chars().take(JSON_MAX_CHARS).collect();
        out.push_str(" …");
    }
    Some(format!(
        "[{kind}, {} chars; structure with first items:]\n{out}",
        text.chars().count()
    ))
}

fn skeleton(v: &Value, depth: usize, out: &mut String) {
    if out.len() > JSON_MAX_CHARS {
        return;
    }
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => out.push_str(&v.to_string()),
        Value::String(s) => {
            let n = s.chars().count();
            if n <= JSON_STRING_CHARS {
                out.push_str(&Value::String(s.clone()).to_string());
            } else {
                let head: String = s.chars().take(JSON_STRING_CHARS).collect();
                let quoted = Value::String(head).to_string();
                out.push_str(&quoted[..quoted.len() - 1]);
                out.push_str(&format!("…\" ({n} chars)"));
            }
        }
        Value::Array(a) if a.is_empty() => out.push_str("[]"),
        Value::Array(a) if depth >= 2 => out.push_str(&format!("[{} items]", a.len())),
        Value::Array(a) => {
            out.push_str(&format!("[{} × ", a.len()));
            skeleton(&a[0], depth + 1, out);
            out.push(']');
        }
        Value::Object(o) if o.is_empty() => out.push_str("{}"),
        Value::Object(o) if depth >= 2 => out.push_str(&format!("{{{} keys}}", o.len())),
        Value::Object(o) => {
            out.push('{');
            for (i, (k, v)) in o.iter().enumerate() {
                if out.len() > JSON_MAX_CHARS {
                    out.push_str(&format!(", … {} more keys", o.len() - i));
                    break;
                }
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(k);
                out.push_str(": ");
                skeleton(v, depth + 1, out);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::marker::SIGNATURE;
    use crate::engine::shape::{classify, stats};

    fn rendered(text: &str) -> Rendered {
        let shape = classify(text, &stats(text));
        render(text, shape, 10).expect("shortened")
    }

    #[test]
    fn head_tail_keeps_errors_from_the_middle() {
        let mut lines: Vec<String> = (0..200).map(|i| format!("test case_{i} ... ok")).collect();
        lines[97] = "test case_97 ... FAILED: assertion failed at src/lib.rs:12".into();
        lines[98] = "  left: 1, right: 2".into();
        let r = rendered(&lines.join("\n"));
        assert_eq!(r.strategy, "head-tail");
        assert!(r.body.starts_with("test case_0 ... ok\n"));
        assert!(r.body.contains("FAILED: assertion failed"));
        assert!(
            r.body.contains("left: 1, right: 2"),
            "trailing error context kept"
        );
        assert!(r.body.contains("[… 77 lines elided …]"), "{}", r.body);
        assert!(r.body.contains("test case_180 ... ok"), "20-line tail kept");
        assert!(r.body.ends_with("test case_199 ... ok"));
    }

    #[test]
    fn head_tail_keeps_extended_severity_and_timeout_signals() {
        let mut lines: Vec<String> = (0..200)
            .map(|i| format!("2026-12-17T10:00:{:02}Z INFO worker tick {i}", i % 60))
            .collect();
        lines[60] = "2026-12-17T10:01:00Z CRITICAL: disk pool full".into();
        lines[90] = "2026-12-17T10:01:30Z SEVERE: replica checksum mismatch".into();
        lines[120] = "2026-12-17T10:02:00Z EMERG: kernel watchdog triggered".into();
        lines[150] = "2026-12-17T10:02:30Z upstream request timeout after 30s".into();
        let r = rendered(&lines.join("\n"));
        assert_eq!(r.strategy, "head-tail");
        assert!(r.body.contains("CRITICAL: disk pool full"), "{}", r.body);
        assert!(
            r.body.contains("SEVERE: replica checksum mismatch"),
            "{}",
            r.body
        );
        assert!(
            r.body.contains("EMERG: kernel watchdog triggered"),
            "{}",
            r.body
        );
        assert!(
            r.body.contains("upstream request timeout after 30s"),
            "{}",
            r.body
        );
    }

    #[test]
    fn outline_keeps_definitions() {
        let code: String = (0..40)
            .map(|i| format!("fn item_{i}(x: u32) -> u32 {{\n    let y = x + {i};\n    if y > 2 {{\n        return y * 2;\n    }}\n    y\n}}\n"))
            .collect();
        let r = rendered(&code);
        assert_eq!(r.strategy, "outline", "{}", r.body);
        assert!(r.body.contains("fn item_0(x: u32) -> u32 {"));
        assert!(r.body.contains("fn item_39(x: u32) -> u32 {"));
        assert!(!r.body.contains("return y * 2;"));
    }

    #[test]
    fn repeated_lines_fold_before_anything_is_cut() {
        let text = format!("start\n{}\nend", vec!["  Downloading crate"; 50].join("\n"));
        let shape = classify(&text, &stats(&text));
        let r = render(&text, shape, 1_000).unwrap();
        assert_eq!(r.strategy, "fold");
        assert_eq!(
            r.body,
            "start\n  Downloading crate\n[… 49 more identical lines …]\nend"
        );
    }

    #[test]
    fn json_and_dense_values() {
        let json = serde_json::to_string(
            &(0..200)
                .map(|i| serde_json::json!({"id": i, "name": format!("item number {i}"), "tags": ["a", "b"]}))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let r = rendered(&json);
        assert_eq!(r.strategy, "json");
        assert!(r.body.starts_with("[JSON array of 200 items"), "{}", r.body);
        assert!(
            r.body
                .contains("[200 × {id: 0, name: \"item number 0\", tags: [2 items]}]"),
            "{}",
            r.body
        );

        let dense = "QUJD".repeat(500);
        let r = rendered(&dense);
        assert_eq!(r.strategy, "char-window");
        assert!(r.body.contains("[… 1100 chars elided …]"));
    }

    #[test]
    fn small_inputs_are_not_rendered() {
        let text = "a\nb\nc";
        assert_eq!(render(text, classify(text, &stats(text)), 1), None);
    }

    #[test]
    fn notes_never_look_like_a_marker() {
        let text: String = (0..300).map(|i| format!("line {i}\n")).collect();
        assert!(!rendered(&text).body.contains(SIGNATURE));
    }
}
