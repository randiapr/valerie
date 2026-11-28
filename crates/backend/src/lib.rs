// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! valerie backend: HTTP API, server-side agent runs, and Iceberg storage.

pub mod api;
pub mod auth;
pub mod config;
pub mod error;
pub mod gateway;
pub mod memory;
pub mod runner;
pub mod state;
pub mod storage;
