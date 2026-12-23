// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Long-term project memory for CLI sessions (`valerie-memory`, backed by `valerie-context`).
//!
//! - **Namespaces come from the session, never from a request.** A session's `repo` is its
//!   project: a git [`project_key`](valerie_types::project_key) gives `p-<hash>`, shared by
//!   everyone who works on that project; a `local:` folder id gives `u-<hash of user and
//!   folder>`, private to the user.
//! - Turns are stored verbatim (secrets masked, see [`mask`]) as LoCoMo-style dialog lines,
//!   `Alice said, "…"` and `Valerie said, "…"`, so a shared memory says who said what.
//! - **Iceberg is the source of truth; the memory service is an index.** Every stored record is
//!   also appended to the `memories` table. The first time a namespace is opened in this process,
//!   its index is rebuilt from that table when the index is missing, unusable (another format
//!   or model) or behind (fewer records). An index ahead of the table is kept: with the in-memory
//!   catalog the table starts empty on every restart.

pub mod mask;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use jiff::Timestamp;
use valerie_memory::context::{
    ContextGraphStore, ContextNodeInput, ContextRecallRequest, ContextRecallResponse,
    LineageOptions, LineageResponse, ShortestPathRequest, ShortestPathResponse,
};
use valerie_memory::{
    MemoryBackend, MemoryError, MemoryRecord, MemoryStore, RecallMode, RecallQuery,
};
use valerie_types::{
    LOCAL_PROJECT_PREFIX, MemoryHit, MemoryRecallResponse, RunId, SessionMemory, is_project_key,
    local_project,
};

use crate::storage::{MemoryRow, RunStore, StoreError};

/// Records per `put` while rebuilding an index.
const REBUILD_BATCH: usize = 256;

/// Recall never returns more than this, whatever the request or config says.
pub const MAX_RECALL_K: usize = 20;
/// Longest stored turn side, in characters; the rest is cut.
pub const MAX_TURN_CHARS: usize = 16_000;
pub const MAX_FACT_CHARS: usize = 2_000;
const MAX_QUERY_CHARS: usize = 2_000;

#[derive(Debug, thiserror::Error)]
pub enum MemoryServiceError {
    /// Off, still loading its model, or failed to start.
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Memory(#[from] MemoryError),
    #[error(transparent)]
    Storage(#[from] StoreError),
}

/// Where stored records came from, kept with them in the `memories` table.
#[derive(Debug, Clone)]
pub struct Origin {
    pub run_id: RunId,
    pub actor: Option<String>,
}

/// `user`, `assistant` or `fact`, from a record id ([`turn_records`], [`fact_record`]).
fn kind_of(id: &str) -> &'static str {
    if id.ends_with("/assistant") {
        "assistant"
    } else if id.contains("/fact/") {
        "fact"
    } else {
        "user"
    }
}

enum Backend {
    Disabled,
    Starting,
    Ready(Arc<dyn MemoryBackend>),
    Failed(String),
}

pub struct MemoryService {
    backend: RwLock<Backend>,
    /// Optional SDLC context graph handle (enabled when backed by `valerie-context`).
    graph: RwLock<Option<Arc<dyn ContextGraphStore>>>,
    /// Open stores by namespace. A tokio mutex: opening one awaits, and two sessions of one
    /// project must not open the same namespace twice concurrently.
    stores: tokio::sync::Mutex<HashMap<String, Arc<dyn MemoryStore>>>,
    /// Namespaces with records not yet committed.
    dirty: Mutex<HashSet<String>>,
    recall_k: usize,
    /// The `memories` table. Without it (tests), memory is the index alone.
    durable: Option<Arc<dyn RunStore>>,
}

/// Which memory a session uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub namespace: String,
    pub project: String,
    pub shared: bool,
}

