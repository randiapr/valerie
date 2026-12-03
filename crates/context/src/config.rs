// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Configuration for `valerie-context` (TOML file + environment overrides).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;
use valerie_memory::embed::qwen3::{
    DEFAULT_BATCH_SIZE, DEFAULT_DIMENSION, DEFAULT_INTRA_THREADS, DEFAULT_MAX_TOKENS, Qwen3Config,
};

/// Shared internal bearer token authenticating `valerie-backend` -> `valerie-context` calls.
pub const ENV_CONTEXT_TOKEN: &str = "VALERIE_CONTEXT_TOKEN";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ServiceMode {
    /// Single writer per HelixDB database: bootstraps indexes and accepts reads + writes.
    #[default]
    Writer,
    /// Read-only replica sharing the same disk or S3/RustFS database: accepts reads only.
    Reader,
}

impl ServiceMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Writer => "writer",
            Self::Reader => "reader",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub mode: ServiceMode,
    pub storage: StorageConfig,
    pub cache: HybridCacheConfig,
    pub embedding: EmbeddingConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8789)),
            mode: ServiceMode::Writer,
            storage: StorageConfig::default(),
            cache: HybridCacheConfig::default(),
            embedding: EmbeddingConfig::default(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading context config {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("parsing context config {}", path.display()))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StorageConfig {
    /// In-memory object store (tests and ephemeral dev).
    Memory {
        #[serde(default = "default_database")]
        database: String,
    },
    /// Local filesystem object store (persistent single-host dev).
    Disk {
        root: PathBuf,
        #[serde(default = "default_database")]
        database: String,
    },
    /// S3-compatible object storage (AWS S3 or RustFS). Credentials come from standard
    /// `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` environment variables.
    S3 {
        bucket: String,
        #[serde(default = "default_region")]
        region: String,
        #[serde(default)]
        endpoint: Option<String>,
        #[serde(default)]
        allow_http: bool,
        #[serde(default = "default_database")]
        database: String,
    },
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self::Memory {
            database: default_database(),
        }
    }
}

fn default_database() -> String {
    "valerie-context".to_owned()
}

fn default_region() -> String {
    "us-east-1".to_owned()
}

/// Bounded local NVMe hybrid cache settings used when `storage.kind = "s3"`.
///
/// Embedded HelixDB disables the disk cache by default on `ObjectStorage`, so enabling a hybrid
/// cache here keeps HNSW hops and SlateDB reads off S3 round-trips.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HybridCacheConfig {
    /// Enable the local disk tier on S3 object storage.
    pub enabled: bool,
    /// Root directory for SlateDB, object-store, and FTS disk cache tiers.
    pub dir: PathBuf,
    /// Vector HNSW memory budget in MiB.
    pub vector_memory_mib: u64,
    /// SlateDB in-memory block/meta cache budget in MiB.
    pub slate_memory_mib: usize,
    /// SlateDB Foyer disk cache budget in MiB.
    pub slate_disk_mib: usize,
    /// SlateDB object-store part disk cache budget in MiB.
    pub object_store_disk_mib: usize,
    /// FTS in-memory split cache budget in MiB.
    pub fts_memory_mib: u64,
    /// FTS disk cache budget in MiB.
    pub fts_disk_mib: usize,
}

impl Default for HybridCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: PathBuf::from("data/context-cache"),
            vector_memory_mib: 128,
            slate_memory_mib: 128,
            slate_disk_mib: 512,
            object_store_disk_mib: 1024,
            fts_memory_mib: 32,
            fts_disk_mib: 256,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmbeddingConfig {
    /// Directory where pinned ONNX weights and tokenizer are cached.
    pub cache_dir: PathBuf,
    /// Output embedding dimension (Matryoshka truncation, 32..=1024).
    pub dimension: usize,
    /// Hard token cap per input (bounds attention RAM/latency on CPU).
    pub max_tokens: usize,
    /// Maximum texts per ONNX forward pass.
    pub batch_size: usize,
    /// ONNX Runtime intra-op CPU threads.
    pub intra_threads: usize,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            cache_dir: PathBuf::from("data/context-models"),
            dimension: DEFAULT_DIMENSION,
            max_tokens: DEFAULT_MAX_TOKENS,
            batch_size: DEFAULT_BATCH_SIZE,
            intra_threads: DEFAULT_INTRA_THREADS,
        }
    }
}

impl EmbeddingConfig {
    pub fn to_qwen3(&self) -> Qwen3Config {
        Qwen3Config {
            cache_dir: self.cache_dir.clone(),
            dimension: self.dimension,
            max_tokens: self.max_tokens,
            batch_size: self.batch_size,
            intra_threads: self.intra_threads,
        }
    }
}
