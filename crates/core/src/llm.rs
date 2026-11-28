// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Provider-neutral one-shot completions over rig's model catalog, so one code path drives
//! Anthropic, OpenAI (or any OpenAI-compatible base URL), Google Gemini and a ChatGPT
//! subscription.
//!
//! A model reference is `vendor/model`:
//!
//! | vendor      | example                       | credential                                  |
//! |-------------|-------------------------------|---------------------------------------------|
//! | `anthropic` | `anthropic/claude-sonnet-5-5` | `ANTHROPIC_API_KEY` (`ANTHROPIC_BASE_URL`)  |
//! | `openai`    | `openai/gpt-5.5`              | `OPENAI_API_KEY` (`OPENAI_BASE_URL`)        |
//! | `google`    | `google/gemini-3-pro`         | `GEMINI_API_KEY`                            |
//! | `chatgpt`   | `chatgpt/gpt-6.2-sol`         | `CHATGPT_ACCESS_TOKEN`, `CHATGPT_ACCOUNT_ID` |
//!
//! Any other vendor in rig's catalog works the same way. A bare model id is mapped by its
//! prefix (`claude-`, `gpt-`/`o<digit>`, `gemini-`).

use std::time::Duration;

use rig_core::DynModel;
use rig_core::catalog::Catalog;
use rig_core::completion::{CheckError, CompletionRequest, OnUnsupported};
use rig_core::operation::Completion;
use valerie_types::Usage;

use crate::pricing::{Tokens, cost_micros, price_for};

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error(
        "model `{0}`: name a vendor, e.g. anthropic/claude-sonnet-5-5, openai/gpt-5.5, \
         google/gemini-3-pro or chatgpt/gpt-6.2-sol"
    )]
    Reference(String),
    #[error("connecting to `{reference}`: {message}")]
    Connect { reference: String, message: String },
    #[error("`{reference}`: {message}")]
    Provider { reference: String, message: String },
}

/// `vendor/model` for `model`, inferring the vendor of a bare id from its prefix.
pub fn resolve_reference(model: &str) -> Result<String, LlmError> {
    let model = model.trim();
    if model.contains('/') {
        return Ok(model.to_owned());
    }
    let vendor = if model.starts_with("claude-") {
        "anthropic"
    } else if model.starts_with("gemini-") {
        "google"
    } else if model.starts_with("gpt-")
        || model.starts_with("chatgpt-")
        || (model.starts_with('o') && model[1..].starts_with(|c: char| c.is_ascii_digit()))
    {
        "openai"
    } else {
        return Err(LlmError::Reference(model.to_owned()));
    };
    Ok(format!("{vendor}/{model}"))
}

/// One request: an optional system prompt and a single user turn.
#[derive(Debug, Clone, Default)]
pub struct Prompt {
    pub system: Option<String>,
    pub user: String,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Reply {
    pub text: String,
    pub usage: Usage,
    /// The provider stopped at the token limit.
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub attempts: u32,
    pub first_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 6,
            first_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(60),
        }
    }
}

/// A connected completion model. Cheap to clone; clones share the connection.
#[derive(Clone)]
pub struct Llm {
    reference: String,
    model_id: String,
    inner: DynModel<Completion>,
    retry: RetryPolicy,
}

impl std::fmt::Debug for Llm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Llm")
            .field("reference", &self.reference)
            .finish_non_exhaustive()
    }
}

impl Llm {
    /// Connects `model` with the vendor's credential from the environment.
    pub fn connect(model: &str) -> Result<Self, LlmError> {
        let reference = resolve_reference(model)?;
        let inner = Catalog::builtin()
            .connect(reference.as_str())
            .map_err(|e| LlmError::Connect {
                reference: reference.clone(),
                message: e.to_string(),
            })?;
        let model_id = reference
            .split_once('/')
            .map_or(reference.as_str(), |(_, id)| id)
            .to_owned();
        Ok(Self {
            reference,
            model_id,
            inner,
            retry: RetryPolicy::default(),
        })
    }

    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// `vendor/model` as connected.
    pub fn reference(&self) -> &str {
        &self.reference
    }

