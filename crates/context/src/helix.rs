// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Embedded HelixDB v3.10.1 [`MemoryBackend`] and [`MemoryStore`] implementation.
//!
//! - Holds [`Arc<HelixDB>`] directly via `HelixDB::open_with_config` (writer) or
//!   `HelixDB::open_reader_with_config` (reader), with embedded telemetry explicitly disabled
//!   (`QueryTelemetry::Disabled`).
//! - On S3/RustFS (`StorageConfig::S3`), enables a bounded `CacheMode::Hybrid` local NVMe cache
//!   so HNSW hops and SlateDB reads avoid S3 round-trips.
//! - Uses tenant-partitioned (`namespace`) cosine vector and Tantivy BM25 text indexes with
//!   strong search consistency (default in HelixDB) and native single-snapshot hybrid search
//!   (`hybrid_search_nodes` with `RrfK::DEFAULT`), so every committed `put` is immediately
//!   searchable with zero batch-rebuild delay.
//! - Reads [`StorageState`] directly from SlateDB's status channel (zero I/O, updated even while
//!   idle) for liveness/readiness probes and exposes [`HelixContextBackend::flush_writer_memtable`]
//!   and [`HelixContextBackend::close`] for clean writer handoff and graceful shutdown.
//! - Retries transient `index_backpressure` errors (guaranteed rejected without effect by HelixDB)
//!   with bounded exponential backoff.

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use helix_db::dsl::prelude::*;
use helix_db::{
    CacheMode, DbConfig, FtsHybridCacheConfig, FtsWarmConfig, HelixDB, HelixDbSource,
    IndexDdlReceipt, IndexOperationStatus, ObjectStoreWarmLevel, QueryErrorCode,
    SlateHybridCacheConfig, SlateObjectStoreCacheSettings, SlateWarmConfig, VectorMemoryBudget,
    VectorMemorySettings, VectorPartWarm,
};
use helix_db_engine::config::QueryTelemetry;
use helix_db_engine::error::HelixDbError;
use helix_db_engine::{ObjectStorageBucket, StorageState};
use serde_json::Value;
use valerie_memory::embed::Embedder;
use valerie_memory::{
    MemoryBackend, MemoryError, MemoryRecord, MemoryStore, Recall, RecallHit, RecallMode,
    RecallQuery, Result, validate_namespace,
};

use crate::config::{HybridCacheConfig, ServiceMode, StorageConfig};

const BACKEND: &str = "helix-db";
/// Schema format version recorded in `NamespaceMeta`; bumped if node layout changes.
const FORMAT: u32 = 1;
const LABEL_META: &str = "NamespaceMeta";
const LABEL_RECORD: &str = "MemoryRecord";
/// Maximum records inserted in one transactional `write_batch`.
///
/// HelixDB v3.10.1 scales optimizer limits per batch root and leases 1M node/edge IDs at a time.
const WRITE_BATCH_SIZE: usize = 128;
/// Maximum retry attempts when HelixDB returns retryable `index_backpressure`.
const BACKPRESSURE_MAX_ATTEMPTS: usize = 5;
const BACKPRESSURE_INITIAL_BACKOFF_MS: u64 = 25;
/// Hard per-arm `k` ceiling enforced by HelixDB `v3.10.1` hybrid search (`MAX_SEARCH_RESULT_COUNT`).
pub(crate) const MAX_SEARCH_K: usize = 800;
const MIB: usize = 1024 * 1024;
const MIB_U64: u64 = 1024 * 1024;

/// Computes valid `(arm_k, limit)` bounds for HelixDB `v3.10.1` native hybrid search.
///
/// HelixDB rejects `arm_k == 0`, `arm_k > 800`, or `limit > arm_k * 2` with
/// `400 invalid_search_result_count`.
pub(crate) fn hybrid_search_bounds(
    requested_limit: usize,
    overfetch_factor: usize,
) -> (usize, usize) {
    let limit_req = requested_limit.max(1);
    let arm_k = limit_req
        .saturating_mul(overfetch_factor.max(1))
        .clamp(10, MAX_SEARCH_K);
    let limit = limit_req.clamp(1, arm_k.saturating_mul(2));
    (arm_k, limit)
}

pub struct HelixContextBackend {
    db: Arc<HelixDB>,
    embedder: Arc<dyn Embedder>,
    mode: ServiceMode,
}

impl HelixContextBackend {
    /// Opens an embedded HelixDB instance against `storage` in `mode` (`Writer` or `Reader`).
    ///
    /// In `Writer` mode, idempotently creates and waits for all required secondary, unique edge,
    /// vector, BM25 text, and substring indexes before returning.
    pub async fn open(
        storage: &StorageConfig,
        cache: &HybridCacheConfig,
        mode: ServiceMode,
        embedder: Arc<dyn Embedder>,
    ) -> Result<Self> {
        if let StorageConfig::Disk { root, .. } = storage {
            std::fs::create_dir_all(root)?;
        }
        let source = build_source(storage);
        let db_config = build_db_config(&source, storage, cache)?;
        let db = match mode {
            ServiceMode::Writer => HelixDB::open_with_config(source, db_config).await,
            ServiceMode::Reader => HelixDB::open_reader_with_config(source, db_config).await,
        }
        .map_err(|e| backend_err(format!("opening embedded helix-db: {e}")))?;

        let backend = Self {
            db: Arc::new(db),
            embedder,
            mode,
        };

        if mode == ServiceMode::Writer {
            backend.ensure_indexes().await?;
        }

        Ok(backend)
    }

