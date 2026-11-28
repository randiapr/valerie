// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Token usage of one model call, read from the reply as it streams past.
//!
//! - Anthropic: streamed replies report usage in `message_start.message.usage` (input and
//!   cache counts, initial output) and in `message_delta.usage` (cumulative output, sometimes
//!   updated input counts). Non-streamed replies carry one `usage` object.
//! - Gemini: every chunk may carry `usageMetadata` with cumulative counts; the last one wins.
//!   `promptTokenCount` includes cached tokens, and thinking (`thoughtsTokenCount`) bills as
//!   output.

use serde_json::Value;
use valerie_core::pricing::{Tokens, cost_micros, price_for};
use valerie_types::Usage;

/// Anthropic's counts. Unlike valerie's [`Tokens`], `input` excludes cache reads and writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AnthropicUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl AnthropicUsage {
    /// Takes every count present in `usage`, keeping the others.
    pub fn merge(&mut self, usage: &Value) {
        let get = |k| usage.get(k).and_then(Value::as_u64);
        if let Some(v) = get("input_tokens") {
            self.input = v;
        }
        if let Some(v) = get("output_tokens") {
            self.output = v;
        }
        if let Some(v) = get("cache_read_input_tokens") {
            self.cache_read = v;
        }
        if let Some(v) = get("cache_creation_input_tokens") {
            self.cache_write = v;
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// As a valerie usage row, priced from valerie's table (0 for unknown models).
    pub fn to_usage(self, model: &str) -> Usage {
        let tokens = Tokens {
            input: self.input + self.cache_read + self.cache_write,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        };
        Usage {
            provider: "anthropic".to_owned(),
            model: model.to_owned(),
            input_tokens: tokens.input,
            output_tokens: tokens.output,
            cache_read_tokens: tokens.cache_read,
            cache_write_tokens: tokens.cache_write,
            cost_micros: price_for(model).map_or(0, |p| cost_micros(p, tokens)),
        }
    }
}

/// Feeds on the raw SSE bytes of a streamed reply.
#[derive(Debug, Default)]
pub struct SseUsageTap {
    buf: String,
    usage: AnthropicUsage,
}

impl SseUsageTap {
    pub fn push(&mut self, chunk: &[u8]) {
        for data in sse_events(&mut self.buf, chunk) {
            self.data(&data);
        }
    }

    fn data(&mut self, data: &str) {
        let Ok(json) = serde_json::from_str::<Value>(data) else {
            return;
        };
        match json.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(u) = json.pointer("/message/usage") {
                    self.usage.merge(u);
                }
            }
            Some("message_delta") => {
                if let Some(u) = json.get("usage") {
                    self.usage.merge(u);
                }
            }
            _ => {}
        }
    }

    /// Counts so far, including a final event the stream ended without a blank line after.
    pub fn finish(mut self) -> AnthropicUsage {
        let rest = std::mem::take(&mut self.buf);
        self.data(&sse_data(&rest));
        self.usage
    }
}

/// Gemini's `usageMetadata` counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GeminiUsage {
    /// Includes `cached`.
    pub prompt: u64,
    pub cached: u64,
    /// Tool-use prompt tokens (search grounding and the like), billed as input.
    pub tool_prompt: u64,
    pub candidates: u64,
    pub thoughts: u64,
}

