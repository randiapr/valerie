// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! `[compression]` settings, read once at startup.
//!
//! The settings decide how every block of a conversation renders. Changing them re-renders the
//! history once (one prompt-cache miss for each open session); they are never changed per call.

use serde::Deserialize;
use valerie_types::tool_names;

/// Below this many tokens a preview plus marker saves too little to be worth a retrieve.
pub const MIN_FLOOR: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    /// Rewrite tool output in gateway calls at all. Off, request bodies go upstream unchanged.
    pub enabled: bool,
    /// Tool output of at least this many (estimated) tokens is shortened to a preview whose
    /// full text the agent can `retrieve`; smaller output is only normalized.
    pub min_tokens: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: true,
            min_tokens: 1_500,
        }
    }
}

impl Policy {
    /// The effective shortening floor.
    pub fn floor(&self) -> u64 {
        self.min_tokens.max(MIN_FLOOR)
    }
}

/// Output of these tools is never touched, not even normalized: `Read` because edits are built
/// from its exact bytes, `retrieve` because shortening its result would loop.
pub const EXACT_TOOLS: [&str; 2] = [tool_names::READ, tool_names::RETRIEVE];

/// Whether output of `tool` may be rewritten.
pub fn rewritable(tool: &str) -> bool {
    !EXACT_TOOLS.contains(&tool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_floor() {
        let p = Policy::default();
        assert!(p.enabled);
        assert_eq!(p.floor(), 1_500);
        let tiny = Policy {
            min_tokens: 10,
            ..p
        };
        assert_eq!(tiny.floor(), MIN_FLOOR);
    }

    #[test]
    fn read_and_retrieve_are_exact() {
        assert!(!rewritable("Read"));
        assert!(!rewritable("retrieve"));
        assert!(rewritable("shell"));
        assert!(rewritable("read"), "only the exact name is protected");
    }
}