    pub fn mode(&self) -> ServiceMode {
        self.mode
    }

    pub fn model_name(&self) -> &str {
        self.embedder.model_name()
    }

    pub fn dimension(&self) -> usize {
        self.embedder.dimension()
    }

    /// Current SlateDB storage state read without I/O.
    pub fn storage_state(&self) -> StorageState {
        self.db.storage_state()
    }

    /// True once SlateDB reports that a newer writer fenced this handle.
    pub fn is_fenced(&self) -> bool {
        self.db.storage_state() == StorageState::Fenced
    }

    /// True when storage is open and every index family has its runtime authority.
    pub fn is_ready(&self) -> bool {
        self.db.storage_state() == StorageState::Open
            && self.db.index_runtime_readiness().is_ready()
    }

    /// Mirrors HelixDB's own server liveness contract: a fenced writer stays live (while
    /// failing readiness) so process supervisors do not restart it into a fencing loop with the
    /// newer writer; `Failed` and `Closed` handles report unhealthy.
    pub fn is_live(&self) -> bool {
        matches!(
            self.db.storage_state(),
            StorageState::Open | StorageState::Fenced
        )
    }

    /// Flushes the writer's memtable to an L0 SST so a successor writer opening the store does
    /// not need to replay the entire WAL backlog (HelixDB handoff flush).
    pub async fn flush_writer_memtable(&self) -> Result<()> {
        if self.mode == ServiceMode::Reader {
            return Err(backend_err("cannot flush memtable on read-only replica"));
        }
        self.db
            .flush_writer_memtable()
            .await
            .map_err(map_helix_error)
    }

    /// Flushes pending state, stops background index tasks, and closes SlateDB cleanly.
    pub async fn close(&self) -> Result<()> {
        self.db.close().await.map_err(map_helix_error)
    }

    pub(crate) fn embedder(&self) -> &Arc<dyn Embedder> {
        &self.embedder
    }

    pub(crate) async fn exec(&self, req: QueryRequest) -> Result<Value> {
        exec_json(&self.db, &req).await
    }

    async fn ensure_indexes(&self) -> Result<()> {
        let dim = NonZeroUsize::new(self.embedder.dimension())
            .ok_or_else(|| MemoryError::Model("embedding dimension must be non-zero".into()))?;

        let batch = write_batch()
            .var_as(
                "meta_ns",
                g().create_index_if_not_exists(IndexSpec::node_unique_equality(
                    LABEL_META,
                    "namespace",
                )),
            )
            .var_as(
                "rec_key",
                g().create_index_if_not_exists(IndexSpec::node_unique_equality(
                    LABEL_RECORD,
                    "ns_record_id",
                )),
            )
            .var_as(
                "rec_ns",
                g().create_index_if_not_exists(IndexSpec::node_equality(LABEL_RECORD, "namespace")),
            )
            .var_as(
                "rec_vec",
                g().create_vector_index_nodes(
                    LABEL_RECORD,
                    "embedding",
                    dim,
                    VectorDistanceMetric::Cosine,
                    Some("namespace"),
                ),
            )
            .var_as(
                "rec_txt",
                g().create_text_index_nodes(LABEL_RECORD, "text", Some("namespace")),
            )
            .var_as(
                "ctx_key",
                g().create_index_if_not_exists(IndexSpec::node_unique_equality(
                    crate::sdlc::LABEL_CONTEXT,
                    "ns_node_id",
                )),
            )
            .var_as(
                "ctx_ns",
                g().create_index_if_not_exists(IndexSpec::node_equality(
                    crate::sdlc::LABEL_CONTEXT,
                    "namespace",
                )),
            )
            .var_as(
                "ctx_stage",
                g().create_index_if_not_exists(IndexSpec::node_equality(
                    crate::sdlc::LABEL_CONTEXT,
                    "stage",
                )),
            )
            .var_as(
                "ctx_status",
                g().create_index_if_not_exists(IndexSpec::node_equality(
                    crate::sdlc::LABEL_CONTEXT,
                    "status",
                )),
            )
            .var_as(
                "ctx_vec",
                g().create_vector_index_nodes(
                    crate::sdlc::LABEL_CONTEXT,
                    "embedding",
                    dim,
                    VectorDistanceMetric::Cosine,
                    Some("namespace"),
                ),
            )
            .var_as(
                "ctx_txt",
                g().create_text_index_nodes(
                    crate::sdlc::LABEL_CONTEXT,
                    "search_text",
                    Some("namespace"),
                ),
            )
            .var_as(
                "ctx_sub",
                g().create_index_if_not_exists(IndexSpec::node_substring(
                    crate::sdlc::LABEL_CONTEXT,
                    "search_text",
                )),
            )
            .var_as(
                "ctx_edge_sup",
                g().create_index_if_not_exists(IndexSpec::edge_unique_equality(
                    crate::sdlc::EDGE_SUPERSEDES,
                    crate::sdlc::PROP_EDGE_KEY,
                )),
            )
            .var_as(
                "ctx_edge_res",
                g().create_index_if_not_exists(IndexSpec::edge_unique_equality(
                    crate::sdlc::EDGE_RESOLVED_BY,
                    crate::sdlc::PROP_EDGE_KEY,
                )),
            )
            .returning([
                "meta_ns",
                "rec_key",
                "rec_ns",
                "rec_vec",
                "rec_txt",
                "ctx_key",
                "ctx_ns",
                "ctx_stage",
                "ctx_status",
                "ctx_vec",
                "ctx_txt",
                "ctx_sub",
                "ctx_edge_sup",
                "ctx_edge_res",
            ]);

        let resp = self.exec(QueryRequest::write(batch)).await?;
        let mut op_ids = Vec::new();
        for key in [
            "meta_ns",
            "rec_key",
            "rec_ns",
            "rec_vec",
            "rec_txt",
            "ctx_key",
            "ctx_ns",
            "ctx_stage",
            "ctx_status",
            "ctx_vec",
            "ctx_txt",
            "ctx_sub",
            "ctx_edge_sup",
            "ctx_edge_res",
        ] {
            let receipt: IndexDdlReceipt = serde_json::from_value(resp[key].clone())
                .map_err(|e| backend_err(format!("decoding index DDL receipt `{key}`: {e}")))?;
            match receipt {
                IndexDdlReceipt::Accepted { operation_id, .. }
                | IndexDdlReceipt::ExistingOperation { operation_id } => {
                    op_ids.push(operation_id.to_string());
                }
                IndexDdlReceipt::AlreadyActive { .. } => {}
            }
        }
        for op_id in op_ids {
            self.wait_for_index_op(&op_id).await?;
        }
        Ok(())
    }

