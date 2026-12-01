// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! What a block looks like, from line statistics alone: no tool names, no format sniffing beyond
//! "does it parse as JSON". All arithmetic is integer (thousandths), so a classification can
//! never drift between runs or platforms.

use std::collections::HashSet;

/// Longer JSON is not parsed just to classify it.
const JSON_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Text on this few non-blank lines, longer than [`DENSE_MIN_CHARS`], is one dense value.
const DENSE_MAX_LINES: u64 = 3;
const DENSE_MIN_CHARS: u64 = 600;
/// Indentation spread (standard deviation, in thousandths of a column) from which text is
/// treated as nested (code, pretty-printed data).
const NESTED_INDENT_SD: u64 = 1_600;
/// Share (thousandths) of lines repeating an earlier line's 10-char prefix from which text is
/// treated as a log of similar records.
const REPETITIVE_PREFIX: u64 = 600;
/// Share (thousandths) of distinct lines from which text is a flat listing.
const FLAT_UNIQUE: u64 = 900;
/// Prefix length compared for [`REPETITIVE_PREFIX`].
const PREFIX_LEN: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// A JSON object or array (minified or pretty-printed).
    Json,
    /// One or a few very long lines that are not JSON (minified code, base64, …).
    Dense,
    /// Strongly indented: code, YAML, pretty-printed data.
    Nested,
    /// Many lines sharing a prefix: logs, test runners, build output.
    Repetitive,
    /// Mostly distinct lines: file listings, search hits.
    Flat,
    /// None of the above.
    Mixed,
}

impl Shape {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Dense => "dense",
            Self::Nested => "nested",
            Self::Repetitive => "repetitive",
            Self::Flat => "flat",
            Self::Mixed => "mixed",
        }
    }
}

/// Line statistics over the non-blank lines of a block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub nonblank: u64,
    pub chars: u64,
    /// Standard deviation of leading whitespace, thousandths of a column.
    pub indent_sd: u64,
    /// Thousandths of lines whose first [`PREFIX_LEN`] chars repeat an earlier line's.
    pub prefix_repeat: u64,
    /// Thousandths of lines that are distinct.
    pub unique: u64,
}

/// Leading whitespace width; a tab counts as four columns.
pub fn indent(line: &str) -> u64 {
    line.chars()
        .take_while(|c| c.is_whitespace())
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

pub fn stats(text: &str) -> Stats {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let n = lines.len() as u64;
    let chars = text.chars().count() as u64;
    if n == 0 {
        return Stats {
            chars,
            ..Stats::default()
        };
    }
    let indents: Vec<u64> = lines.iter().map(|l| indent(l).min(200)).collect();
    let sum: u64 = indents.iter().sum();
    let sum_sq: u64 = indents.iter().map(|i| i * i).sum();
    // Population variance n·Σx² − (Σx)² over n², scaled to thousandths before the root.
    let var_n2 = (n * sum_sq).saturating_sub(sum * sum);
    let indent_sd = isqrt(var_n2.saturating_mul(1_000_000) / (n * n));

    let mut prefixes = HashSet::new();
    let mut repeats = 0u64;
    let mut distinct = HashSet::new();
    for line in &lines {
        let trimmed = line.trim();
        let prefix: String = trimmed.chars().take(PREFIX_LEN).collect();
        if !prefixes.insert(prefix) {
            repeats += 1;
        }
        distinct.insert(trimmed);
    }
    Stats {
        nonblank: n,
        chars,
        indent_sd,
        prefix_repeat: repeats * 1_000 / n,
        unique: distinct.len() as u64 * 1_000 / n,
    }
}

pub fn classify(text: &str, s: &Stats) -> Shape {
    // Check JSON before Dense and Nested: pretty-printed JSON has high indent spread, and
    // outlining it would collapse an array/object to bare brackets instead of showing its schema.
    if looks_like_json(text) {
        return Shape::Json;
    }
    if s.nonblank <= DENSE_MAX_LINES && s.chars > DENSE_MIN_CHARS {
        return Shape::Dense;
    }
    // Checked before Repetitive/Flat: cutting code like a log costs a paging loop to recover.
    if s.indent_sd >= NESTED_INDENT_SD {
        return Shape::Nested;
    }
    if s.prefix_repeat >= REPETITIVE_PREFIX {
        return Shape::Repetitive;
    }
    if s.unique >= FLAT_UNIQUE {
        return Shape::Flat;
    }
    Shape::Mixed
}

fn looks_like_json(text: &str) -> bool {
    let t = text.trim();
    t.len() <= JSON_MAX_BYTES
        && ((t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']')))
        && serde_json::from_str::<serde_json::Value>(t).is_ok()
}

fn isqrt(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    // A float estimate, corrected to the exact floor (float sqrt is correctly rounded, so this
    // is deterministic too).
    let mut x = (n as f64).sqrt() as u64;
    while x * x > n {
        x -= 1;
    }
    while (x + 1) * (x + 1) <= n {
        x += 1;
    }
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(text: &str) -> Shape {
        classify(text, &stats(text))
    }

    #[test]
    fn code_is_nested() {
        let code: String = (0..30)
            .map(|i| format!("fn f{i}() {{\n    if x {{\n        y({i});\n    }}\n}}\n"))
            .collect();
        assert_eq!(shape(&code), Shape::Nested);
    }

    #[test]
    fn logs_are_repetitive() {
        let log: String = (0..80)
            .map(|i| format!("2026-11-27T10:{:02}:00Z INFO request {i} served\n", i % 60))
            .collect();
        assert_eq!(shape(&log), Shape::Repetitive);
    }

    #[test]
    fn listings_are_flat() {
        let ls: String = (0..60).map(|i| format!("{i}_dir/file_{i}.rs\n")).collect();
        assert_eq!(shape(&ls), Shape::Flat);
    }

    #[test]
    fn json_and_dense() {
        let json = serde_json::to_string(
            &(0..100)
                .map(|i| serde_json::json!({"id": i, "name": format!("item {i}")}))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(shape(&json), Shape::Json);
        let pretty = serde_json::to_string_pretty(
            &(0..100)
                .map(|i| serde_json::json!({"id": i, "name": format!("item {i}")}))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(shape(&pretty), Shape::Json);
        assert_eq!(shape(&"QUJD".repeat(400)), Shape::Dense);
    }

    #[test]
    fn integer_sqrt_is_exact() {
        for n in [
            0,
            1,
            2,
            3,
            4,
            15,
            16,
            17,
            999_999,
            1_000_000,
            u64::from(u32::MAX),
        ] {
            let r = isqrt(n);
            assert!(r * r <= n && (r + 1) * (r + 1) > n, "{n}");
        }
    }
}
