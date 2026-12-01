// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! valerie's token compression engine for tool output in model requests.
//!
//! The backend's model gateway hands every request body to [`Compressor::rewrite`] before it
//! goes upstream. Tool output that is large is replaced by a preview plus a marker naming a
//! hash; the original is stored on RustFS, and the agent gets it back with its `retrieve` tool
//! ([`Compressor::retrieve`]). Smaller output is only normalized (ANSI escapes, progress
//! redraws, runs of repeated lines).
//!
//! - [`engine`]  pure text transforms: normalize, classify the shape, render a preview, marker
//! - `dialect`   where tool output sits in Anthropic and Gemini request bodies
//! - `store`     originals as objects, one `compressed_blocks` row per stored block
//!
//! **Cache stability.** The client always sends its full, raw history and the gateway
//! recompresses all of it on every call. Every rewrite is a pure function of the block's text
//! and the [`Policy`] read at startup, so the prompt prefix the provider caches renders the same
//! way turn after turn. The only exception is a block whose original could not be stored: it is
//! sent unshortened (a marker never points at a missing original), and shortened on a later
//! call once storing works, which costs one cache miss.
//!
//! The ideas (normalize → shape → strategy → content-hash marker → retrieve) follow rtk's
//! compression engine; this implementation is valerie's own.

mod dialect;
pub mod engine;
pub mod policy;
mod retrieve;
mod store;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use serde_json::Value;
use tokio::task::JoinHandle;
use valerie_storage::{
    BootstrapError, ObjectError, ObjectStore, Storage, TableWriter, WriteError, bootstrap,
};
use valerie_types::RunId;

pub use dialect::Dialect;
pub use engine::marker::BlockId;
pub use policy::Policy;
pub use store::{BlockRow, COMPRESSED_BLOCKS, object_key};

use engine::marker::SIGNATURE;
use engine::normalize;
use engine::tokens::estimate;

