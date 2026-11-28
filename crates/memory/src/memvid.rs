// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! [`MemoryBackend`] on memvid-core: one `.mv2` file per namespace, retrieval through
//! memvid's `ask` in context-only mode (tantivy BM25 and HNSW over local
//! `bge-small-en-v1.5` embeddings, fused by reciprocal rank).
//!
//! - Records set uri, title, timestamp and `search_text`, and are ingested as a batch
//!   (`instant_index(false)`, indexed at commit, as memvid's own batch paths do). Everything
//!   else is memvid's shipped default, so benchmarks measure memvid as released.
//! - `search_text` is set explicitly: memvid's lex index rebuild only reads frames that have
//!   it or a `text/*` MIME type, and frames stored with an embedding have neither (its
//!   rebuild reported "0 text-indexable" frames without it).
//! - The workspace patches memvid-core to [`MEMVID_SOURCE`], 2.0.140 plus a fix for
//!   `LexNotEnabled` raised by unguarded legacy-lex fallbacks in its Tantivy search (hit by
//!   2.4% of LoCoMo questions on stock 2.0.140).
//! - `<ns>.complete` is written after a successful commit; a namespace without it (an
//!   interrupted build) is treated as absent and rebuilt.
//! - memvid's API is synchronous and takes `&mut self`, and a writable file is locked
//!   exclusively. Each store owns one handle and runs calls on the blocking pool, one at a
//!   time.
//! - The embedding model is pinned to one Hugging Face revision, checked by SHA-256, and
//!   downloaded into memvid's model cache on first use.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use memvid_core::text_embed::{LocalTextEmbedder, TextEmbedConfig};
use memvid_core::types::embedding::EmbeddingProvider;
use memvid_core::{AskMode, AskRequest, Memvid, MemvidError, PutOptions, VecEmbedder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::{
    MemoryBackend, MemoryError, MemoryRecord, MemoryStore, Recall, RecallHit, RecallMode,
    RecallQuery, Result, validate_namespace,
};

const BACKEND: &str = "memvid";
pub const MEMVID_VERSION: &str = "2.0.140";
/// The memvid-core build `[patch.crates-io]` in the workspace `Cargo.toml` points at.
pub const MEMVID_SOURCE: &str = "randiapr/memvid@ff9e6c47";
/// memvid's default local text model; the name it expects in its model cache.
pub const MODEL_NAME: &str = "bge-small-en-v1.5";
pub const MODEL_DIMENSION: usize = 384;
/// Hugging Face revision of `BAAI/bge-small-en-v1.5` (MIT).
pub const MODEL_REVISION: &str = "5c38ec7c405ec4b44b94cc5a9bb96e735b38267a";
/// Records are stored as `mem://<id>`; recall is scoped to this prefix so frames memvid
/// derives on its own never come back as hits.
const URI_PREFIX: &str = "mem://";
const EMBED_BATCH: usize = 64;
/// Large enough that a hit carries the whole record text.
const SNIPPET_CHARS: usize = 8_192;

struct ModelFile {
    file_name: &'static str,
    url: &'static str,
    sha256: &'static str,
}

const MODEL_FILES: [ModelFile; 2] = [
    ModelFile {
        file_name: "bge-small-en-v1.5.onnx",
        url: "https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/5c38ec7c405ec4b44b94cc5a9bb96e735b38267a/onnx/model.onnx",
        sha256: "828e1496d7fabb79cfa4dcd84fa38625c0d3d21da474a00f08db0f559940cf35",
    },
    ModelFile {
        file_name: "bge-small-en-v1.5_tokenizer.json",
        url: "https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/5c38ec7c405ec4b44b94cc5a9bb96e735b38267a/tokenizer.json",
        sha256: "d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66",
    },
];

fn backend_err(e: impl std::fmt::Display) -> MemoryError {
    MemoryError::Backend {
        backend: BACKEND,
        message: e.to_string(),
    }
}

/// Bumped when the way records are stored changes, so older builds are rebuilt.
const FORMAT: u32 = 2;

/// Written next to a namespace after its last commit succeeded.
#[derive(Debug, Serialize, Deserialize)]
struct Marker {
    #[serde(default)]
    format: u32,
    records: usize,
    model: String,
    memvid: String,
}

pub struct MemvidBackend {
    dir: PathBuf,
    embedder: Arc<LocalTextEmbedder>,
}

impl MemvidBackend {
    /// Stores namespaces under `dir`, downloading the embedding model on first use.
    pub async fn new(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        tokio::fs::create_dir_all(&dir).await?;
        let config = TextEmbedConfig::default();
        if config.model_name != MODEL_NAME {
            return Err(MemoryError::Model(format!(
                "memvid's default model is `{}`, expected `{MODEL_NAME}`",
                config.model_name
            )));
        }
        ensure_model(&config.models_dir).await?;
        let embedder =
            LocalTextEmbedder::new(config).map_err(|e| MemoryError::Model(e.to_string()))?;
        Ok(Self {
            dir,
            embedder: Arc::new(embedder),
        })
    }

    fn file(&self, ns: &str) -> PathBuf {
        self.dir.join(format!("{ns}.mv2"))
    }

    fn marker(&self, ns: &str) -> PathBuf {
        self.dir.join(format!("{ns}.complete"))
    }
}

#[async_trait]
impl MemoryBackend for MemvidBackend {
    fn describe(&self) -> String {
        format!(
            "memvid-core {MEMVID_VERSION} ({MEMVID_SOURCE}) + {MODEL_NAME} ({MODEL_DIMENSION}d, rev {})",
            &MODEL_REVISION[..8]
        )
    }

    async fn open(&self, namespace: &str) -> Result<Option<Arc<dyn MemoryStore>>> {
        validate_namespace(namespace)?;
        let (file, marker_path) = (self.file(namespace), self.marker(namespace));
        let Ok(text) = tokio::fs::read_to_string(&marker_path).await else {
            return Ok(None);
        };
        let marker: Marker = serde_json::from_str(&text).map_err(backend_err)?;
        if marker.format != FORMAT || marker.model != MODEL_NAME || !file.is_file() {
            return Ok(None);
        }
        let mem = blocking(move || Memvid::open(&file).map_err(backend_err)).await?;
        Ok(Some(Arc::new(MemvidStore::new(
            mem,
            self.embedder.clone(),
            marker_path,
            marker.records,
        ))))
    }

    async fn create(&self, namespace: &str) -> Result<Arc<dyn MemoryStore>> {
        validate_namespace(namespace)?;
        let (file, marker_path) = (self.file(namespace), self.marker(namespace));
        remove_if_exists(&marker_path).await?;
        remove_if_exists(&file).await?;
        let mem = blocking(move || {
            let mut mem = Memvid::create(&file).map_err(backend_err)?;
            mem.enable_vec().map_err(backend_err)?;
            mem.set_vec_model(MODEL_NAME).map_err(backend_err)?;
            Ok(mem)
        })
        .await?;
        Ok(Arc::new(MemvidStore::new(
            mem,
            self.embedder.clone(),
            marker_path,
            0,
        )))
    }

    /// Never discards committed records: a namespace whose marker [`open`](Self::open) can't
    /// use (another format or model, or its `.mv2` gone) is an error, not a fresh start. Only
    /// a namespace that never committed (no marker) is created anew.
    async fn open_or_create(&self, namespace: &str) -> Result<Arc<dyn MemoryStore>> {
        if let Some(store) = self.open(namespace).await? {
            return Ok(store);
        }
        if let Ok(text) = tokio::fs::read_to_string(self.marker(namespace)).await {
            let marker: Marker = serde_json::from_str(&text).map_err(backend_err)?;
            return Err(backend_err(format!(
                "namespace `{namespace}` holds {} committed records written as format {} with \
                 {}, but this build reads format {FORMAT} with {MODEL_NAME}{}; refusing to \
                 discard them",
                marker.records,
                marker.format,
                marker.model,
                if self.file(namespace).is_file() {
                    ""
                } else {
                    " (and its .mv2 file is missing)"
                },
            )));
        }
        self.create(namespace).await
    }
}

struct State {
    mem: Memvid,
    ids: HashSet<String>,
    committed: usize,
    pending: usize,
    marker: PathBuf,
}

struct MemvidStore {
    state: Arc<Mutex<State>>,
    embedder: Arc<LocalTextEmbedder>,
}

impl MemvidStore {
    fn new(
        mem: Memvid,
        embedder: Arc<LocalTextEmbedder>,
        marker: PathBuf,
        committed: usize,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                mem,
                ids: HashSet::new(),
                committed,
                pending: 0,
                marker,
            })),
            embedder,
        }
    }

    /// Runs `f` on the blocking pool with the store locked.
    async fn with_state<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut State, &LocalTextEmbedder) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let state = self.state.clone();
        let embedder = self.embedder.clone();
        blocking(move || {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut guard, &embedder)
        })
        .await
    }
}