impl Scope {
    /// The scope of a session on `project` (its `repo`) started by `actor`. `None` for a
    /// session without a usable project.
    pub fn of(project: Option<&str>, actor: Option<&str>) -> Option<Self> {
        let project = project?;
        let hex = |s: &str| crate::auth::secret::sha256_hex(s)[..24].to_owned();
        if let Some(digest) = project.strip_prefix(LOCAL_PROJECT_PREFIX) {
            (local_project(digest).as_deref() == Some(project)).then(|| Self {
                // The user is part of the key: a folder id is client-chosen.
                namespace: format!("u-{}", hex(&format!("{}\0{project}", actor.unwrap_or("")))),
                project: project.to_owned(),
                shared: false,
            })
        } else {
            is_project_key(project).then(|| Self {
                namespace: format!("p-{}", hex(project)),
                project: project.to_owned(),
                shared: true,
            })
        }
    }

    pub fn info(&self) -> SessionMemory {
        SessionMemory {
            project: self.project.clone(),
            shared: self.shared,
        }
    }
}

/// `text` cut to `max` characters, saying so.
fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}… [cut]", &text[..at]),
        None => text.to_owned(),
    }
}

/// A dialog line: `Alice said, "…"`, masked and clipped.
pub fn said(who: &str, text: &str) -> String {
    format!(
        "{who} said, \"{}\"",
        clip(&mask::mask(text.trim()), MAX_TURN_CHARS)
    )
}

