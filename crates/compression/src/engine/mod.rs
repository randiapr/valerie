// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The engine proper: pure, synchronous text transforms. Every output is a deterministic
//! function of the input text and the floor, which is what keeps a conversation's prompt prefix
//! byte-stable across turns while the gateway recompresses the whole history on every call.

pub mod marker;
pub mod normalize;
pub mod render;
pub mod shape;
pub mod tokens;

use marker::{BlockId, SIGNATURE, marker};
use shape::Shape;
use tokens::estimate;

/// A shortened block: preview + marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortened {
    pub text: String,
    /// Estimated tokens of the original block.
    pub original_tokens: u64,
    /// Estimated tokens of [`Shortened::text`].
    pub tokens: u64,
    pub shape: Shape,
    pub strategy: &'static str,
}

/// A preview of `original` ending in a marker for `id`, when the normalized text is at least
/// `min_tokens` and the preview saves at least a fifth. `None` means "send it as it is (or just
/// normalized)".
pub fn shorten(original: &str, id: BlockId, min_tokens: u64) -> Option<Shortened> {
    if original.contains(SIGNATURE) {
        return None;
    }
    let normalized = normalize::normalize(original);
    if estimate(&normalized) < min_tokens {
        return None;
    }
    let (header, body) = split_shell_header(&normalized);
    let shape = shape::classify(body, &shape::stats(body));
    let rendered = render::render(body, shape, min_tokens)?;
    let original_tokens = estimate(original);
    let text = format!("{header}{}{}", rendered.body, marker(id, original_tokens));
    let tokens = estimate(&text);
    // A retrieve costs a round trip; below a 20% saving it is not worth risking one.
    if tokens * 5 > original_tokens * 4 {
        return None;
    }
    Some(Shortened {
        text,
        original_tokens,
        tokens,
        shape,
        strategy: rendered.strategy,
    })
}

/// Splits a leading `ShellHeader` (`exit_code: …\n[rtk_command: …\n]---\n`) from the command
/// output body so classification and rendering see the real output while keeping the header.
fn split_shell_header(text: &str) -> (&str, &str) {
    if !text.starts_with("exit_code: ") {
        return ("", text);
    }
    let mut offset = 0;
    for (idx, line) in text.split('\n').enumerate() {
        let next = (offset + line.len() + 1).min(text.len());
        if idx > 0 && line == "---" {
            return (&text[..next], &text[next..]);
        }
        // `exit_code:`, optional `rtk_command:`, then `---`.
        if idx >= 2 {
            break;
        }
        offset = next;
    }
    ("", text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn big_log() -> String {
        (0..400)
            .map(|i| format!("\u{1b}[32m[{i:04}]\u{1b}[0m processing record {i} of 400 in batch"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn shortens_large_output_deterministically() {
        let log = big_log();
        let id = BlockId::of(&log);
        let a = shorten(&log, id, 1_500).expect("shortened");
        let b = shorten(&log, id, 1_500).expect("shortened");
        assert_eq!(a, b);
        assert!(a.text.ends_with(&marker(id, estimate(&log))));
        assert!(!a.text.contains('\u{1b}'), "normalized before rendering");
        assert!(a.tokens * 5 <= a.original_tokens * 4);
    }

    #[test]
    fn leaves_small_or_already_shortened_text_alone() {
        assert_eq!(shorten("small", BlockId::of("small"), 1_500), None);
        let log = big_log();
        let once = shorten(&log, BlockId::of(&log), 1_500).unwrap().text;
        assert_eq!(shorten(&once, BlockId::of(&once), 10), None);
    }

    #[test]
    fn shell_header_is_preserved_and_json_body_is_classified() {
        let payload = serde_json::to_string_pretty(
            &(0..200)
                .map(|i| serde_json::json!({"id": i, "name": format!("resource_{i}")}))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let raw = format!("exit_code: 0\n---\n{payload}");
        let shortened = shorten(&raw, BlockId::of(&raw), 1_500).expect("shortened");
        assert_eq!(shortened.shape, Shape::Json);
        assert_eq!(shortened.strategy, "json");
        assert!(
            shortened
                .text
                .starts_with("exit_code: 0\n---\n[JSON array of 200 items")
        );
        assert!(shortened.text.contains("resource_0"));
    }
}