    async fn wait_for_index_op(&self, operation_id: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let req = QueryRequest::read(
                read_batch()
                    .var_as("status", g().get_index_operation(operation_id.to_owned()))
                    .returning(["status"]),
            );
            let resp = self.exec(req).await?;
            let status: IndexOperationStatus = serde_json::from_value(resp["status"].clone())
                .map_err(|e| {
                    backend_err(format!(
                        "decoding status for index operation {operation_id}: {e} ({resp})"
                    ))
                })?;
            match status {
                IndexOperationStatus::Succeeded { .. } => return Ok(()),
                IndexOperationStatus::Queued { .. } | IndexOperationStatus::Running { .. } => {}
                IndexOperationStatus::Blocked {
                    blocker_code,
                    message,
                    ..
                } => {
                    return Err(backend_err(format!(
                        "index operation {operation_id} blocked ({blocker_code:?}): {}",
                        message.as_deref().unwrap_or("no diagnostic message")
                    )));
                }
                IndexOperationStatus::Aborted { .. } => {
                    return Err(backend_err(format!(
                        "index operation {operation_id} was aborted"
                    )));
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(backend_err(format!(
                    "index operation {operation_id} timed out waiting to activate"
                )));
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    async fn read_namespace_meta(&self, namespace: &str) -> Result<Option<NamespaceMeta>> {
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "meta",
                    g().n_with_label_where(LABEL_META, SourcePredicate::eq("namespace", namespace))
                        .value_map(Some(vec!["namespace", "format", "model", "dim"])),
                )
                .returning(["meta"]),
        );
        let resp = self.exec(req).await?;
        let Some(rows) = resp["meta"].as_array() else {
            return Ok(None);
        };
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let format = row["format"].as_u64().unwrap_or(0) as u32;
        let model = row["model"].as_str().unwrap_or_default().to_owned();
        let dim = row["dim"].as_u64().unwrap_or(0) as usize;
        Ok(Some(NamespaceMeta { format, model, dim }))
    }

    fn meta_matches(&self, meta: &NamespaceMeta) -> bool {
        meta.format == FORMAT
            && meta.model == self.embedder.model_name()
            && meta.dim == self.embedder.dimension()
    }

    fn store_for(&self, namespace: &str) -> Arc<dyn MemoryStore> {
        Arc::new(HelixContextStore {
            db: self.db.clone(),
            embedder: self.embedder.clone(),
            namespace: namespace.to_owned(),
            mode: self.mode,
        })
    }
}

#[derive(Debug, Clone)]
struct NamespaceMeta {
    format: u32,
    model: String,
    dim: usize,
}

#[async_trait]
impl MemoryBackend for HelixContextBackend {
    fn describe(&self) -> String {
        format!(
            "helix-db v3.10.1 embedded ({}) + {}",
            self.mode.as_str(),
            self.embedder.describe()
        )
    }

    async fn open(&self, namespace: &str) -> Result<Option<Arc<dyn MemoryStore>>> {
        validate_namespace(namespace)?;
        let Some(meta) = self.read_namespace_meta(namespace).await? else {
            return Ok(None);
        };
        if !self.meta_matches(&meta) {
            return Ok(None);
        }
        Ok(Some(self.store_for(namespace)))
    }

