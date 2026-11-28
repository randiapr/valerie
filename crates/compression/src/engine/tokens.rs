// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Token estimates. The engine ships no tokenizer: a byte count over four is deterministic,
//! vendor-neutral and close enough for thresholds and savings ratios (the absolute counts are
//! approximate, the provider's own usage numbers are the bill).

/// Estimated tokens in `text`.
pub fn estimate(text: &str) -> u64 {
    estimate_bytes(text.len())
}

/// Estimated tokens in `len` bytes of text or JSON.
pub fn estimate_bytes(len: usize) -> u64 {
    (len as u64).div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_up() {
        assert_eq!(estimate(""), 0);
        assert_eq!(estimate("a"), 1);
        assert_eq!(estimate("abcd"), 1);
        assert_eq!(estimate("abcde"), 2);
    }
}
