// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Normalization: drop bytes no reader ever sees, and fold runs of repeated lines.
//!
//! [`clean`] is lossless for a reader: it turns CRLF into LF, keeps only the last redraw of a
//! carriage-return progress line, strips ANSI CSI/OSC escape sequences and trailing whitespace.
//! [`normalize`] also folds 3+ identical adjacent lines into one line plus a count. Both are pure
//! and idempotent (`f(f(x)) == f(x)`), so a block normalizes the same way on every turn.

use std::borrow::Cow;

/// Shorter text is left alone: there is too little to gain to risk touching it.
pub const MIN_CHARS: usize = 400;
/// Repeats of a line this short (trimmed) are kept: blank-ish separators and tiny tokens read
/// better as they are.
const MIN_FOLD_LEN: usize = 8;
/// A run is folded from this many identical lines on.
const MIN_FOLD_RUN: usize = 3;

/// [`clean`] plus folding of repeated lines, for text of at least [`MIN_CHARS`].
pub fn normalize(text: &str) -> Cow<'_, str> {
    if text.len() < MIN_CHARS {
        return Cow::Borrowed(text);
    }
    match clean(text) {
        Cow::Borrowed(t) => fold_repeats(t),
        Cow::Owned(t) => Cow::Owned(fold_repeats(&t).into_owned()),
    }
}

/// CRLF → LF, last carriage-return redraw only, no ANSI escapes, no trailing whitespace.
pub fn clean(text: &str) -> Cow<'_, str> {
    if !needs_cleaning(text) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        // A progress bar redraws itself with `\r`: keep the last non-blank visible state so a
        // trailing `\r` or clear-line sequence (`\r\x1b[K`) does not erase the completed line.
        let cleaned = if line.contains('\r') {
            line.rsplit('\r')
                .map(|seg| strip_ansi(seg).into_owned())
                .find(|s| !s.trim().is_empty())
                .unwrap_or_default()
        } else {
            strip_ansi(line).into_owned()
        };
        out.push_str(cleaned.trim_end());
    }
    Cow::Owned(out)
}

fn needs_cleaning(text: &str) -> bool {
    text.contains(['\r', '\u{1b}'])
        || text
            .split('\n')
            .any(|l| l.ends_with(|c: char| c.is_whitespace()))
}

/// Removes CSI (`ESC [ … final`) and OSC (`ESC ] … BEL` or `ESC ] … ESC \`) sequences. Other
/// escapes are left as they are.
fn strip_ansi(line: &str) -> Cow<'_, str> {
    if !line.contains('\u{1b}') {
        return Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                // Parameter and intermediate bytes, then one final byte in @..=~.
                for f in chars.by_ref() {
                    if ('@'..='~').contains(&f) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(f) = chars.next() {
                    if f == '\u{7}' {
                        break;
                    }
                    if f == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Folds runs of [`MIN_FOLD_RUN`]+ identical lines into `line [×N]`.
fn fold_repeats(text: &str) -> Cow<'_, str> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<Cow<'_, str>> = Vec::with_capacity(lines.len());
    let mut folded = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let run = lines[i..].iter().take_while(|l| **l == line).count();
        if run >= MIN_FOLD_RUN && line.trim().len() >= MIN_FOLD_LEN {
            out.push(Cow::Owned(format!("{line} [×{run}]")));
            folded = true;
        } else {
            out.extend(lines[i..i + run].iter().map(|l| Cow::Borrowed(*l)));
        }
        i += run;
    }
    if folded {
        Cow::Owned(out.join("\n"))
    } else {
        Cow::Borrowed(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long(s: &str) -> String {
        // Pad past MIN_CHARS with distinct lines.
        let mut out = s.to_owned();
        for i in 0..40 {
            out.push_str(&format!("\npadding line number {i}"));
        }
        out
    }

    #[test]
    fn short_text_is_untouched() {
        let s = "\u{1b}[31mred\u{1b}[0m\r\nsame same same\nsame same same\nsame same same";
        assert!(matches!(normalize(s), Cow::Borrowed(_)));
    }

    #[test]
    fn strips_ansi_crlf_redraws_and_trailing_space() {
        let s = long(
            "\u{1b}[1;32mok\u{1b}[0m   \r\n10%\r55%\r100%\n\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{1b}\\ done",
        );
        let n = normalize(&s);
        assert!(n.starts_with("ok\n100%\nlink done\n"), "{n}");
        assert!(!n.contains(['\u{1b}', '\r']));
    }

    #[test]
    fn crlf_lines_are_not_emptied() {
        let s = long("first line\r\nsecond line\r\nthird line");
        assert!(normalize(&s).starts_with("first line\nsecond line\nthird line\n"));
    }

    #[test]
    fn trailing_cr_or_clear_line_does_not_erase_progress() {
        let s = long("10%\r50%\r100%\r\r\nDownloading\rDone\r\u{1b}[K\n   \r   ");
        let n = normalize(&s);
        assert!(n.starts_with("100%\nDone\n\n"), "{n}");
        assert!(!n.contains(['\u{1b}', '\r']));
        assert_eq!(normalize(&n), n);
    }

    #[test]
    fn folds_runs_of_three_or_more_long_lines() {
        let s = long(
            "Compiling foo\nCompiling foo\nCompiling foo\nCompiling foo\nok\nok\nok\nab cd ef gh\nab cd ef gh",
        );
        let n = normalize(&s);
        assert!(
            n.starts_with("Compiling foo [×4]\nok\nok\nok\nab cd ef gh\nab cd ef gh\n"),
            "{n}"
        );
    }

    #[test]
    fn is_idempotent() {
        let s =
            long("\u{1b}[33mwarn\u{1b}[0m\r\nretry retry\nretry retry\nretry retry\n50%\r100%  ");
        let once = normalize(&s).into_owned();
        assert_eq!(normalize(&once), once);
        assert!(matches!(normalize(&once), Cow::Borrowed(_)));
    }

    #[test]
    fn other_escapes_are_kept() {
        assert_eq!(strip_ansi("a\u{1b}7b"), "a\u{1b}7b");
    }
}
