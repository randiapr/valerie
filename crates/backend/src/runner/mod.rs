// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Server-side run orchestration.
//!
//! - `manager`   starts/cancels runs, tracks active ones
//! - `hub`       per-run in-memory event log + broadcast (live reads)
//! - `sink`      `EventSink` that feeds the hub and the store
//! - `workspace` per-run directories and optional git clone

pub mod hub;
pub mod manager;
pub mod remote;
pub mod sink;
pub mod workspace;

pub use manager::{
    CancelOutcome, CreateRunError, Executor, IngestError, MAX_EVENT_OUTPUT, RigExecutor,
    RunManager, RunnerConfig,
};
pub use remote::RemoteExecutor;
