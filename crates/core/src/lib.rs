// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! valerie's agent runtime, shared by the CLI (local runs) and the backend (server runs).
//!
//! - [`runtime::run_agent`] drives a rig agent and emits [`AgentEvent`]s to an [`EventSink`].
//! - [`tools`] are the workspace tools; outside gateway sessions `shell` goes through [`rtk`]
//!   to compact output.

pub mod exec;
pub mod llm;
pub mod pricing;
pub mod rtk;
pub mod runtime;
pub mod tools;
pub mod workspace;

pub use rtk::Rtk;
pub use runtime::{
    AgentError, AgentSettings, DEFAULT_MODEL, Provider, RunOutcome, Services, Session, Vendor,
    run_agent,
};
pub use tools::{FactSink, OutputSource};
pub use valerie_types::AgentEvent;

/// Receives a run's events as they happen. Must not block.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: AgentEvent);
}

impl<F: Fn(AgentEvent) + Send + Sync> EventSink for F {
    fn emit(&self, event: AgentEvent) {
        self(event)
    }
}