impl MemoryService {
    fn with(backend: Backend, recall_k: usize) -> Self {
        Self {
            backend: RwLock::new(backend),
            graph: RwLock::new(None),
            stores: tokio::sync::Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashSet::new()),
            recall_k: recall_k.clamp(1, MAX_RECALL_K),
            durable: None,
        }
    }

    /// Keeps every record in `store`'s `memories` table and rebuilds indexes from it.
    pub fn with_store(mut self, store: Arc<dyn RunStore>) -> Self {
        self.durable = Some(store);
        self
    }

    pub fn disabled() -> Self {
        Self::with(Backend::Disabled, 5)
    }

    /// Enabled, waiting for [`set_ready`](Self::set_ready) or [`set_failed`](Self::set_failed).
    pub fn starting(recall_k: usize) -> Self {
        Self::with(Backend::Starting, recall_k)
    }

    pub fn ready(backend: Arc<dyn MemoryBackend>, recall_k: usize) -> Self {
        Self::with(Backend::Ready(backend), recall_k)
    }

    pub fn set_ready(&self, backend: Arc<dyn MemoryBackend>) {
        *self.backend.write().unwrap_or_else(|e| e.into_inner()) = Backend::Ready(backend);
    }

    pub fn set_context_graph(&self, graph: Arc<dyn ContextGraphStore>) {
        *self.graph.write().unwrap_or_else(|e| e.into_inner()) = Some(graph);
    }

    fn context_graph(&self) -> Result<Arc<dyn ContextGraphStore>, MemoryServiceError> {
        self.graph
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                MemoryServiceError::Unavailable(
                    "SDLC context graph requires the dedicated `valerie-context` backend".into(),
                )
            })
    }

    pub async fn upsert_context_nodes(
        &self,
        scope: &Scope,
        mut nodes: Vec<ContextNodeInput>,
    ) -> Result<(), MemoryServiceError> {
        let graph = self.context_graph()?;
        for node in &mut nodes {
            node.title = clip(&mask::mask(node.title.trim()), MAX_FACT_CHARS);
            node.content = clip(&mask::mask(node.content.trim()), MAX_TURN_CHARS);
        }
        Ok(graph.upsert_nodes(&scope.namespace, nodes).await?)
    }

    pub async fn recall_context(
        &self,
        scope: &Scope,
        mut request: ContextRecallRequest,
    ) -> Result<ContextRecallResponse, MemoryServiceError> {
        let graph = self.context_graph()?;
        request.query = clip(request.query.trim(), MAX_QUERY_CHARS);
        request.k = request.k.clamp(1, MAX_RECALL_K);
        Ok(graph.recall_context(&scope.namespace, request).await?)
    }

    pub async fn context_lineage(
        &self,
        scope: &Scope,
        node_id: &str,
        options: LineageOptions,
    ) -> Result<Option<LineageResponse>, MemoryServiceError> {
        let graph = self.context_graph()?;
        Ok(graph.lineage(&scope.namespace, node_id, options).await?)
    }

    pub async fn context_shortest_path(
        &self,
        scope: &Scope,
        request: ShortestPathRequest,
    ) -> Result<ShortestPathResponse, MemoryServiceError> {
        let graph = self.context_graph()?;
        Ok(graph.shortest_path(&scope.namespace, request).await?)
    }

    pub fn set_failed(&self, why: String) {
        *self.backend.write().unwrap_or_else(|e| e.into_inner()) = Backend::Failed(why);
    }

    /// Whether sessions get memory (it may still be starting).
    pub fn enabled(&self) -> bool {
        matches!(
            *self.backend.read().unwrap_or_else(|e| e.into_inner()),
            Backend::Starting | Backend::Ready(_)
        )
    }

    fn backend(&self) -> Result<Arc<dyn MemoryBackend>, MemoryServiceError> {
        match &*self.backend.read().unwrap_or_else(|e| e.into_inner()) {
            Backend::Ready(b) => Ok(b.clone()),
            Backend::Disabled => Err(MemoryServiceError::Unavailable(
                "long-term memory is off on this backend".into(),
            )),
            Backend::Starting => Err(MemoryServiceError::Unavailable(
                "long-term memory is still starting".into(),
            )),
            Backend::Failed(why) => Err(MemoryServiceError::Unavailable(format!(
                "long-term memory failed to start: {why}"
            ))),
        }
    }

    /// The open store for `namespace`, its index brought up to date with the `memories` table
    /// the first time. With `create` false, a namespace that exists nowhere stays absent
    /// (`None`): recalling from it shouldn't create files.
    async fn store(
        &self,
        namespace: &str,
        create: bool,
    ) -> Result<Option<Arc<dyn MemoryStore>>, MemoryServiceError> {
        let backend = self.backend()?;
        let mut stores = self.stores.lock().await;
        if let Some(s) = stores.get(namespace) {
            return Ok(Some(s.clone()));
        }
        let durable = match &self.durable {
            Some(d) => d.memory_count(namespace).await?,
            None => 0,
        };
        let store = match backend.open(namespace).await? {
            Some(index) => {
                let indexed = index.count().await?;
                if indexed >= durable {
                    if indexed > durable && self.durable.is_some() {
                        tracing::warn!(
                            namespace,
                            indexed,
                            durable,
                            "memory index has records storage doesn't; keeping the index"
                        );
                    }
                    index
                } else {
                    // Drop the old handle before rebuilding the namespace.
                    drop(index);
                    self.rebuild(backend.as_ref(), namespace, "behind").await?
                }
            }
            None if durable > 0 => {
                self.rebuild(backend.as_ref(), namespace, "missing or unusable")
                    .await?
            }
            None if create => backend.open_or_create(namespace).await?,
            None => return Ok(None),
        };
        stores.insert(namespace.to_owned(), store.clone());
        Ok(Some(store))
    }

    /// A new index for `namespace` with every record the `memories` table has.
    async fn rebuild(
        &self,
        backend: &dyn MemoryBackend,
        namespace: &str,
        why: &str,
    ) -> Result<Arc<dyn MemoryStore>, MemoryServiceError> {
        let durable = self.durable.as_ref().expect("rebuilt only from storage");
        let started = std::time::Instant::now();
        let rows = durable.memory_rows(namespace).await?;
        let store = backend.create(namespace).await?;
        for chunk in rows.chunks(REBUILD_BATCH) {
            store
                .put(
                    chunk
                        .iter()
                        .map(|r| MemoryRecord {
                            id: r.record_id.clone(),
                            text: r.text.clone(),
                            timestamp: Some(r.ts.as_second()),
                        })
                        .collect(),
                )
                .await?;
        }
        store.commit().await?;
        tracing::warn!(
            namespace,
            records = rows.len(),
            why,
            ms = started.elapsed().as_millis() as u64,
            "rebuilt a memory index from storage"
        );
        Ok(store)
    }

    /// Up to `k` hits for `query`, leaving out records whose id starts with `exclude` (the
    /// asking session's own turns, already in its context).
    pub async fn recall(
        &self,
        scope: &Scope,
        query: &str,
        k: Option<usize>,
        exclude: &str,
    ) -> Result<MemoryRecallResponse, MemoryServiceError> {
        let query = clip(query.trim(), MAX_QUERY_CHARS);
        if query.is_empty() {
            return Ok(MemoryRecallResponse::default());
        }
        let k = k.unwrap_or(self.recall_k).clamp(1, MAX_RECALL_K);
        let Some(store) = self.store(&scope.namespace, false).await? else {
            return Ok(MemoryRecallResponse::default());
        };
        let recall = store
            .recall(RecallQuery {
                text: query,
                // Room for the session's own hits, which are dropped.
                k: k * 2 + 4,
                mode: RecallMode::Hybrid,
            })
            .await?;
        Ok(MemoryRecallResponse {
            hits: recall
                .hits
                .into_iter()
                .filter(|h| !h.id.starts_with(exclude))
                .take(k)
                .map(|h| MemoryHit {
                    id: h.id,
                    text: h.text,
                    when: h.timestamp.and_then(|t| Timestamp::from_second(t).ok()),
                })
                .collect(),
            fallback: recall.fallback,
        })
    }

    /// Adds `records` to the index and the `memories` table. Returns false if they were
    /// already stored (a retried request), in which case neither changes.
    pub async fn put(
        &self,
        scope: &Scope,
        origin: &Origin,
        records: Vec<MemoryRecord>,
    ) -> Result<bool, MemoryServiceError> {
        let store = self
            .store(&scope.namespace, true)
            .await?
            .expect("created when absent");
        let rows: Vec<MemoryRow> = records
            .iter()
            .map(|r| MemoryRow {
                namespace: scope.namespace.clone(),
                record_id: r.id.clone(),
                ts: r
                    .timestamp
                    .and_then(|t| Timestamp::from_second(t).ok())
                    .unwrap_or_else(Timestamp::now),
                kind: kind_of(&r.id).to_owned(),
                text: r.text.clone(),
                project: scope.project.clone(),
                run_id: Some(origin.run_id),
                actor: origin.actor.clone(),
            })
            .collect();
        match store.put(records).await {
            Ok(()) => {
                self.dirty
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(scope.namespace.clone());
            }
            Err(MemoryError::DuplicateId(_)) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        // The index has them; the table is what survives losing it. Appending only queues the
        // rows for the table's writer, so this fails only if that writer has stopped.
        if let Some(d) = &self.durable
            && let Err(e) = d.append_memories(rows).await
        {
            tracing::error!(namespace = %scope.namespace, error = %e, "keeping memory records in storage failed");
            return Err(e.into());
        }
        Ok(true)
    }

    /// Commits `namespace` if it has pending records.
    pub async fn commit(&self, namespace: &str) {
        let pending = self
            .dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(namespace);
        if !pending {
            return;
        }
        let store = self.stores.lock().await.get(namespace).cloned();
        let Some(store) = store else { return };
        let started = std::time::Instant::now();
        match store.commit().await {
            Ok(()) => tracing::debug!(
                namespace,
                ms = started.elapsed().as_millis() as u64,
                "memory committed"
            ),
            Err(e) => {
                tracing::error!(namespace, error = %e, "committing memory failed; will retry");
                self.dirty
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(namespace.to_owned());
            }
        }
    }

    /// Commits every namespace with pending records.
    pub async fn commit_all(&self) {
        let pending: Vec<String> = self
            .dirty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        for ns in pending {
            self.commit(&ns).await;
        }
    }

    pub fn pending(&self) -> usize {
        self.dirty.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// The records for one finished turn of session `run` (`who` is the user's display name).
pub fn turn_records(
    run: &str,
    turn: u32,
    who: &str,
    user: &str,
    assistant: Option<&str>,
    at: Timestamp,
) -> Vec<MemoryRecord> {
    let mut records = vec![MemoryRecord {
        id: format!("{run}/{turn}/user"),
        text: said(who, user),
        timestamp: Some(at.as_second()),
    }];
    if let Some(reply) = assistant.map(str::trim).filter(|r| !r.is_empty()) {
        records.push(MemoryRecord {
            id: format!("{run}/{turn}/assistant"),
            text: said("Valerie", reply),
            timestamp: Some(at.as_second()),
        });
    }
    records
}

/// The record for a fact the agent chose to remember in `who`'s session.
pub fn fact_record(run: &str, id: &str, who: &str, fact: &str, at: Timestamp) -> MemoryRecord {
    MemoryRecord {
        id: format!("{run}/fact/{id}"),
        text: format!("Noted in {who}'s session: \"{}\"", mask::mask(fact.trim())),
        timestamp: Some(at.as_second()),
    }
}

#[cfg(test)]
mod tests {
    use valerie_memory::keyword::KeywordBackend;

    use super::*;
    use crate::storage::{CatalogConfig, StorageConfig, open_store};

    fn origin() -> Origin {
        Origin {
            run_id: RunId::new(),
            actor: Some("alice@example.com".into()),
        }
    }

    async fn iceberg() -> Arc<dyn RunStore> {
        open_store(&StorageConfig {
            catalog: CatalogConfig::Memory,
            ..StorageConfig::default()
        })
        .await
        .unwrap()
    }

    async fn texts(m: &MemoryService, scope: &Scope, query: &str) -> Vec<String> {
        m.recall(scope, query, Some(10), "none/")
            .await
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.text)
            .collect()
    }

    #[test]
    fn record_kinds() {
        assert_eq!(kind_of("r/1/user"), "user");
        assert_eq!(kind_of("r/1/assistant"), "assistant");
        assert_eq!(kind_of("r/fact/abc"), "fact");
    }

    #[tokio::test]
    async fn the_index_is_rebuilt_from_storage() {
        let store = iceberg().await;
        let scope = Scope::of(Some("github.com/acme/shop"), None).unwrap();
        let at = Timestamp::now();

        // One process stores two turns and a fact, then commits both index and storage.
        let first =
            MemoryService::ready(Arc::new(KeywordBackend::new()), 5).with_store(store.clone());
        let o = origin();
        first
            .put(
                &scope,
                &o,
                turn_records(
                    "s1",
                    1,
                    "Alice",
                    "staging database port is 6543",
                    Some("Noted."),
                    at,
                ),
            )
            .await
            .unwrap();
        first
            .put(
                &scope,
                &o,
                vec![fact_record(
                    "s1",
                    "f1",
                    "Alice",
                    "releases ship on Tuesdays",
                    at,
                )],
            )
            .await
            .unwrap();
        assert!(
            !first
                .put(
                    &scope,
                    &o,
                    vec![fact_record(
                        "s1",
                        "f1",
                        "Alice",
                        "releases ship on Tuesdays",
                        at
                    )]
                )
                .await
                .unwrap()
        );
        first.commit_all().await;
        store.flush().await.unwrap();
        assert_eq!(
            store.memory_count(&scope.namespace).await.unwrap(),
            3,
            "a retry adds no row"
        );
        let rows = store.memory_rows(&scope.namespace).await.unwrap();
        // A turn's two records share a timestamp, so their order within it is by id.
        let mut kinds: Vec<&str> = rows.iter().map(|r| r.kind.as_str()).collect();
        kinds.sort_unstable();
        assert_eq!(kinds, ["assistant", "fact", "user"]);
        let user = rows.iter().find(|r| r.kind == "user").unwrap();
        assert_eq!(user.project, "github.com/acme/shop");
        assert_eq!(user.actor.as_deref(), Some("alice@example.com"));
        assert_eq!(user.run_id, Some(o.run_id));

        // The index is lost (a fresh backend): recall rebuilds it from storage.
        let lost =
            MemoryService::ready(Arc::new(KeywordBackend::new()), 5).with_store(store.clone());
        let hits = texts(&lost, &scope, "staging database port").await;
        assert!(
            hits.contains(&"Alice said, \"staging database port is 6543\"".to_owned()),
            "{hits:?}"
        );
        assert!(
            texts(&lost, &scope, "releases Tuesdays")
                .await
                .contains(&"Noted in Alice's session: \"releases ship on Tuesdays\"".to_owned())
        );

        // An index behind storage (storage committed a record the index never did) catches up.
        let behind_backend = Arc::new(KeywordBackend::new());
        let behind = MemoryService::ready(behind_backend.clone(), 5).with_store(store.clone());
        behind
            .put(
                &scope,
                &o,
                turn_records("s0", 1, "Alice", "an older note", None, at),
            )
            .await
            .unwrap();
        behind.commit_all().await;
        store.flush().await.unwrap();
        let restarted = MemoryService::ready(behind_backend.clone(), 5).with_store(store.clone());
        // The index had 1 record (its own); storage has 4: rebuilt with all of them.
        assert!(
            texts(&restarted, &scope, "staging database port")
                .await
                .iter()
                .any(|t| t.contains("6543"))
        );
        assert!(
            texts(&restarted, &scope, "older note")
                .await
                .iter()
                .any(|t| t.contains("older note"))
        );
    }

    /// The persistent catalog (pointers and tables on disk, standing in for RustFS) across a
    /// restart, with the memory index lost in between: what's left on disk rebuilds it.
    #[tokio::test]
    async fn memory_survives_a_restart_on_a_persistent_catalog() {
        use crate::storage::IcebergStore;

        let dir = tempfile::tempdir().unwrap();
        let open = || async {
            let catalog =
                Arc::new(valerie_storage::catalog::ObjectCatalog::on_disk(dir.path()).unwrap());
            let storage = crate::storage::Storage::new(
                catalog,
                crate::storage::ObjectStore::memory(),
                crate::storage::WriterConfig::default(),
            );
            Arc::new(IcebergStore::start(&storage).await.unwrap())
        };
        let scope = Scope::of(Some("github.com/acme/shop"), None).unwrap();

        let store = open().await;
        let m = MemoryService::ready(Arc::new(KeywordBackend::new()), 5).with_store(store.clone());
        m.put(
            &scope,
            &origin(),
            turn_records(
                "s1",
                1,
                "Alice",
                "staging database port is 6543",
                None,
                Timestamp::now(),
            ),
        )
        .await
        .unwrap();
        // Graceful shutdown, as `main` does it.
        m.commit_all().await;
        store.shutdown().await.unwrap();
        drop((m, store));

        let store = open().await;
        let restarted = MemoryService::ready(Arc::new(KeywordBackend::new()), 5).with_store(store);
        let hits = texts(&restarted, &scope, "staging database port").await;
        assert_eq!(hits, ["Alice said, \"staging database port is 6543\""]);
    }

    #[tokio::test]
    async fn an_index_ahead_of_storage_is_kept() {
        // The in-memory catalog starts empty on every restart; the index on disk must survive.
        let backend = Arc::new(KeywordBackend::new());
        let scope = Scope::of(Some("github.com/acme/shop"), None).unwrap();
        let first = MemoryService::ready(backend.clone(), 5).with_store(iceberg().await);
        first
            .put(
                &scope,
                &origin(),
                turn_records(
                    "s1",
                    1,
                    "Alice",
                    "staging database port is 6543",
                    None,
                    Timestamp::now(),
                ),
            )
            .await
            .unwrap();
        first.commit_all().await;
        let restarted = MemoryService::ready(backend, 5).with_store(iceberg().await);
        assert_eq!(
            texts(&restarted, &scope, "staging database port")
                .await
                .len(),
            1
        );
    }

    #[test]
    fn scopes() {
        let shared = Scope::of(Some("github.com/org/repo"), Some("a@x.io")).unwrap();
        assert!(shared.shared && shared.namespace.starts_with("p-"));
        assert_eq!(shared.namespace.len(), 2 + 24);
        // Existing memories live under this name: it must survive dependency upgrades.
        assert_eq!(shared.namespace, "p-4c06e3f1e1c41311585c1ae6");
        assert_eq!(
            Scope::of(Some("github.com/org/repo"), Some("b@x.io"))
                .unwrap()
                .namespace,
            shared.namespace,
            "one memory per project, whoever works on it"
        );
        assert_ne!(
            Scope::of(Some("github.com/org/other"), None)
                .unwrap()
                .namespace,
            shared.namespace
        );
        let local = "local:0123456789abcdef0123456789abcdef";
        let mine = Scope::of(Some(local), Some("a@x.io")).unwrap();
        assert!(!mine.shared && mine.namespace.starts_with("u-"));
        assert_ne!(
            Scope::of(Some(local), Some("b@x.io")).unwrap().namespace,
            mine.namespace,
            "a local folder id is private to its user"
        );
        assert!(valerie_memory::validate_namespace(&mine.namespace).is_ok());
        for bad in [
            None,
            Some("local:xyz"),
            Some("https://github.com/o/r"),
            Some(""),
        ] {
            assert_eq!(Scope::of(bad, None), None, "{bad:?}");
        }
    }

    #[test]
    fn records_are_attributed_masked_and_clipped() {
        let at = Timestamp::from_second(1_764_000_000).unwrap();
        let r = turn_records(
            "run1",
            3,
            "Alice",
            " our staging DB password=hunter2hunter ",
            Some("Noted."),
            at,
        );
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].id, "run1/3/user");
        assert_eq!(
            r[0].text,
            "Alice said, \"our staging DB password=[secret removed]\""
        );
        assert_eq!(r[1].text, "Valerie said, \"Noted.\"");
        assert_eq!(r[1].timestamp, Some(1_764_000_000));
        assert_eq!(
            turn_records("run1", 4, "Alice", "hi", None, at).len(),
            1,
            "cancelled turn"
        );
        let long = "x".repeat(MAX_TURN_CHARS + 5);
        assert!(said("A", &long).ends_with("… [cut]\""));
        let fact = fact_record("run1", "f1", "Alice", "staging is on port 6543", at);
        assert_eq!(fact.id, "run1/fact/f1");
        assert_eq!(
            fact.text,
            "Noted in Alice's session: \"staging is on port 6543\""
        );
    }

    #[tokio::test]
    async fn recall_skips_the_asking_session_and_commits_in_batches() {
        let m = MemoryService::ready(Arc::new(KeywordBackend::new()), 5);
        let scope = Scope::of(Some("github.com/org/repo"), None).unwrap();
        let at = Timestamp::now();
        assert!(
            m.put(
                &scope,
                &origin(),
                turn_records("s1", 1, "Alice", "staging runs on port 6543", None, at)
            )
            .await
            .unwrap()
        );
        assert!(
            !m.put(
                &scope,
                &origin(),
                turn_records("s1", 1, "Alice", "staging runs on port 6543", None, at)
            )
            .await
            .unwrap(),
            "retry is a no-op"
        );
        assert_eq!(m.pending(), 1);
        assert!(
            m.recall(&scope, "staging port", None, "s2/")
                .await
                .unwrap()
                .hits
                .is_empty(),
            "not committed yet"
        );
        m.commit_all().await;
        assert_eq!(m.pending(), 0);
        let hits = m
            .recall(&scope, "which port is staging on", None, "s2/")
            .await
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "Alice said, \"staging runs on port 6543\"");
        assert_eq!(hits[0].when.map(|w| w.as_second()), Some(at.as_second()));
        assert!(
            m.recall(&scope, "staging port", None, "s1/")
                .await
                .unwrap()
                .hits
                .is_empty(),
            "own turns"
        );
        assert!(
            m.recall(&scope, "   ", None, "s2/")
                .await
                .unwrap()
                .hits
                .is_empty()
        );

        let off = MemoryService::disabled();
        assert!(!off.enabled());
        assert!(matches!(
            off.recall(&scope, "x", None, "").await,
            Err(MemoryServiceError::Unavailable(_))
        ));
        let starting = MemoryService::starting(5);
        assert!(starting.enabled());
        assert!(matches!(
            starting.recall(&scope, "x", None, "").await,
            Err(MemoryServiceError::Unavailable(_))
        ));
    }
}