    async fn create(&self, namespace: &str) -> Result<Arc<dyn MemoryStore>> {
        validate_namespace(namespace)?;
        if self.mode == ServiceMode::Reader {
            return Err(backend_err("cannot create namespace on read-only replica"));
        }
        // Drop any previous records and metadata for this namespace, then write fresh metadata.
        let drop_req = QueryRequest::write(
            write_batch()
                .var_as(
                    "dropped_records",
                    g().n_with_label_where(
                        LABEL_RECORD,
                        SourcePredicate::eq("namespace", namespace),
                    )
                    .drop()
                    .count(),
                )
                .var_as(
                    "dropped_meta",
                    g().n_with_label_where(LABEL_META, SourcePredicate::eq("namespace", namespace))
                        .drop()
                        .count(),
                )
                .returning(["dropped_records", "dropped_meta"]),
        );
        self.exec(drop_req).await?;

        let add_meta = QueryRequest::write(
            write_batch()
                .var_as(
                    "meta",
                    g().add_n(
                        LABEL_META,
                        vec![
                            ("namespace", PropertyInput::from(namespace)),
                            ("format", PropertyInput::from(i64::from(FORMAT))),
                            ("model", PropertyInput::from(self.embedder.model_name())),
                            ("dim", PropertyInput::from(self.embedder.dimension() as i64)),
                        ],
                    )
                    .count(),
                )
                .returning(["meta"]),
        );
        self.exec(add_meta).await?;
        Ok(self.store_for(namespace))
    }

    async fn open_or_create(&self, namespace: &str) -> Result<Arc<dyn MemoryStore>> {
        validate_namespace(namespace)?;
        if let Some(meta) = self.read_namespace_meta(namespace).await? {
            if self.meta_matches(&meta) {
                return Ok(self.store_for(namespace));
            }
            return Err(backend_err(format!(
                "namespace `{namespace}` was written as format {} with {} ({}d), \
                 but this service uses format {FORMAT} with {} ({}d); refusing to discard it",
                meta.format,
                meta.model,
                meta.dim,
                self.embedder.model_name(),
                self.embedder.dimension()
            )));
        }
        self.create(namespace).await
    }
}

struct HelixContextStore {
    db: Arc<HelixDB>,
    embedder: Arc<dyn Embedder>,
    namespace: String,
    mode: ServiceMode,
}

impl HelixContextStore {
    async fn exec(&self, req: QueryRequest) -> Result<Value> {
        exec_json(&self.db, &req).await
    }

    async fn check_existing_ids(&self, records: &[MemoryRecord]) -> Result<()> {
        for chunk in records.chunks(WRITE_BATCH_SIZE) {
            let mut batch = read_batch();
            let mut names = Vec::with_capacity(chunk.len());
            for (idx, rec) in chunk.iter().enumerate() {
                let name = format!("e{idx}");
                let key = composite_key(&self.namespace, &rec.id);
                batch = batch.var_as(
                    &name,
                    g().n_with_label_where(LABEL_RECORD, SourcePredicate::eq("ns_record_id", key))
                        .exists(),
                );
                names.push(name);
            }
            let resp = self
                .exec(QueryRequest::read(batch.returning(names.clone())))
                .await?;
            for (name, rec) in names.iter().zip(chunk.iter()) {
                if resp[name].as_bool() == Some(true) {
                    return Err(MemoryError::DuplicateId(rec.id.clone()));
                }
            }
        }
        Ok(())
    }

    async fn semantic_hits(&self, query: &str, k: usize) -> Result<Vec<RecallHit>> {
        let vec = self.embedder.embed_query(query, None).await?;
        let k = k.clamp(1, MAX_SEARCH_K);
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "hits",
                    g().vector_search_nodes(
                        LABEL_RECORD,
                        "embedding",
                        vec,
                        k,
                        Some(PropertyValue::String(self.namespace.clone())),
                    )
                    .value_map(Some(vec![
                        "record_id",
                        "text",
                        "timestamp",
                        "$distance",
                    ])),
                )
                .returning(["hits"]),
        );
        let resp = self.exec(req).await?;
        Ok(parse_vector_hits(&resp["hits"]))
    }

    async fn lexical_hits(&self, query: &str, k: usize) -> Result<Vec<RecallHit>> {
        let k = k.clamp(1, MAX_SEARCH_K);
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "hits",
                    g().text_search_nodes(
                        LABEL_RECORD,
                        "text",
                        query,
                        k,
                        Some(PropertyValue::String(self.namespace.clone())),
                    )
                    .value_map(Some(vec![
                        "record_id",
                        "text",
                        "timestamp",
                        "$score",
                    ])),
                )
                .returning(["hits"]),
        );
        let resp = self.exec(req).await?;
        Ok(parse_text_hits(&resp["hits"]))
    }

    async fn hybrid_hits(&self, query: &str, k: usize) -> Result<Vec<RecallHit>> {
        let vec = self.embedder.embed_query(query, None).await?;
        let (arm_k, limit) = hybrid_search_bounds(k, 3);
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "hits",
                    g().hybrid_search_nodes(
                        LABEL_RECORD,
                        HybridVectorArm::new("embedding", vec, arm_k),
                        HybridTextArm::new("text", query, arm_k),
                        limit,
                        RrfK::DEFAULT,
                        Some(PropertyInput::from(self.namespace.as_str())),
                    )
                    .value_map(Some(vec![
                        "record_id",
                        "text",
                        "timestamp",
                        "$rrf_score",
                    ])),
                )
                .returning(["hits"]),
        );
        let resp = self.exec(req).await?;
        Ok(parse_hybrid_hits(&resp["hits"]))
    }
}