impl GeminiUsage {
    pub fn from_metadata(meta: &Value) -> Self {
        let get = |k| meta.get(k).and_then(Value::as_u64).unwrap_or(0);
        Self {
            prompt: get("promptTokenCount"),
            cached: get("cachedContentTokenCount"),
            tool_prompt: get("toolUsePromptTokenCount"),
            candidates: get("candidatesTokenCount"),
            thoughts: get("thoughtsTokenCount"),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn to_usage(self, model: &str) -> Usage {
        let tokens = Tokens {
            input: self.prompt + self.tool_prompt,
            output: self.candidates + self.thoughts,
            cache_read: self.cached,
            cache_write: 0,
        };
        Usage {
            provider: "google".to_owned(),
            model: model.to_owned(),
            input_tokens: tokens.input,
            output_tokens: tokens.output,
            cache_read_tokens: tokens.cache_read,
            cache_write_tokens: 0,
            cost_micros: price_for(model).map_or(0, |p| cost_micros(p, tokens)),
        }
    }
}

/// The `data:` payload of each complete SSE event in `buf`, leaving a partial one there.
/// CRLF is normalized over the whole buffer, so a `\r\n` split across chunks still counts.
fn sse_events(buf: &mut String, chunk: &[u8]) -> Vec<String> {
    buf.push_str(&String::from_utf8_lossy(chunk));
    if buf.contains("\r\n") {
        *buf = buf.replace("\r\n", "\n");
    }
    let mut out = Vec::new();
    while let Some(end) = buf.find("\n\n") {
        let event: String = buf.drain(..end + 2).collect();
        out.push(sse_data(&event));
    }
    out
}

fn sse_data(event: &str) -> String {
    event
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Feeds on a streamed `streamGenerateContent?alt=sse` reply.
#[derive(Debug, Default)]
pub struct GeminiSseTap {
    buf: String,
    usage: GeminiUsage,
}

impl GeminiSseTap {
    pub fn push(&mut self, chunk: &[u8]) {
        for data in sse_events(&mut self.buf, chunk) {
            self.data(&data);
        }
    }

    fn data(&mut self, data: &str) {
        if let Some(meta) = serde_json::from_str::<Value>(data)
            .ok()
            .as_ref()
            .and_then(|v| v.get("usageMetadata"))
        {
            self.usage = GeminiUsage::from_metadata(meta);
        }
    }

    pub fn finish(mut self) -> GeminiUsage {
        let rest = std::mem::take(&mut self.buf);
        self.data(&sse_data(&rest));
        self.usage
    }
}

/// Usage of a non-streamed `generateContent` reply.
pub fn gemini_from_json(body: &[u8]) -> GeminiUsage {
    serde_json::from_slice::<Value>(body)
        .ok()
        .as_ref()
        .and_then(|v| v.get("usageMetadata"))
        .map(GeminiUsage::from_metadata)
        .unwrap_or_default()
}

/// A streamed reply's usage, whichever vendor's protocol it speaks.
#[derive(Debug)]
pub enum UsageTap {
    Anthropic(SseUsageTap),
    Google(GeminiSseTap),
}

impl UsageTap {
    pub fn push(&mut self, chunk: &[u8]) {
        match self {
            Self::Anthropic(t) => t.push(chunk),
            Self::Google(t) => t.push(chunk),
        }
    }

    /// The call's usage row, if the reply reported any.
    pub fn finish(self, model: &str) -> Option<Usage> {
        match self {
            Self::Anthropic(t) => Some(t.finish())
                .filter(|u| !u.is_empty())
                .map(|u| u.to_usage(model)),
            Self::Google(t) => Some(t.finish())
                .filter(|u| !u.is_empty())
                .map(|u| u.to_usage(model)),
        }
    }
}

/// Usage of a non-streamed reply.
pub fn from_json(body: &[u8]) -> AnthropicUsage {
    let mut usage = AnthropicUsage::default();
    if let Some(u) = serde_json::from_slice::<Value>(body)
        .ok()
        .as_ref()
        .and_then(|v| v.get("usage"))
    {
        usage.merge(u);
    }
    usage
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":1000,\"cache_creation_input_tokens\":50,\"output_tokens\":1}}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";

    #[test]
    fn reads_usage_split_at_every_byte() {
        let want = AnthropicUsage {
            input: 120,
            output: 42,
            cache_read: 1000,
            cache_write: 50,
        };
        let crlf = STREAM.replace('\n', "\r\n");
        for stream in [STREAM, crlf.as_str()] {
            for size in [1, 3, 17, stream.len()] {
                let mut tap = SseUsageTap::default();
                for chunk in stream.as_bytes().chunks(size) {
                    tap.push(chunk);
                }
                assert_eq!(tap.finish(), want, "chunk size {size}");
            }
        }
    }

    #[test]
    fn reads_gemini_usage_from_the_last_chunk() {
        let stream = "data: {\"candidates\":[],\"usageMetadata\":{\"promptTokenCount\":900,\"candidatesTokenCount\":2}}\r\n\r\n\
data: {\"candidates\":[],\"usageMetadata\":{\"promptTokenCount\":900,\"cachedContentTokenCount\":800,\"candidatesTokenCount\":40,\"thoughtsTokenCount\":60}}\r\n\r\n";
        for size in [1, 7, stream.len()] {
            let mut tap = UsageTap::Google(GeminiSseTap::default());
            for chunk in stream.as_bytes().chunks(size) {
                tap.push(chunk);
            }
            let u = tap.finish("gemini-3.8-flash").unwrap();
            assert_eq!(
                (
                    u.provider.as_str(),
                    u.input_tokens,
                    u.cache_read_tokens,
                    u.output_tokens
                ),
                ("google", 900, 800, 100),
                "chunk size {size}"
            );
            // $0.75/M uncached in, $0.075/M cached, $3.75/M out (thinking included).
            assert_eq!(
                u.cost_micros,
                (100.0f64 * 0.75 + 800.0 * 0.075 + 100.0 * 3.75).round() as i64
            );
        }
        assert_eq!(
            gemini_from_json(
                br#"{"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1}}"#
            )
            .prompt,
            5
        );
        assert!(
            UsageTap::Google(GeminiSseTap::default())
                .finish("gemini-3.8-flash")
                .is_none()
        );
    }

    #[test]
    fn handles_crlf_and_a_missing_final_blank_line() {
        let crlf = STREAM.replace('\n', "\r\n");
        let mut tap = SseUsageTap::default();
        tap.push(crlf.trim_end().as_bytes());
        assert_eq!(tap.finish().output, 42);
    }

    #[test]
    fn converts_to_valerie_tokens() {
        let u = AnthropicUsage {
            input: 120,
            output: 42,
            cache_read: 1000,
            cache_write: 50,
        }
        .to_usage("claude-opus-5-5");
        // valerie counts input including cache reads and writes.
        assert_eq!(u.input_tokens, 1170);
        assert_eq!((u.cache_read_tokens, u.cache_write_tokens), (1000, 50));
        // $4/M uncached in, $0.20/M cache read, $5/M cache write, $20/M out.
        assert_eq!(u.cost_micros, 120 * 4 + 200 + 250 + 42 * 20);
        assert_eq!(
            from_json(br#"{"usage":{"input_tokens":7,"output_tokens":3}}"#).output,
            3
        );
    }
}
