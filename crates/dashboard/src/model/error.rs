// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Typed API and stream errors surfaced by the Model layer.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    Unauthorized(Option<String>),
    Forbidden(String),
    Http { status: u16, message: String },
    Network(String),
    Decode(String),
}

impl ApiError {
    pub const fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Unauthorized(_))
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized(Some(msg)) if !msg.is_empty() => f.write_str(msg),
            Self::Unauthorized(_) => f.write_str("unauthorized: sign in to continue"),
            Self::Forbidden(msg) if msg.is_empty() => f.write_str("forbidden"),
            Self::Forbidden(msg) => f.write_str(msg),
            Self::Http { status, message } if message.is_empty() => write!(f, "HTTP {status}"),
            Self::Http { status, message } => write!(f, "{status}: {message}"),
            Self::Network(msg) | Self::Decode(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ApiError {}

/// Extracts `{"error": "..."}` from a backend JSON error body, falling back to the raw text.
pub fn extract_error_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_json_error_or_falls_back_to_plain_text() {
        assert_eq!(
            extract_error_message(r#"{"error":"missing permission: usage:read"}"#),
            "missing permission: usage:read"
        );
        assert_eq!(extract_error_message(r#"{"other":1}"#), r#"{"other":1}"#);
        assert_eq!(extract_error_message("  plain failure \n"), "plain failure");
        assert_eq!(extract_error_message(""), "");
    }

    #[test]
    fn formats_api_error_variants() {
        assert_eq!(
            ApiError::Unauthorized(None).to_string(),
            "unauthorized: sign in to continue"
        );
        assert_eq!(
            ApiError::Unauthorized(Some("Wrong email or password.".into())).to_string(),
            "Wrong email or password."
        );
        assert!(ApiError::Unauthorized(None).is_unauthorized());
        assert_eq!(ApiError::Forbidden("".into()).to_string(), "forbidden");
        assert_eq!(
            ApiError::Forbidden("missing permission: usage:read".into()).to_string(),
            "missing permission: usage:read"
        );
        assert_eq!(
            ApiError::Http {
                status: 500,
                message: "boom".into()
            }
            .to_string(),
            "500: boom"
        );
        assert_eq!(
            ApiError::Http {
                status: 503,
                message: String::new()
            }
            .to_string(),
            "HTTP 503"
        );
        assert_eq!(ApiError::Network("offline".into()).to_string(), "offline");
    }
}
