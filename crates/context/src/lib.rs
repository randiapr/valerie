// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Dedicated `valerie-context` service: embedded HelixDB (memory, disk, or S3/RustFS with
//! bounded hybrid NVMe caches and writer/reader roles) paired with an in-process
//! `Qwen3-Embedding-0.6B` ONNX embedder.

pub mod api;
pub mod config;
pub mod helix;
pub mod sdlc;
