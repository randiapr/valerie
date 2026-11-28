// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Rows stored in the Iceberg tables. Every table is append-only.

use chrono::{DateTime, Utc};
use valerie_types::{
    AgentEvent, RtkSavings, RunEvent, RunId, RunSource, RunStatus, Usage, UsageSummary,
};

/// One row per run status transition in `runs`. Every row carries the run's metadata so the
/// latest row (highest `seq`) is a complete summary.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRecord {
    pub run_id: RunId,
    pub seq: u64,
    pub ts: DateTime<Utc>,
    pub status: RunStatus,
    pub source: RunSource,
    pub actor: Option<String>,
    pub prompt: String,
    pub model: String,
    pub workspace: Option<String>,
    pub repo: Option<String>,
    pub error: Option<String>,
}

impl RunRecord {
    /// The next transition of this run.
    pub fn transition(&self, status: RunStatus, error: Option<String>) -> Self {
        Self {
            seq: self.seq + 1,
            ts: Utc::now(),
            status,
            error,
            ..self.clone()
        }
    }
}

/// One row per agent event in `run_events`. `payload` holds the full event as JSON; the other
/// columns are extracted for querying.
#[derive(Debug, Clone, PartialEq)]
pub struct EventRecord {
    pub run_id: RunId,
    pub seq: u64,
    pub ts: DateTime<Utc>,
    pub kind: String,
    pub tool_name: Option<String>,
    pub payload: String,
    pub output_bytes: Option<i64>,
    pub exit_code: Option<i32>,
    pub rtk_rewritten: Option<bool>,
}

impl From<&RunEvent> for EventRecord {
    fn from(ev: &RunEvent) -> Self {
        let (tool_name, output_bytes, exit_code, rtk_rewritten) = match &ev.event {
            AgentEvent::ToolCall { name, .. } => (Some(name.clone()), None, None, None),
            AgentEvent::ToolResult {
                name,
                output,
                exit_code,
                rewritten,
                ..
            } => (
                Some(name.clone()),
                Some(output.len() as i64),
                *exit_code,
                Some(rewritten.is_some()),
            ),
            _ => (None, None, None, None),
        };
        Self {
            run_id: ev.run_id,
            seq: ev.seq,
            ts: ev.ts,
            kind: ev.event.kind().to_owned(),
            tool_name,
            // Serializing a plain enum of strings/numbers/json values cannot fail.
            payload: serde_json::to_string(&ev.event).expect("AgentEvent serializes"),
            output_bytes,
            exit_code,
            rtk_rewritten,
        }
    }
}

impl EventRecord {
    pub fn to_run_event(&self) -> Result<RunEvent, serde_json::Error> {
        Ok(RunEvent {
            run_id: self.run_id,
            seq: self.seq,
            ts: self.ts,
            event: serde_json::from_str(&self.payload)?,
        })
    }
}

/// One row per completed model call in `model_usage`.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRecord {
    pub run_id: RunId,
    pub ts: DateTime<Utc>,
    pub usage: Usage,
}

/// One row per finished run in `rtk_savings`.
#[derive(Debug, Clone, PartialEq)]
pub struct RtkSavingsRecord {
    pub run_id: RunId,
    pub ts: DateTime<Utc>,
    pub savings: RtkSavings,
}

/// One row per long-term memory record in `memories`, written when the record is stored. The
/// memvid index of a namespace can always be rebuilt from its rows.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryRow {
    /// The memory it belongs to (`p-…` shared per project, `u-…` private).
    pub namespace: String,
    /// Unique within the namespace (`<run>/<turn>/user`, `<run>/fact/<id>`).
    pub record_id: String,
    pub ts: DateTime<Utc>,
    /// `user`, `assistant` or `fact`.
    pub kind: String,
    /// As stored: attributed, secrets masked.
    pub text: String,
    /// The project key or `local:` folder id.
    pub project: String,
    /// The session that stored it.
    pub run_id: Option<RunId>,
    /// Who was signed in to that session.
    pub actor: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RunQuery {
    pub limit: usize,
    pub status: Option<RunStatus>,
}

impl Default for RunQuery {
    fn default() -> Self {
        Self {
            limit: 50,
            status: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UsageQuery {
    pub since: DateTime<Utc>,
}

pub type UsageReport = UsageSummary;