#[async_trait]
impl MemoryStore for MemvidStore {
    async fn put(&self, records: Vec<MemoryRecord>) -> Result<()> {
        self.with_state(move |state, embedder| {
            // `ids` covers this handle's puts; `frame_by_uri` the ones committed before a reopen.
            let mut batch = HashSet::new();
            for r in &records {
                if state.ids.contains(&r.id)
                    || !batch.insert(r.id.clone())
                    || state
                        .mem
                        .frame_by_uri(&format!("{URI_PREFIX}{}", r.id))
                        .is_ok()
                {
                    return Err(MemoryError::DuplicateId(r.id.clone()));
                }
            }
            state.ids.extend(batch);
            for batch in records.chunks(EMBED_BATCH) {
                let texts: Vec<&str> = batch.iter().map(|r| r.text.as_str()).collect();
                let embeddings = embedder.embed_batch(&texts).map_err(backend_err)?;
                for (record, embedding) in batch.iter().zip(embeddings) {
                    let mut options = PutOptions::builder()
                        .uri(format!("{URI_PREFIX}{}", record.id))
                        .title(record.id.clone())
                        .search_text(record.text.clone())
                        .instant_index(false);
                    if let Some(ts) = record.timestamp {
                        options = options.timestamp(ts);
                    }
                    state
                        .mem
                        .put_with_embedding_and_options(
                            record.text.as_bytes(),
                            embedding,
                            options.build(),
                        )
                        .map_err(backend_err)?;
                    state.pending += 1;
                }
            }
            Ok(())
        })
        .await
    }

