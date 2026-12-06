// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::auth::AuthError;
use crate::gateway::LlmSettingsError;
use crate::memory::MemoryServiceError;
use crate::runner::CreateRunError;
use crate::storage::StoreError;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    BadRequest(String),
    #[error("not found")]
    NotFound,
    #[error("not yours")]
    Forbidden,
    #[error("{0}")]
    ForbiddenReason(String),
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Auth(AuthError),
    /// Long-term memory is off, starting, or failed to start.
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Memory(valerie_memory::MemoryError),
    /// Reading a stored original back failed.
    #[error(transparent)]
    Compression(valerie_compression::RetrieveError),
    #[error(transparent)]
    LlmSettings(LlmSettingsError),
}

impl From<LlmSettingsError> for AppError {
    fn from(e: LlmSettingsError) -> Self {
        match e {
            LlmSettingsError::Invalid(msg) => Self::BadRequest(msg),
            LlmSettingsError::MasterKeyRequired
            | LlmSettingsError::InvalidMasterKey(_)
            | LlmSettingsError::UndecryptableForRotation { .. } => Self::BadRequest(e.to_string()),
            LlmSettingsError::Conflict => Self::Conflict(e.to_string()),
            other => Self::LlmSettings(other),
        }
    }
}

impl From<AuthError> for AppError {
    fn from(e: AuthError) -> Self {
        match e {
            AuthError::Invalid(msg) => Self::BadRequest(msg),
            AuthError::AlreadyExists(_)
            | AuthError::AlreadyInitialized
            | AuthError::Conflict(_) => Self::Conflict(e.to_string()),
            other => Self::Auth(other),
        }
    }
}

impl From<valerie_compression::RetrieveError> for AppError {
    fn from(e: valerie_compression::RetrieveError) -> Self {
        use valerie_compression::RetrieveError as E;
        match e {
            E::BadHash(e) => Self::BadRequest(e.to_string()),
            E::Disabled => Self::Unavailable(E::Disabled.to_string()),
            other => Self::Compression(other),
        }
    }
}

impl From<MemoryServiceError> for AppError {
    fn from(e: MemoryServiceError) -> Self {
        match e {
            MemoryServiceError::Unavailable(why) => Self::Unavailable(why),
            MemoryServiceError::Memory(e) => Self::Memory(e),
            MemoryServiceError::Storage(e) => Self::Store(e),
        }
    }
}

impl From<CreateRunError> for AppError {
    fn from(e: CreateRunError) -> Self {
        match e {
            CreateRunError::Store(s) => Self::Store(s),
            other => Self::BadRequest(other.to_string()),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Forbidden | Self::ForbiddenReason(_) => StatusCode::FORBIDDEN,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Store(e) => {
                tracing::error!(error = %e, "storage error");
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::Auth(e) => {
                tracing::error!(error = %e, "auth error");
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Memory(e) => {
                tracing::error!(error = %e, "memory error");
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::Compression(e) => {
                tracing::error!(error = %e, "compression storage error");
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::LlmSettings(e) => {
                tracing::error!(error = %e, "LLM settings error");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let message = match &self {
            // Don't leak storage internals to clients.
            Self::Store(_) => "storage error".to_owned(),
            Self::Auth(_) => "auth error".to_owned(),
            Self::Memory(_) => "memory error".to_owned(),
            Self::Compression(_) => "compression storage error".to_owned(),
            Self::LlmSettings(_) => "LLM settings storage error".to_owned(),
            other => other.to_string(),
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}
