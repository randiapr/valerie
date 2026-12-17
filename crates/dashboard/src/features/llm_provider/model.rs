// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! LLM Provider Model: HTTP API calls and pure form parsing/validation for `/api/llm/settings`.

use std::collections::HashSet;

use valerie_types::{
    ApiKeyUpdate, LlmSettingsResponse, LlmStatus, SdlcRoleModels, UpdateLlmSettingsRequest,
};

use crate::model::error::ApiError;
use crate::model::http;

pub const MAX_TOKENS_CAP_LIMIT: u64 = 1_000_000;
pub const MIN_IDLE_TIMEOUT_SECS: u64 = 60;
pub const MAX_IDLE_TIMEOUT_SECS: u64 = 86_400;

/// Splits a multi-line or comma-separated allowed-models field into trimmed, deduplicated patterns.
pub fn parse_allowed_models(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in raw.split(['\n', ',']) {
        let pattern = part.trim();
        if !pattern.is_empty() && seen.insert(pattern.to_owned()) {
            out.push(pattern.to_owned());
        }
    }
    out
}

pub fn format_allowed_models(patterns: &[String]) -> String {
    patterns.join("\n")
}

/// Validates form inputs before calling `PUT /api/llm/settings`.
#[allow(clippy::too_many_arguments)]
pub fn validate_settings_form(
    anthropic_upstream: &str,
    anthropic_key_input: &str,
    clear_anthropic_key: bool,
    google_upstream: &str,
    google_key_input: &str,
    clear_google_key: bool,
    allowed_models_text: &str,
    role_models: &SdlcRoleModels,
    max_tokens_cap_text: &str,
    session_idle_timeout_text: &str,
    encryption_configured: bool,
) -> Result<UpdateLlmSettingsRequest, String> {
    let anthropic_upstream = validate_http_url(anthropic_upstream, "Anthropic")?;
    let google_upstream = validate_http_url(google_upstream, "Google Gemini")?;

    let allowed_models = parse_allowed_models(allowed_models_text);
    if allowed_models.is_empty() {
        return Err("Enter at least one allowed model pattern (e.g. claude-*).".to_owned());
    }
    for pattern in &allowed_models {
        if pattern.chars().any(char::is_whitespace) {
            return Err(format!(
                "Model pattern `{pattern}` cannot contain whitespace."
            ));
        }
    }

    let mut normalized_role_models = SdlcRoleModels::default();
    for (role, raw) in role_models.iter() {
        let model = raw.trim();
        if model.is_empty() {
            return Err(format!(
                "Enter a governed model for SDLC role `{}`.",
                role.label()
            ));
        }
        if model.chars().any(char::is_whitespace) {
            return Err(format!(
                "Governed model `{model}` for `{}` cannot contain whitespace.",
                role.label()
            ));
        }
        if !model.starts_with("claude-") && !model.starts_with("gemini-") {
            return Err(format!(
                "Governed model `{model}` for `{}` must be a claude-* or gemini-* id.",
                role.label()
            ));
        }
        let allowed = allowed_models.iter().any(|p| match p.strip_suffix('*') {
            Some(prefix) => model.starts_with(prefix),
            None => model == p,
        });
        if !allowed {
            return Err(format!(
                "Governed model `{model}` for `{}` is not matched by Allowed models.",
                role.label()
            ));
        }
        normalized_role_models.set_for(role, model.to_owned());
    }

    let max_tokens_cap = max_tokens_cap_text
        .trim()
        .parse::<u64>()
        .map_err(|_| "Max tokens cap must be a positive integer.".to_owned())?;
    if max_tokens_cap == 0 || max_tokens_cap > MAX_TOKENS_CAP_LIMIT {
        return Err(format!(
            "Max tokens cap must be between 1 and {MAX_TOKENS_CAP_LIMIT}."
        ));
    }

    let session_idle_timeout_secs = session_idle_timeout_text
        .trim()
        .parse::<u64>()
        .map_err(|_| "Session idle timeout must be a whole number of seconds.".to_owned())?;
    if !(MIN_IDLE_TIMEOUT_SECS..=MAX_IDLE_TIMEOUT_SECS).contains(&session_idle_timeout_secs) {
        return Err(format!(
            "Session idle timeout must be between {MIN_IDLE_TIMEOUT_SECS} and {MAX_IDLE_TIMEOUT_SECS} seconds."
        ));
    }

    let anthropic_api_key = build_key_update(
        anthropic_key_input,
        clear_anthropic_key,
        encryption_configured,
        "Anthropic",
    )?;
    let google_api_key = build_key_update(
        google_key_input,
        clear_google_key,
        encryption_configured,
        "Google Gemini",
    )?;

    Ok(UpdateLlmSettingsRequest {
        anthropic_upstream,
        anthropic_api_key,
        google_upstream,
        google_api_key,
        allowed_models,
        role_models: normalized_role_models,
        max_tokens_cap,
        session_idle_timeout_secs,
    })
}