    async fn commit(&self) -> Result<()> {
        self.with_state(|state, _| {
            state.mem.commit().map_err(backend_err)?;
            state.committed += std::mem::take(&mut state.pending);
            let marker = Marker {
                format: FORMAT,
                records: state.committed,
                model: MODEL_NAME.to_owned(),
                memvid: MEMVID_VERSION.to_owned(),
            };
            let json = serde_json::to_vec(&marker).map_err(backend_err)?;
            std::fs::write(&state.marker, json)?;
            Ok(())
        })
        .await
    }

    async fn recall(&self, query: RecallQuery) -> Result<Recall> {
        self.with_state(move |state, embedder| {
            // Nothing is searchable before the first commit, and memvid's `ask` fails on a
            // file that has never committed.
            if state.committed == 0 {
                return Ok(Recall::default());
            }
            let k = query.k.max(1);
            let request = AskRequest {
                question: query.text.clone(),
                top_k: k,
                snippet_chars: SNIPPET_CHARS,
                uri: None,
                scope: Some(URI_PREFIX.to_owned()),
                cursor: None,
                start: None,
                end: None,
                context_only: true,
                mode: match query.mode {
                    RecallMode::Lexical => AskMode::Lex,
                    RecallMode::Semantic => AskMode::Sem,
                    RecallMode::Hybrid => AskMode::Hybrid,
                },
                as_of_frame: None,
                as_of_ts: None,
                adaptive: None,
                acl_context: None,
                acl_enforcement_mode: Default::default(),
            };
            match state.mem.ask(request, Some(&QueryEmbedder(embedder))) {
                Ok(response) => {
                    return Ok(Recall {
                        hits: to_hits(&mut state.mem, response.retrieval.hits, k),
                        fallback: None,
                    });
                }
                // Stock memvid 2.0.140 raised this when Tantivy hits were all culled: its
                // `search/tantivy.rs` fell back to a legacy lexical index that
                // Tantivy-backed files do not have. Fixed in MEMVID_SOURCE; kept so a
                // regression is reported per question instead of failing a whole run.
                Err(MemvidError::LexNotEnabled) => {}
                Err(e) => return Err(backend_err(e)),
            }
            if query.mode == RecallMode::Lexical {
                return Ok(Recall {
                    hits: Vec::new(),
                    fallback: Some(LEX_BUG_NOTE.to_owned() + "; no lexical hits"),
                });
            }
            // `ask` always runs the lexical search first, so semantic mode fails too:
            // answer with the vector leg alone.
            let embedding = embedder.embed_text(&query.text).map_err(backend_err)?;
            let response = state
                .mem
                .vec_search_with_embedding(
                    &query.text,
                    &embedding,
                    k,
                    SNIPPET_CHARS,
                    Some(URI_PREFIX),
                )
                .map_err(backend_err)?;
            Ok(Recall {
                hits: to_hits(&mut state.mem, response.hits, k),
                fallback: Some(LEX_BUG_NOTE.to_owned() + "; vector search only"),
            })
        })
        .await
    }

    async fn count(&self) -> Result<usize> {
        self.with_state(|state, _| Ok(state.committed)).await
    }
}

const LEX_BUG_NOTE: &str = "memvid lexical search raised LexNotEnabled";