#[async_trait]
impl MemoryStore for HelixContextStore {
    async fn put(&self, records: Vec<MemoryRecord>) -> Result<()> {
        if self.mode == ServiceMode::Reader {
            return Err(backend_err("cannot write records on read-only replica"));
        }
        if records.is_empty() {
            return Ok(());
        }
        let mut seen = HashSet::with_capacity(records.len());
        for rec in &records {
            if !seen.insert(rec.id.as_str()) {
                return Err(MemoryError::DuplicateId(rec.id.clone()));
            }
        }
        self.check_existing_ids(&records).await?;

        let texts: Vec<&str> = records.iter().map(|r| r.text.as_str()).collect();
        let embeddings = self.embedder.embed_documents(&texts).await?;

        for (chunk_idx, rec_chunk) in records.chunks(WRITE_BATCH_SIZE).enumerate() {
            let offset = chunk_idx * WRITE_BATCH_SIZE;
            let mut batch = write_batch();
            let mut names = Vec::with_capacity(rec_chunk.len());
            for (i, rec) in rec_chunk.iter().enumerate() {
                let emb = embeddings[offset + i].clone();
                let name = format!("n{i}");
                let mut props: Vec<(&str, PropertyInput)> = vec![
                    ("namespace", PropertyInput::from(self.namespace.clone())),
                    ("record_id", PropertyInput::from(rec.id.clone())),
                    (
                        "ns_record_id",
                        PropertyInput::from(composite_key(&self.namespace, &rec.id)),
                    ),
                    ("text", PropertyInput::from(rec.text.clone())),
                    (
                        "embedding",
                        PropertyInput::from(PropertyValue::F32Array(emb)),
                    ),
                    ("active", PropertyInput::from(true)),
                ];
                if let Some(ts) = rec.timestamp {
                    props.push(("timestamp", PropertyInput::from(ts)));
                }
                batch = batch.var_as(&name, g().add_n(LABEL_RECORD, props).count());
                names.push(name);
            }
            self.exec(QueryRequest::write(batch.returning(names)))
                .await?;
        }
        Ok(())
    }

    async fn commit(&self) -> Result<()> {
        // Every write_batch commits durably to SlateDB with strong search consistency.
        Ok(())
    }

    async fn recall(&self, query: RecallQuery) -> Result<Recall> {
        let k = query.k.max(1);
        let text = query.text.trim();
        if text.is_empty() {
            return Ok(Recall::default());
        }

        match query.mode {
            RecallMode::Semantic => Ok(Recall {
                hits: self.semantic_hits(text, k).await?,
                fallback: None,
            }),
            RecallMode::Lexical => Ok(Recall {
                hits: self.lexical_hits(text, k).await?,
                fallback: None,
            }),
            RecallMode::Hybrid => Ok(Recall {
                hits: self.hybrid_hits(text, k).await?,
                fallback: None,
            }),
        }
    }

    async fn count(&self) -> Result<usize> {
        let req = QueryRequest::read(
            read_batch()
                .var_as(
                    "n",
                    g().n_with_label_where(
                        LABEL_RECORD,
                        SourcePredicate::eq("namespace", self.namespace.clone()),
                    )
                    .count(),
                )
                .returning(["n"]),
        );
        let resp = self.exec(req).await?;
        let count = resp["n"]
            .as_u64()
            .or_else(|| resp["n"].as_array().and_then(|a| a.first()?.as_u64()))
            .unwrap_or(0);
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }
}

async fn exec_json(db: &HelixDB, req: &QueryRequest) -> Result<Value> {
    let encoded = serde_json::to_vec(req)
        .map_err(|e| backend_err(format!("serializing helix query request: {e}")))?;

    for attempt in 0..BACKPRESSURE_MAX_ATTEMPTS {
        match db.query_json(&encoded).await {
            Ok(mut bytes) => {
                return simd_json::from_slice(&mut bytes)
                    .map_err(|e| backend_err(format!("decoding helix query response: {e}")));
            }
            Err(err)
                if err.error_code() == QueryErrorCode::IndexBackpressure
                    && attempt + 1 < BACKPRESSURE_MAX_ATTEMPTS =>
            {
                let delay = Duration::from_millis(BACKPRESSURE_INITIAL_BACKOFF_MS << attempt);
                tracing::warn!(
                    attempt = attempt + 1,
                    delay_ms = delay.as_millis() as u64,
                    error = %err,
                    "retrying helix query after transient index_backpressure"
                );
                tokio::time::sleep(delay).await;
            }
            Err(err) => return Err(map_helix_error(err)),
        }
    }
    unreachable!("backpressure retry loop always returns on its final attempt")
}

fn map_helix_error(err: HelixDbError) -> MemoryError {
    if err.error_code() == QueryErrorCode::WriterFencedCommitOutcomeUnknown {
        tracing::error!(
            error = %err,
            "embedded helix-db writer was fenced by another writer"
        );
    }
    backend_err(err)
}

fn composite_key(namespace: &str, record_id: &str) -> String {
    format!("{namespace}\0{record_id}")
}

fn build_source(storage: &StorageConfig) -> HelixDbSource {
    match storage {
        StorageConfig::Memory { database } => HelixDbSource::InMemory {
            database: database.clone(),
        },
        StorageConfig::Disk { root, database } => HelixDbSource::Disk {
            root: root.clone(),
            database: database.clone(),
        },
        StorageConfig::S3 {
            bucket,
            region,
            endpoint,
            allow_http,
            database,
        } => HelixDbSource::ObjectStorage {
            database: database.clone(),
            bucket: ObjectStorageBucket::S3 {
                name: bucket.clone(),
                region: region.clone(),
                endpoint: endpoint.clone(),
                allow_http: *allow_http,
            },
        },
    }
}

