// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Wire types for `valerie-backend` <-> `valerie-runner` NDJSON streaming execution.

use serde::{Deserialize, Serialize};
use valerie_types::AgentEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecuteRunRequest {
    pub prompt: String,
    pub model: String,
    pub max_turns: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum RunnerFrame {
    Event { event: AgentEvent },
    Completed { text: String },
    Cancelled,
    Failed { message: String },
}