/// Our records' hits, deduplicated by id (chunked frames can repeat), best first.
///
/// A hit's `text` (and its frame's `search_text`) is memvid's search document: the record
/// followed by the `title:`, `uri:`, `tags:`, `labels:` and `metadata:` lines memvid adds.
/// Callers get the record's payload, exactly as it was put, and its timestamp.
fn to_hits(mem: &mut Memvid, hits: Vec<memvid_core::SearchHit>, k: usize) -> Vec<RecallHit> {
    let mut seen = HashSet::new();
    hits.into_iter()
        .filter_map(|hit| {
            let id = hit.uri.strip_prefix(URI_PREFIX)?.to_owned();
            if !seen.insert(id.clone()) {
                return None;
            }
            // The record's own frame: the hit's, unless the hit is a chunk of it.
            let frame = mem
                .frame_by_id(hit.frame_id)
                .ok()
                .filter(|f| f.uri.as_deref() == Some(hit.uri.as_str()))
                .or_else(|| mem.frame_by_uri(&hit.uri).ok());
            let timestamp = frame.as_ref().map(|f| f.timestamp);
            let text = frame
                .and_then(|f| mem.frame_canonical_payload(f.id).ok())
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or(hit.text);
            Some(RecallHit {
                id,
                text,
                score: hit.score,
                timestamp,
            })
        })
        .take(k)
        .collect()
}

/// memvid's `ask` wants a [`VecEmbedder`]; its local embedder implements
/// [`EmbeddingProvider`].
struct QueryEmbedder<'a>(&'a LocalTextEmbedder);

impl VecEmbedder for QueryEmbedder<'_> {
    fn embed_query(&self, text: &str) -> memvid_core::Result<Vec<f32>> {
        self.0.embed_text(text)
    }

    fn embedding_dimension(&self) -> usize {
        self.0.dimension()
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| backend_err(format!("blocking task failed: {e}")))?
}

async fn remove_if_exists(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Makes sure the pinned model files are in `dir`, downloading any that are missing or
/// differ from the pinned hash.
async fn ensure_model(dir: &Path) -> Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    for file in &MODEL_FILES {
        let path = dir.join(file.file_name);
        if path.is_file() && sha256_file(&path).await? == file.sha256 {
            continue;
        }
        tracing::info!(file = file.file_name, dir = %dir.display(), "downloading embedding model file");
        download(file, &path).await?;
    }
    Ok(())
}

async fn sha256_file(path: &Path) -> Result<String> {
    let path = path.to_owned();
    blocking(move || {
        let mut f = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut f, &mut hasher)?;
        Ok(format!("{:x}", hasher.finalize()))
    })
    .await
}