    /// Options of `prompt` this model would drop (e.g. `temperature` on a reasoning model),
    /// without sending anything.
    pub fn refused_options(&self, prompt: &Prompt) -> Vec<String> {
        match self.inner.check(&request(prompt)) {
            Ok(()) => Vec::new(),
            Err(CheckError::Unsupported(refused)) => {
                refused.iter().map(ToString::to_string).collect()
            }
            Err(other) => vec![other.to_string()],
        }
    }

    /// Sends `prompt`, retrying errors the provider marks as retryable (rate limits,
    /// overload, transient network failures) with exponential backoff.
    pub async fn complete(&self, prompt: &Prompt) -> Result<Reply, LlmError> {
        let mut delay = self.retry.first_delay;
        let mut attempt = 1;
        loop {
            match self.inner.call(request(prompt)).await {
                Ok(resp) => {
                    let truncated = resp.finish_reason().is_some_and(|r| r.truncated_output());
                    return Ok(Reply {
                        text: resp.text(),
                        usage: self.usage(&resp.usage),
                        truncated,
                    });
                }
                Err(e) if e.is_retryable() && attempt < self.retry.attempts => {
                    tracing::warn!(
                        model = %self.reference,
                        attempt,
                        error = %e,
                        "retryable provider error; backing off {}s",
                        delay.as_secs()
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(self.retry.max_delay);
                    attempt += 1;
                }
                Err(e) => {
                    return Err(LlmError::Provider {
                        reference: self.reference.clone(),
                        message: e.to_string(),
                    });
                }
            }
        }
    }

    fn usage(&self, u: &rig_core::completion::Usage) -> Usage {
        let tokens = Tokens {
            input: u.input_tokens.unwrap_or_default(),
            output: u.output_tokens.unwrap_or_default(),
            cache_read: u.cached_input_tokens.unwrap_or_default(),
            cache_write: u.cache_creation_input_tokens.unwrap_or_default(),
        };
        // rig prices from its catalog; fall back to valerie's table for Anthropic ids.
        let cost = match (&u.cost, price_for(&self.model_id)) {
            (Some(c), _) => (c.total * 1_000_000.0).round() as i64,
            (None, Some(p)) => cost_micros(p, tokens),
            (None, None) => 0,
        };
        Usage {
            provider: self
                .reference
                .split_once('/')
                .map_or("", |(v, _)| v)
                .to_owned(),
            model: self.model_id.clone(),
            input_tokens: tokens.input,
            output_tokens: tokens.output,
            cache_read_tokens: tokens.cache_read,
            cache_write_tokens: tokens.cache_write,
            cost_micros: cost,
        }
    }
}

fn request(prompt: &Prompt) -> CompletionRequest {
    let mut req = CompletionRequest::new(prompt.user.clone())
        .temperature(prompt.temperature)
        .max_tokens(prompt.max_tokens)
        // Drop (with a warning) options a model refuses instead of failing the request.
        .on_unsupported(OnUnsupported::Ignore);
    if let Some(system) = &prompt.system {
        req = req.preamble(system.clone());
    }
    req
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_vendor_from_bare_ids() {
        let cases = [
            ("claude-sonnet-5-5", "anthropic/claude-sonnet-5-5"),
            ("gemini-3-pro", "google/gemini-3-pro"),
            ("gpt-5.5", "openai/gpt-5.5"),
            ("o4-mini", "openai/o4-mini"),
            ("chatgpt/gpt-6.2-sol", "chatgpt/gpt-6.2-sol"),
            ("openai/gpt-5.5", "openai/gpt-5.5"),
            (" ollama/qwen3:4b ", "ollama/qwen3:4b"),
        ];
        for (input, want) in cases {
            assert_eq!(resolve_reference(input).unwrap(), want, "{input}");
        }
        assert!(resolve_reference("llama-3").is_err());
        assert!(resolve_reference("omni").is_err());
    }

    #[test]
    fn missing_key_is_a_connect_error() {
        // A vendor whose key no test environment sets.
        let err = Llm::connect("chatgpt/gpt-6.2-sol").err();
        if let Some(err) = err {
            assert!(matches!(err, LlmError::Connect { .. }), "{err}");
        }
    }
}