fn validate_http_url(raw: &str, provider: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(format!("Enter a {provider} upstream URL."));
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| format!("{provider} upstream must start with http:// or https://."))?;
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return Err(format!("Enter a valid {provider} upstream URL."));
    }
    Ok(trimmed.to_owned())
}

fn build_key_update(
    input: &str,
    clear: bool,
    encryption_configured: bool,
    provider: &str,
) -> Result<ApiKeyUpdate, String> {
    let trimmed = input.trim();
    if !trimmed.is_empty() {
        if !encryption_configured {
            return Err(format!(
                "Cannot store a {provider} API key because VALERIE_LLM_MASTER_KEY is not configured on the backend."
            ));
        }
        Ok(ApiKeyUpdate::Set {
            value: trimmed.to_owned(),
        })
    } else if clear {
        Ok(ApiKeyUpdate::Clear)
    } else {
        Ok(ApiKeyUpdate::Keep)
    }
}

pub async fn get_settings() -> Result<LlmSettingsResponse, ApiError> {
    http::get_json("/api/llm/settings").await
}

pub async fn update_settings(
    req: &UpdateLlmSettingsRequest,
) -> Result<LlmSettingsResponse, ApiError> {
    http::put_json("/api/llm/settings", req).await
}

pub async fn reencrypt_settings() -> Result<LlmSettingsResponse, ApiError> {
    http::post_empty_json("/api/llm/settings/reencrypt").await
}

pub async fn get_status() -> Result<LlmStatus, ApiError> {
    http::get_json("/api/llm/status").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_deduplicates_allowed_models() {
        let parsed = parse_allowed_models(" claude-* \n gemini-*, claude-*\n\nclaude-opus-5-5 ");
        assert_eq!(parsed, vec!["claude-*", "gemini-*", "claude-opus-5-5"]);
        assert_eq!(
            format_allowed_models(&parsed),
            "claude-*\ngemini-*\nclaude-opus-5-5"
        );
    }

    #[test]
    fn validates_form_fields_and_key_actions() {
        let default_roles = SdlcRoleModels::default();
        // Invalid URL scheme rejected.
        assert!(
            validate_settings_form(
                "ftp://api.anthropic.com",
                "",
                false,
                "https://generativelanguage.googleapis.com",
                "",
                false,
                "claude-*",
                &default_roles,
                "64000",
                "600",
                true
            )
            .is_err()
        );

        // Saving a key without encryption configured is rejected.
        assert!(
            validate_settings_form(
                "https://api.anthropic.com",
                "sk-ant-123",
                false,
                "https://generativelanguage.googleapis.com",
                "",
                false,
                "claude-*",
                &default_roles,
                "64000",
                "600",
                false
            )
            .is_err()
        );

        // Clearing a stored key without encryption configured IS allowed (recovery path).
        let cleared = validate_settings_form(
            "https://api.anthropic.com/",
            "",
            true,
            "https://generativelanguage.googleapis.com/",
            "",
            false,
            "claude-*\ngemini-*",
            &default_roles,
            "32000",
            "300",
            false,
        )
        .unwrap();
        assert_eq!(cleared.anthropic_upstream, "https://api.anthropic.com");
        assert_eq!(cleared.anthropic_api_key, ApiKeyUpdate::Clear);
        assert_eq!(cleared.google_api_key, ApiKeyUpdate::Keep);
        assert_eq!(cleared.max_tokens_cap, 32_000);
        assert_eq!(cleared.session_idle_timeout_secs, 300);

        // Role model outside allowed_models is rejected.
        let mut mismatch_roles = default_roles.clone();
        mismatch_roles.developer = "gemini-3.5-flash-lite".into();
        assert!(
            validate_settings_form(
                "https://api.anthropic.com",
                "",
                false,
                "https://generativelanguage.googleapis.com",
                "",
                false,
                "claude-*",
                &mismatch_roles,
                "64000",
                "600",
                true
            )
            .is_err()
        );

        // Short idle timeout rejected.
        assert!(
            validate_settings_form(
                "https://api.anthropic.com",
                "",
                false,
                "https://generativelanguage.googleapis.com",
                "",
                false,
                "claude-*",
                &default_roles,
                "64000",
                "30",
                true
            )
            .is_err()
        );
    }
}
