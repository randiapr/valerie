// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Ephemeral compute worker for server-side agent runs (`valerie-runner`).
//!
//! Holds no durable storage: clones any requested repo into an ephemeral per-run directory,
//! executes `valerie-core`'s agent loop, streams NDJSON [`wire::RunnerFrame`] events back to
//! `valerie-backend`, and removes the workspace on completion.

pub mod api;
pub mod wire;
pub mod workspace;
