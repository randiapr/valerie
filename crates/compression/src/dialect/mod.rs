// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Where tool output sits in each vendor's request body. A dialect only finds the strings that
//! may be rewritten; the rest of the body is never touched, so `cache_control`, images, thinking
//! blocks and their signatures go upstream as the client built them.

mod anthropic;
mod gemini;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// Anthropic Messages: `tool_result` blocks in user messages.
    Anthropic,
    /// Gemini `generateContent`: `functionResponse` parts.
    Gemini,
}

impl Dialect {
    /// The vendor name, as `Vendor::name` spells it in valerie-core.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Gemini => "google",
        }
    }
}

/// One rewritable tool output string and the tool that produced it.
pub(crate) struct Site<'a> {
    pub tool: String,
    pub text: &'a mut String,
}

pub(crate) fn sites(dialect: Dialect, body: &mut Value) -> Vec<Site<'_>> {
    match dialect {
        Dialect::Anthropic => anthropic::sites(body),
        Dialect::Gemini => gemini::sites(body),
    }
}
