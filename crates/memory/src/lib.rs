// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Long-term memory behind one trait, so retrieval backends can be swapped and compared on
//! the same benchmark.
//!
//! A *namespace* is one independent memory (one conversation, one user, one project). A
//! [`MemoryBackend`] opens or creates namespaces; a [`MemoryStore`] is one of them.
//!
//! Backends:
//! - [`remote`] (feature `remote`): HTTP client for the dedicated `valerie-context` service
//!   (embedded HelixDB v3.10.0 + local Qwen3-Embedding-0.6B).
//! - [`keyword`]: in memory, word overlap only. For lightweight dev and tests without a context service.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub mod context;
pub mod embed;
pub mod keyword;
#[cfg(feature = "remote")]
pub mod remote;
pub mod wire;

/// One thing to remember.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
    /// Caller-chosen id, unique within the namespace. Recall returns it, so callers can map
    /// hits back to their own source records.
    pub id: String,
    pub text: String,
    /// When the remembered thing happened, in seconds since the Unix epoch. Backends may use
    /// it for recency ranking.
    pub timestamp: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallMode {
    /// Keyword (BM25-style) retrieval only.
    Lexical,
    /// Embedding similarity only.
    Semantic,
    /// Both, fused.
    #[default]
    Hybrid,
}

impl std::str::FromStr for RecallMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "lexical" => Ok(Self::Lexical),
            "semantic" => Ok(Self::Semantic),
            "hybrid" => Ok(Self::Hybrid),
            other => Err(format!(
                "unknown recall mode `{other}` (lexical, semantic, hybrid)"
            )),
        }
    }
}

impl std::fmt::Display for RecallMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Lexical => "lexical",
            Self::Semantic => "semantic",
            Self::Hybrid => "hybrid",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallQuery {
    pub text: String,
    /// Maximum number of hits.
    pub k: usize,
    #[serde(default)]
    pub mode: RecallMode,
}

/// What a recall returned.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Recall {
    /// Best first.
    pub hits: Vec<RecallHit>,
    /// Set when the backend could not run the requested mode and answered another way
    /// (e.g. semantic-only), so benchmarks can count and report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecallHit {
    /// The [`MemoryRecord::id`] this hit came from.
    pub id: String,
    pub text: String,
    pub score: Option<f32>,
    /// The record's [`MemoryRecord::timestamp`], when the backend can tell.
    pub timestamp: Option<i64>,
}

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("invalid namespace `{0}`: use 1-128 letters, digits, `-`, `_` or `.`")]
    Namespace(String),
    #[error("duplicate record id `{0}` in one namespace")]
    DuplicateId(String),
    #[error("embedding model: {0}")]
    Model(String),
    #[error("{backend}: {message}")]
    Backend {
        backend: &'static str,
        message: String,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = MemoryError> = std::result::Result<T, E>;

/// One namespace of memories.
#[async_trait]
pub trait MemoryStore: Send + Sync {
    /// Adds records. They become searchable after [`commit`](Self::commit).
    async fn put(&self, records: Vec<MemoryRecord>) -> Result<()>;
    /// Makes everything put so far durable and searchable.
    async fn commit(&self) -> Result<()>;
    /// Up to `query.k` hits, best first.
    async fn recall(&self, query: RecallQuery) -> Result<Recall>;
    /// Records committed so far.
    async fn count(&self) -> Result<usize>;
}

/// Opens and creates namespaces.
#[async_trait]
pub trait MemoryBackend: Send + Sync {
    /// Recorded with benchmark results, e.g. `helix-db v3.10.0 embedded (writer) + qwen3-embedding-0.6b-int8 (768d)`.
    fn describe(&self) -> String;
    /// An existing namespace whose last build was committed, if there is one.
    async fn open(&self, namespace: &str) -> Result<Option<Arc<dyn MemoryStore>>>;
    /// A new, empty namespace. Any existing one with that name is discarded.
    async fn create(&self, namespace: &str) -> Result<Arc<dyn MemoryStore>>;
    /// The namespace to keep adding to: the committed one if there is one, else a new one.
    /// Backends whose [`open`](Self::open) can return `None` for a namespace that still holds
    /// committed records (e.g. one written in an older format) must override this so that it
    /// fails instead of discarding them.
    async fn open_or_create(&self, namespace: &str) -> Result<Arc<dyn MemoryStore>> {
        match self.open(namespace).await? {
            Some(store) => Ok(store),
            None => self.create(namespace).await,
        }
    }
}

/// Namespaces become file names, so keep them to a safe alphabet.
pub fn validate_namespace(ns: &str) -> Result<()> {
    let ok = (1..=128).contains(&ns.len())
        && !ns.starts_with('.')
        && ns
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(MemoryError::Namespace(ns.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaces_are_file_safe() {
        for ok in ["conv-26-dialog", "user_42", "a.b"] {
            assert!(validate_namespace(ok).is_ok(), "{ok}");
        }
        for bad in ["", "../x", "a/b", ".hidden", "a b", &"x".repeat(129)] {
            assert!(validate_namespace(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn recall_mode_round_trips() {
        for m in [
            RecallMode::Lexical,
            RecallMode::Semantic,
            RecallMode::Hybrid,
        ] {
            assert_eq!(m.to_string().parse::<RecallMode>().unwrap(), m);
        }
    }
}
