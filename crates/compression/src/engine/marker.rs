// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Block ids and the marker that ends every shortened block.
//!
//! Both are pure functions of the original text, so a block renders the same way on every turn
//! of a conversation and the provider's prompt cache keeps hitting.

use std::fmt;
use std::str::FromStr;

use sha2::{Digest, Sha256};

/// Identifies one original block: the first 8 bytes of its SHA-256, shown as 16 hex chars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockId([u8; 8]);

impl BlockId {
    pub fn of(text: &str) -> Self {
        let digest = Sha256::digest(text.as_bytes());
        let mut id = [0; 8];
        id.copy_from_slice(&digest[..8]);
        Self(id)
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a block hash is 16 hex characters")]
pub struct BadBlockId;

impl FromStr for BlockId {
    type Err = BadBlockId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BadBlockId);
        }
        let mut id = [0; 8];
        for (i, byte) in id.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| BadBlockId)?;
        }
        Ok(Self(id))
    }
}

/// Present in every marker and nowhere else this engine writes. A block that already contains
/// it is never processed again, and no elision note may contain it.
pub const SIGNATURE: &str = "Call retrieve with hash \"";

/// The line appended to a shortened block.
pub fn marker(id: BlockId, original_tokens: u64) -> String {
    format!(
        "\n[valerie shortened this output from ~{original_tokens} tokens. {SIGNATURE}{id}\" for the full text.]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_round_trip() {
        let id = BlockId::of("hello");
        assert_eq!(id, BlockId::of("hello"));
        assert_ne!(id, BlockId::of("hello!"));
        let shown = id.to_string();
        assert_eq!(shown.len(), 16);
        assert_eq!(shown.parse::<BlockId>().unwrap(), id);
        assert_eq!(shown.to_uppercase().parse::<BlockId>().unwrap(), id);
    }

    #[test]
    fn bad_ids_are_refused() {
        for bad in [
            "",
            "abc",
            "zzzzzzzzzzzzzzzz",
            "0123456789abcdef0",
            "../../etc/passwd",
        ] {
            assert_eq!(bad.parse::<BlockId>(), Err(BadBlockId), "{bad}");
        }
    }

    #[test]
    fn marker_names_the_hash_and_carries_the_signature() {
        let id = BlockId::of("x");
        let m = marker(id, 4321);
        assert!(m.contains(SIGNATURE));
        assert!(m.contains(&format!("\"{id}\"")));
        assert!(m.contains("~4321 tokens"));
        assert_eq!(m, marker(id, 4321));
    }
}
