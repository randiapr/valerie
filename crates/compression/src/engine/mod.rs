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
    let shape = shape::classify(&normalized, &shape::stats(&normalized));
    let rendered = render::render(&normalized, shape, min_tokens)?;
    let original_tokens = estimate(original);
    let text = format!("{}{}", rendered.body, marker(id, original_tokens));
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
}