/// What one call's rewrite did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallStats {
    /// Tool outputs replaced by a preview + marker.
    pub shortened: u64,
    /// Tool outputs only normalized.
    pub normalized: u64,
    /// Estimated tokens removed from the request.
    pub saved_tokens: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum RetrieveError {
    #[error("compression is off on this backend")]
    Disabled,
    #[error(transparent)]
    BadHash(#[from] engine::marker::BadBlockId),
    #[error(transparent)]
    Storage(#[from] ObjectError),
}

/// The engine plus its storage. Cheap to share behind an `Arc`.
pub struct Compressor {
    inner: Option<Inner>,
}

struct Inner {
    policy: Policy,
    objects: ObjectStore,
    decisions: TableWriter<BlockRow>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// Per open run: blocks whose original is stored, with their rendering, so later calls of
    /// the same conversation neither re-render nor re-store them.
    runs: Mutex<HashMap<RunId, HashMap<BlockId, Arc<str>>>>,
}

/// A block that is being shortened, waiting for its original to be stored.
struct Pending<'a> {
    text: &'a mut String,
    tool: String,
    id: BlockId,
    shortened: engine::Shortened,
}

impl Compressor {
    /// Rewrites nothing; [`Compressor::retrieve`] answers [`RetrieveError::Disabled`].
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    /// Creates the `compressed_blocks` table if needed and starts its writer. A disabled
    /// `policy` gives [`Compressor::disabled`].
    pub async fn start(storage: &Storage, policy: Policy) -> Result<Self, BootstrapError> {
        if !policy.enabled {
            return Ok(Self::disabled());
        }
        bootstrap(storage.catalog.as_ref(), &[&COMPRESSED_BLOCKS]).await?;
        let (decisions, task) = TableWriter::spawn(storage.catalog.clone(), storage.writer.clone());
        Ok(Self {
            inner: Some(Inner {
                policy,
                objects: storage.objects.clone(),
                decisions,
                task: Mutex::new(Some(task)),
                runs: Mutex::new(HashMap::new()),
            }),
        })
    }

    pub fn enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Rewrites the tool output in `body` (a `dialect` request of run `run`) in place.
    pub async fn rewrite(&self, run: RunId, dialect: Dialect, body: &mut Value) -> CallStats {
        let Some(inner) = &self.inner else {
            return CallStats::default();
        };
        let floor = inner.policy.floor();
        let mut stats = CallStats::default();
        let mut pending = Vec::new();
        for site in dialect::sites(dialect, body) {
            let text = site.text;
            if text.contains(SIGNATURE) {
                continue;
            }
            if estimate(text) >= floor {
                let id = BlockId::of(text);
                if let Some(rendered) = inner.known(run, id) {
                    stats.saved_tokens += estimate(text).saturating_sub(estimate(&rendered));
                    stats.shortened += 1;
                    *text = rendered.to_string();
                    continue;
                }
                if let Some(shortened) = engine::shorten(text, id, floor) {
                    pending.push(Pending {
                        text,
                        tool: site.tool,
                        id,
                        shortened,
                    });
                    continue;
                }
            }
            normalize_in_place(text, &mut stats);
        }

        // Deduplicate identical blocks within a single request so we never issue concurrent
        // puts or append duplicate `compressed_blocks` rows for the same `(run, block_id)`.
        let mut unique: Vec<usize> = Vec::with_capacity(pending.len());
        let mut seen: HashMap<BlockId, usize> = HashMap::new();
        for (idx, p) in pending.iter().enumerate() {
            seen.entry(p.id).or_insert_with(|| {
                let slot = unique.len();
                unique.push(idx);
                slot
            });
        }
        let stored = futures::future::join_all(unique.iter().map(|&idx| {
            let p = &pending[idx];
            inner.store(run, dialect, &p.tool, p.id, p.text.as_str(), &p.shortened)
        }))
        .await;
        for p in pending {
            let ok = stored[seen[&p.id]];
            if ok {
                stats.saved_tokens += p
                    .shortened
                    .original_tokens
                    .saturating_sub(p.shortened.tokens);
                stats.shortened += 1;
                inner.remember(run, p.id, &p.shortened.text);
                *p.text = p.shortened.text;
            } else {
                normalize_in_place(p.text, &mut stats);
            }
        }
        stats
    }

    /// The original text of block `hash` of run `run`, narrowed to `query` when one is given.
    /// `None` when the run has no such block.
    pub async fn retrieve(
        &self,
        run: RunId,
        hash: &str,
        query: Option<&str>,
    ) -> Result<Option<String>, RetrieveError> {
        let Some(inner) = &self.inner else {
            return Err(RetrieveError::Disabled);
        };
        let id: BlockId = hash.parse()?;
        let Some(bytes) = inner.objects.get(&object_key(run, id)).await? else {
            return Ok(None);
        };
        let original = String::from_utf8_lossy(&bytes);
        let cleaned = normalize::clean(&original);
        Ok(Some(retrieve::narrow(&cleaned, query).into_owned()))
    }

    /// Drops what this process remembers about `run` (its blocks stay stored).
    pub fn forget(&self, run: RunId) {
        if let Some(inner) = &self.inner {
            inner.runs.lock().expect("runs lock").remove(&run);
        }
    }

    /// Commits the queued `compressed_blocks` rows.
    pub async fn flush(&self) -> Result<(), WriteError> {
        match &self.inner {
            Some(inner) => inner.decisions.flush().await,
            None => Ok(()),
        }
    }

    /// Flushes and stops the writer. Call on graceful shutdown.
    pub async fn shutdown(&self) -> Result<(), WriteError> {
        let flushed = self.flush().await;
        if let Some(inner) = &self.inner
            && let Some(task) = inner.task.lock().expect("task lock").take()
        {
            task.abort();
        }
        flushed
    }
}

impl Inner {
    fn known(&self, run: RunId, id: BlockId) -> Option<Arc<str>> {
        self.runs
            .lock()
            .expect("runs lock")
            .get(&run)
            .and_then(|blocks| blocks.get(&id))
            .cloned()
    }

    fn remember(&self, run: RunId, id: BlockId, rendered: &str) {
        self.runs
            .lock()
            .expect("runs lock")
            .entry(run)
            .or_default()
            .insert(id, Arc::from(rendered));
    }

    /// Stores the original of a block being shortened, once. False when it could not be stored.
    async fn store(
        &self,
        run: RunId,
        dialect: Dialect,
        tool: &str,
        id: BlockId,
        original: &str,
        shortened: &engine::Shortened,
    ) -> bool {
        let key = object_key(run, id);
        // Already there from an earlier process (a resumed session): nothing to write.
        match self.objects.exists(&key).await {
            Ok(true) => return true,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(%run, block = %id, error = %e, "checking a stored original failed; sending the block unshortened");
                return false;
            }
        }
        if let Err(e) = self.objects.put(&key, original.as_bytes().to_vec()).await {
            tracing::warn!(%run, block = %id, error = %e, "storing an original failed; sending the block unshortened");
            return false;
        }
        let row = BlockRow {
            run_id: run,
            ts: Timestamp::now(),
            block_id: id,
            tool: Some(tool.to_owned()),
            vendor: dialect.as_str(),
            shape: shortened.shape.as_str(),
            strategy: shortened.strategy,
            original_tokens: shortened.original_tokens,
            compressed_tokens: shortened.tokens,
            object_key: key,
        };
        if let Err(e) = self.decisions.append(vec![row]).await {
            // The original is stored, so the block can still be shortened and retrieved.
            tracing::warn!(%run, block = %id, error = %e, "recording a compressed block failed");
        }
        true
    }
}

fn normalize_in_place(text: &mut String, stats: &mut CallStats) {
    if let std::borrow::Cow::Owned(normalized) = normalize::normalize(text) {
        stats.saved_tokens += estimate(text).saturating_sub(estimate(&normalized));
        stats.normalized += 1;
        *text = normalized;
    }
}

#[cfg(test)]
mod tests;