fn build_db_config(
    source: &HelixDbSource,
    storage: &StorageConfig,
    cache_cfg: &HybridCacheConfig,
) -> Result<DbConfig> {
    let config = source
        .embedded_default_config()
        .with_query_telemetry(QueryTelemetry::Disabled);
    if !matches!(storage, StorageConfig::S3 { .. }) || !cache_cfg.enabled {
        return Ok(config);
    }

    let slate_dir = cache_cfg.dir.join("slate");
    let obj_dir = cache_cfg.dir.join("objects");
    let fts_dir = cache_cfg.dir.join("fts");
    std::fs::create_dir_all(&slate_dir)?;
    std::fs::create_dir_all(&obj_dir)?;
    std::fs::create_dir_all(&fts_dir)?;

    let slate_db = SlateHybridCacheConfig::try_new(
        cache_cfg.slate_memory_mib.max(16) * MIB,
        &slate_dir,
        cache_cfg.slate_disk_mib.max(64) * MIB,
    )
    .map_err(backend_err)?;

    let object_store = SlateObjectStoreCacheSettings::try_new(
        &obj_dir,
        Some(cache_cfg.object_store_disk_mib.max(64) * MIB),
        4 * MIB,
        true,
        ObjectStoreWarmLevel::L0,
        Some(Duration::from_secs(300)),
        256,
    )
    .map_err(backend_err)?
    .with_vector_part_warm(VectorPartWarm::Background);

    let fts = FtsHybridCacheConfig::try_new(
        cache_cfg.fts_memory_mib.max(16) * MIB_U64,
        &fts_dir,
        cache_cfg.fts_disk_mib.max(32) * MIB,
        FtsWarmConfig::default(),
        60,
    )
    .map_err(backend_err)?;

    let vector_settings = VectorMemorySettings::try_new(
        VectorMemoryBudget::bounded(cache_cfg.vector_memory_mib.max(32) * MIB_U64)
            .map_err(backend_err)?,
        5,
    )
    .map_err(backend_err)?;

    let cache = helix_db::CacheConfig::new(
        vector_settings,
        CacheMode::Hybrid {
            slate_db,
            object_store,
            slate_warm: SlateWarmConfig::default(),
            fts: Some(fts),
        },
    );
    Ok(config.with_cache(cache))
}

fn parse_vector_hits(val: &Value) -> Vec<RecallHit> {
    let Some(rows) = val.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let id = row.get("record_id")?.as_str()?.to_owned();
            let text = row.get("text")?.as_str()?.to_owned();
            let timestamp = row.get("timestamp").and_then(Value::as_i64);
            // Cosine distance is in [0, 2]; convert to descending similarity score.
            let score = row
                .get("$distance")
                .and_then(Value::as_f64)
                .map(|d| (1.0 - d) as f32);
            Some(RecallHit {
                id,
                text,
                score,
                timestamp,
            })
        })
        .collect()
}

fn parse_text_hits(val: &Value) -> Vec<RecallHit> {
    let Some(rows) = val.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let id = row.get("record_id")?.as_str()?.to_owned();
            let text = row.get("text")?.as_str()?.to_owned();
            let timestamp = row.get("timestamp").and_then(Value::as_i64);
            let score = row.get("$score").and_then(Value::as_f64).map(|s| s as f32);
            Some(RecallHit {
                id,
                text,
                score,
                timestamp,
            })
        })
        .collect()
}

fn parse_hybrid_hits(val: &Value) -> Vec<RecallHit> {
    let Some(rows) = val.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let id = row.get("record_id")?.as_str()?.to_owned();
            let text = row.get("text")?.as_str()?.to_owned();
            let timestamp = row.get("timestamp").and_then(Value::as_i64);
            let score = row
                .get("$rrf_score")
                .and_then(Value::as_f64)
                .map(|s| s as f32);
            Some(RecallHit {
                id,
                text,
                score,
                timestamp,
            })
        })
        .collect()
}