async fn download(file: &ModelFile, dest: &Path) -> Result<()> {
    let model_err = |e: &dyn std::fmt::Display| MemoryError::Model(format!("{}: {e}", file.url));
    let client = reqwest::Client::builder()
        .user_agent("valerie-memory")
        .build()
        .map_err(|e| model_err(&e))?;
    let resp = client
        .get(file.url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| model_err(&e))?;
    let tmp = dest.with_extension("download");
    let mut out = tokio::fs::File::create(&tmp).await?;
    let mut hasher = Sha256::new();
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| model_err(&e))?;
        hasher.update(&chunk);
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    drop(out);
    let got = format!("{:x}", hasher.finalize());
    if got != file.sha256 {
        remove_if_exists(&tmp).await?;
        return Err(MemoryError::Model(format!(
            "{}: sha256 {got}, expected {}",
            file.url, file.sha256
        )));
    }
    tokio::fs::rename(&tmp, dest).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, text: &str) -> MemoryRecord {
        MemoryRecord {
            id: id.to_owned(),
            text: text.to_owned(),
            timestamp: Some(1_683_554_160),
        }
    }

    /// Needs the embedding model (downloaded on first run, ~134 MB).
    #[tokio::test]
    #[ignore = "downloads the embedding model"]
    async fn build_recall_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let backend = MemvidBackend::new(dir.path()).await.unwrap();
        assert!(backend.open("conv").await.unwrap().is_none());

        let store = backend.create("conv").await.unwrap();
        store
            .put(vec![
                record(
                    "D1:1",
                    "Caroline said, \"I went to an LGBTQ support group yesterday.\"",
                ),
                record(
                    "D1:2",
                    "Melanie said, \"I painted a sunrise over the lake last week.\"",
                ),
                record(
                    "D1:3",
                    "Caroline said, \"I'm researching adoption agencies.\"",
                ),
            ])
            .await
            .unwrap();
        assert!(matches!(
            store.put(vec![record("D1:1", "again")]).await,
            Err(MemoryError::DuplicateId(_))
        ));
        store.commit().await.unwrap();

        for mode in [
            RecallMode::Hybrid,
            RecallMode::Semantic,
            RecallMode::Lexical,
        ] {
            let recall = store
                .recall(RecallQuery {
                    text: "What did Melanie paint?".into(),
                    k: 2,
                    mode,
                })
                .await
                .unwrap();
            assert!(recall.hits.len() <= 2, "{mode}");
            assert_eq!(recall.fallback, None, "{mode}");
            assert_eq!(
                recall.hits.first().map(|h| h.id.as_str()),
                Some("D1:2"),
                "{mode}: {recall:?}"
            );
        }
        drop(store);

        // Stock memvid 2.0.140 raised LexNotEnabled here: Tantivy matches "camps"/"plans"
        // by stem, the literal AND evaluation culls the hit, and the fallback went to a
        // legacy index that does not exist. With the patched memvid neither mode falls back.
        let store = backend.create("stems").await.unwrap();
        store
            .put(vec![
                record("D2:1", "Melanie camps by the lake and plans weekend trips."),
                record("D2:2", "Caroline paints portraits of her family."),
            ])
            .await
            .unwrap();
        store.commit().await.unwrap();
        let ask = |mode| RecallQuery {
            text: "camping planning".into(),
            k: 1,
            mode,
        };
        let hybrid = store.recall(ask(RecallMode::Hybrid)).await.unwrap();
        assert_eq!(hybrid.fallback, None, "{hybrid:?}");
        assert_eq!(hybrid.hits.first().map(|h| h.id.as_str()), Some("D2:1"));
        let lexical = store.recall(ask(RecallMode::Lexical)).await.unwrap();
        assert_eq!(lexical.fallback, None, "{lexical:?}");
        drop(store);

        let reopened = backend.open("conv").await.unwrap().expect("committed");
        assert_eq!(reopened.count().await.unwrap(), 3);
        let recall = reopened
            .recall(RecallQuery {
                text: "adoption agencies".into(),
                k: 1,
                mode: RecallMode::Hybrid,
            })
            .await
            .unwrap();
        assert_eq!(recall.hits[0].id, "D1:3");
        assert_eq!(recall.hits[0].timestamp, Some(1_683_554_160));

        // A project memory keeps growing across sessions: reopen, append, commit, recall both.
        drop(reopened);
        let grown = backend.open_or_create("conv").await.unwrap();
        assert!(matches!(
            grown.put(vec![record("D1:2", "already committed")]).await,
            Err(MemoryError::DuplicateId(_))
        ));
        grown
            .put(vec![MemoryRecord {
                id: "S2:1".into(),
                text: "Alice said, \"our staging database listens on port 6543\"".into(),
                timestamp: Some(1_764_000_000),
            }])
            .await
            .unwrap();
        grown.commit().await.unwrap();
        drop(grown);
        let reopened = backend.open_or_create("conv").await.unwrap();
        assert_eq!(reopened.count().await.unwrap(), 4);
        let ask = |text: &str| RecallQuery {
            text: text.into(),
            k: 1,
            mode: RecallMode::Hybrid,
        };
        let staging = reopened
            .recall(ask("which port is staging on?"))
            .await
            .unwrap();
        assert_eq!(staging.hits[0].id, "S2:1", "{staging:?}");
        assert_eq!(
            staging.hits[0].text, "Alice said, \"our staging database listens on port 6543\"",
            "the record as put, without memvid's metadata lines"
        );
        assert_eq!(staging.hits[0].timestamp, Some(1_764_000_000));
        let old = reopened.recall(ask("adoption agencies")).await.unwrap();
        assert_eq!(old.hits[0].id, "D1:3", "earlier records survive the append");
        drop(reopened);

        // A marker from another format is refused, never silently discarded.
        let marker = dir.path().join("conv.complete");
        let text = std::fs::read_to_string(&marker).unwrap();
        std::fs::write(&marker, text.replace("\"format\":2", "\"format\":1")).unwrap();
        let err = backend.open_or_create("conv").await.err().expect("refused");
        assert!(err.to_string().contains("refusing to discard"), "{err}");
        assert!(dir.path().join("conv.mv2").is_file());
    }

    #[tokio::test]
    async fn uncommitted_namespace_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.mv2"), b"partial").unwrap();
        let backend = MemvidBackend {
            dir: dir.path().to_owned(),
            embedder: Arc::new(LocalTextEmbedder::new(TextEmbedConfig::default()).unwrap()),
        };
        assert!(backend.open("x").await.unwrap().is_none());
        assert!(backend.open("../x").await.is_err());
    }
}
