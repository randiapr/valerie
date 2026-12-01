// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Narrowing a retrieved original to the lines a query asks about.

use std::borrow::Cow;

/// Lines of context kept around each matching line.
const CONTEXT: usize = 1;

/// `text`, or only its lines matching `query` (case-insensitive) with a line of context each and
/// a note for every skipped stretch. Multi-word queries match lines containing all words first,
/// falling back to lines containing any word when none match all. A query that matches nothing
/// returns the whole text behind a note saying so.
pub fn narrow<'a>(text: &'a str, query: Option<&str>) -> Cow<'a, str> {
    let terms: Vec<String> = query
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    if terms.is_empty() {
        return Cow::Borrowed(text);
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let lowered: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
    let mark = |require_all: bool| -> Vec<bool> {
        let mut keep = vec![false; lines.len()];
        for (i, lower) in lowered.iter().enumerate() {
            let hit = if require_all {
                terms.iter().all(|t| lower.contains(t.as_str()))
            } else {
                terms.iter().any(|t| lower.contains(t.as_str()))
            };
            if hit {
                let lo = i.saturating_sub(CONTEXT);
                let hi = (i + CONTEXT).min(lines.len() - 1);
                keep[lo..=hi].fill(true);
            }
        }
        keep
    };
    let mut keep = mark(true);
    if !keep.contains(&true) && terms.len() > 1 {
        keep = mark(false);
    }
    if !keep.contains(&true) {
        return Cow::Owned(format!(
            "[no line matches \"{}\"; the full text follows]\n{text}",
            query.unwrap_or_default().trim()
        ));
    }
    let mut out: Vec<Cow<'_, str>> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if keep[i] {
            out.push(Cow::Borrowed(lines[i]));
            i += 1;
        } else {
            let gap = keep[i..].iter().take_while(|k| !**k).count();
            out.push(Cow::Owned(format!("[… {gap} lines skipped …]")));
            i += gap;
        }
    }
    Cow::Owned(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_query_returns_everything() {
        assert_eq!(narrow("a\nb", None), "a\nb");
        assert_eq!(narrow("a\nb", Some("  ")), "a\nb");
    }

    #[test]
    fn keeps_matches_with_context() {
        let text = (0..10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = text.replace("line 5", "line 5 ERROR here");
        assert_eq!(
            narrow(&text, Some("error")),
            "[… 4 lines skipped …]\nline 4\nline 5 ERROR here\nline 6\n[… 3 lines skipped …]"
        );
    }

    #[test]
    fn no_match_says_so() {
        let got = narrow("a\nb", Some("zebra"));
        assert!(got.starts_with("[no line matches \"zebra\""));
        assert!(got.ends_with("a\nb"));
    }

    #[test]
    fn multi_word_query_prefers_all_terms_then_falls_back_to_any() {
        let text =
            "line 0\nerror in foo\nline 2\nline 3\nline 4\nerror E0308 in bar\nline 6\nline 7";
        let exact = narrow(text, Some("error E0308"));
        assert!(exact.contains("error E0308 in bar"), "{exact}");
        assert!(
            !exact.contains("error in foo"),
            "all-terms match should exclude partial-only lines: {exact}"
        );

        let fallback = narrow(text, Some("foo bar"));
        assert!(fallback.contains("error in foo"), "{fallback}");
        assert!(fallback.contains("error E0308 in bar"), "{fallback}");
    }
}