pub(crate) fn backend_err(e: impl std::fmt::Display) -> MemoryError {
    MemoryError::Backend {
        backend: BACKEND,
        message: e.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use valerie_memory::embed::truncate_and_normalize;

    /// Fast deterministic bag-of-words hashed embedder for in-memory HelixDB tests without ONNX
    /// model downloads.
    pub struct HashEmbedder {
        pub model: String,
        pub dim: usize,
    }

    impl HashEmbedder {
        pub fn new(dim: usize) -> Self {
            Self {
                model: "test-hash".to_owned(),
                dim,
            }
        }

        fn encode(&self, text: &str) -> Result<Vec<f32>> {
            let mut v = vec![0.0_f32; self.dim];
            let mut any = false;
            for word in text
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
            {
                let mut h: u64 = 0xcbf29ce484222325;
                for b in word.to_ascii_lowercase().as_bytes() {
                    h ^= u64::from(*b);
                    h = h.wrapping_mul(0x100000001b3);
                }
                v[(h as usize) % self.dim] += 1.0;
                any = true;
            }
            if !any {
                v[0] = 1.0;
            }
            truncate_and_normalize(&v, self.dim)
        }
    }

    #[async_trait]
    impl Embedder for HashEmbedder {
        fn describe(&self) -> String {
            format!("{} ({}d)", self.model, self.dim)
        }

        fn model_name(&self) -> &str {
            &self.model
        }

        fn dimension(&self) -> usize {
            self.dim
        }

        async fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            texts.iter().map(|t| self.encode(t)).collect()
        }

        async fn embed_query(&self, query: &str, _instruction: Option<&str>) -> Result<Vec<f32>> {
            self.encode(query)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::HashEmbedder;
    use super::*;

    fn rec(id: &str, text: &str, ts: i64) -> MemoryRecord {
        MemoryRecord {
            id: id.into(),
            text: text.into(),
            timestamp: Some(ts),
        }
    }

    #[tokio::test]
    async fn embedded_helix_put_recall_hybrid_isolation_and_duplicates() {
        let storage = StorageConfig::Memory {
            database: "test-memory-db".into(),
        };
        let cache = HybridCacheConfig::default();
        let embedder: Arc<dyn Embedder> = Arc::new(HashEmbedder::new(64));

        let backend = HelixContextBackend::open(&storage, &cache, ServiceMode::Writer, embedder)
            .await
            .unwrap();
        assert_eq!(backend.storage_state(), StorageState::Open);
        assert!(backend.is_ready());
        assert!(backend.is_live());
        assert!(!backend.is_fenced());
        assert!(backend.describe().contains("helix-db v3.10.1"));

        assert!(backend.open("proj-a").await.unwrap().is_none());
        let store_a = backend.open_or_create("proj-a").await.unwrap();
        assert_eq!(store_a.count().await.unwrap(), 0);

        store_a
            .put(vec![
                rec("s1/1/user", "staging postgres listens on port 6543", 100),
                rec(
                    "s1/2/user",
                    "oauth callback redirects to localhost 8787",
                    200,
                ),
                rec(
                    "s1/3/fact",
                    "production uses rustfs bucket valerie-helix",
                    300,
                ),
            ])
            .await
            .unwrap();
        assert_eq!(store_a.count().await.unwrap(), 3);

        // Duplicate rejection: already stored and intra-batch.
        assert!(matches!(
            store_a.put(vec![rec("s1/1/user", "dup", 400)]).await,
            Err(MemoryError::DuplicateId(id)) if id == "s1/1/user"
        ));
        assert!(matches!(
            store_a
                .put(vec![rec("x", "one", 1), rec("x", "two", 2)])
                .await,
            Err(MemoryError::DuplicateId(id)) if id == "x"
        ));

        // Second namespace must stay isolated.
        let store_b = backend.create("proj-b").await.unwrap();
        store_b
            .put(vec![rec("b1", "staging postgres port 9999 in proj-b", 500)])
            .await
            .unwrap();
        assert_eq!(store_b.count().await.unwrap(), 1);

        // Strong search consistency: immediately recallable across all three modes without commit.
        for mode in [
            RecallMode::Semantic,
            RecallMode::Lexical,
            RecallMode::Hybrid,
        ] {
            let res = store_a
                .recall(RecallQuery {
                    text: "staging postgres port 6543".into(),
                    k: 2,
                    mode,
                })
                .await
                .unwrap();
            assert_eq!(res.fallback, None, "{mode}");
            assert_eq!(
                res.hits.first().map(|h| h.id.as_str()),
                Some("s1/1/user"),
                "{mode}: {res:?}"
            );
            assert!(
                res.hits.iter().all(|h| h.id != "b1"),
                "tenant isolation broken in {mode}"
            );
        }

        // `create` wipes the namespace cleanly.
        let fresh_a = backend.create("proj-a").await.unwrap();
        assert_eq!(fresh_a.count().await.unwrap(), 0);

        // Memtable flush and clean close transition storage state to Closed.
        backend.flush_writer_memtable().await.unwrap();
        backend.close().await.unwrap();
        assert_eq!(backend.storage_state(), StorageState::Closed);
        assert!(!backend.is_ready());
        assert!(!backend.is_live());
    }

    #[tokio::test]
    async fn disk_persistence_handoff_flush_and_model_drift_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StorageConfig::Disk {
            root: dir.path().to_owned(),
            database: "persist-db".into(),
        };
        let cache = HybridCacheConfig::default();

        {
            let backend = HelixContextBackend::open(
                &storage,
                &cache,
                ServiceMode::Writer,
                Arc::new(HashEmbedder::new(64)),
            )
            .await
            .unwrap();
            let store = backend.open_or_create("ns1").await.unwrap();
            store
                .put(vec![rec("r1", "helix embedded persists on disk", 42)])
                .await
                .unwrap();
            backend.flush_writer_memtable().await.unwrap();
            backend.close().await.unwrap();
        }

        // Reopen with same model/dim -> record survives.
        {
            let backend = HelixContextBackend::open(
                &storage,
                &cache,
                ServiceMode::Writer,
                Arc::new(HashEmbedder::new(64)),
            )
            .await
            .unwrap();
            let store = backend.open("ns1").await.unwrap().expect("persisted");
            assert_eq!(store.count().await.unwrap(), 1);
            let res = store
                .recall(RecallQuery {
                    text: "helix persists".into(),
                    k: 1,
                    mode: RecallMode::Hybrid,
                })
                .await
                .unwrap();
            assert_eq!(res.hits[0].id, "r1");
            assert_eq!(res.hits[0].timestamp, Some(42));
            backend.close().await.unwrap();
        }

        // Reopen with a different model name -> `open` returns None, `open_or_create` refuses.
        {
            let mut other = HashEmbedder::new(64);
            other.model = "other-model".to_owned();
            let backend =
                HelixContextBackend::open(&storage, &cache, ServiceMode::Writer, Arc::new(other))
                    .await
                    .unwrap();
            assert!(backend.open("ns1").await.unwrap().is_none());
            let err = backend.open_or_create("ns1").await.err().expect("refused");
            assert!(err.to_string().contains("refusing to discard"), "{err}");
            backend.close().await.unwrap();
        }

        // Open a read-only replica against the same persisted disk store: reads succeed, writes fail.
        {
            let reader = HelixContextBackend::open(
                &storage,
                &cache,
                ServiceMode::Reader,
                Arc::new(HashEmbedder::new(64)),
            )
            .await
            .unwrap();
            let store = reader.open("ns1").await.unwrap().expect("reader sees ns1");
            assert_eq!(store.count().await.unwrap(), 1);
            let res = store
                .recall(RecallQuery {
                    text: "helix persists".into(),
                    k: 1,
                    mode: RecallMode::Hybrid,
                })
                .await
                .unwrap();
            assert_eq!(res.hits[0].id, "r1");
            assert!(reader.create("ns2").await.is_err());
            assert!(store.put(vec![rec("r2", "nope", 43)]).await.is_err());
            assert!(reader.flush_writer_memtable().await.is_err());
            reader.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn writer_fencing_transitions_storage_state_and_probes() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StorageConfig::Disk {
            root: dir.path().to_owned(),
            database: "fenced-db".into(),
        };
        let cache = HybridCacheConfig::default();

        let first = HelixContextBackend::open(
            &storage,
            &cache,
            ServiceMode::Writer,
            Arc::new(HashEmbedder::new(64)),
        )
        .await
        .unwrap();
        assert_eq!(first.storage_state(), StorageState::Open);
        assert!(first.is_ready());
        assert!(first.is_live());

        // Opening a second writer on the same store fences the first writer.
        let second = HelixContextBackend::open(
            &storage,
            &cache,
            ServiceMode::Writer,
            Arc::new(HashEmbedder::new(64)),
        )
        .await
        .unwrap();

        // Trigger or await SlateDB's fencing detection (either immediate on write or via manifest poll).
        let _ = first.create("fenced-ns").await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !first.is_fenced() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(first.storage_state(), StorageState::Fenced);
        assert!(first.is_fenced());
        assert!(!first.is_ready());
        // Liveness stays true while fenced to prevent supervisor restart fencing loops.
        assert!(first.is_live());

        assert_eq!(second.storage_state(), StorageState::Open);
        assert!(second.is_ready());
        second.close().await.unwrap();
    }

    #[test]
    fn hybrid_bounds_clamps_to_helix_limits() {
        assert_eq!(hybrid_search_bounds(0, 3), (10, 1));
        assert_eq!(hybrid_search_bounds(5, 3), (15, 5));
        assert_eq!(hybrid_search_bounds(300, 3), (MAX_SEARCH_K, 300));
        assert_eq!(hybrid_search_bounds(1_200, 3), (MAX_SEARCH_K, 1_200));
        assert_eq!(
            hybrid_search_bounds(5_000, 3),
            (MAX_SEARCH_K, MAX_SEARCH_K * 2)
        );
        assert_eq!(
            hybrid_search_bounds(usize::MAX, 3),
            (MAX_SEARCH_K, MAX_SEARCH_K * 2)
        );
    }

    #[tokio::test]
    async fn native_hybrid_search_boosts_shared_hits_clamps_k_and_handles_empty_text_arm() {
        let storage = StorageConfig::Memory {
            database: "test-native-hybrid".into(),
        };
        let backend = HelixContextBackend::open(
            &storage,
            &HybridCacheConfig::default(),
            ServiceMode::Writer,
            Arc::new(HashEmbedder::new(64)),
        )
        .await
        .unwrap();
        let store = backend.open_or_create("proj-hybrid").await.unwrap();
        store
            .put(vec![
                rec("both", "consensus protocol raft election timeout", 10),
                rec("lex-only", "consensus", 20),
                rec("other", "unrelated gardening notes", 30),
            ])
            .await
            .unwrap();

        let res = store
            .recall(RecallQuery {
                text: "consensus protocol raft election".into(),
                k: 2,
                mode: RecallMode::Hybrid,
            })
            .await
            .unwrap();
        assert_eq!(res.hits.first().map(|h| h.id.as_str()), Some("both"));
        assert!(
            res.hits[0].score.unwrap_or(0.0) > 0.0,
            "expected positive $rrf_score: {:?}",
            res.hits[0]
        );

        // Large k (> 800) must clamp cleanly instead of returning invalid_search_result_count.
        let large = store
            .recall(RecallQuery {
                text: "consensus".into(),
                k: 2_500,
                mode: RecallMode::Hybrid,
            })
            .await
            .unwrap();
        assert!(!large.hits.is_empty());

        // Query whose BM25 arm matches nothing still returns vector-ranked hits.
        let empty_text_arm = store
            .recall(RecallQuery {
                text: "??? --- !!!".into(),
                k: 2,
                mode: RecallMode::Hybrid,
            })
            .await
            .unwrap();
        assert!(!empty_text_arm.hits.is_empty());
        assert!(empty_text_arm.hits[0].score.unwrap_or(0.0) > 0.0);

        backend.close().await.unwrap();
    }
}
