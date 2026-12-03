// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Wire types shared between `valerie-context` and [`crate::remote::RemoteMemoryBackend`].

use serde::{Deserialize, Serialize};

use crate::MemoryRecord;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PutRecordsRequest {
    pub records: Vec<MemoryRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetaResponse {
    pub description: String,
    pub model: String,
    pub dimension: usize,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenNamespaceResponse {
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CountResponse {
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_id: Option<String>,
}

impl ErrorBody {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            duplicate_id: None,
        }
    }

    pub fn duplicate_id(id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            code: "duplicate_id".to_owned(),
            message: format!("duplicate record id `{id}` in one namespace"),
            duplicate_id: Some(id),
        }
    }
}
