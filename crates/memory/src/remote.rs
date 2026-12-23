// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Thin HTTP [`MemoryBackend`] client talking to the dedicated `valerie-context` service.
//!
//! Keeps `valerie-backend` decoupled from embedded HelixDB and ONNX runtime dependencies:
//! - Writes (`create`, `open_or_create`, `put`) go to `write_url` (the single HelixDB writer).
//! - Reads (`open`, `recall`, `count`) go to `read_url` when configured (optional read-only
//!   `valerie-context --mode reader` replicas), falling back to `write_url`.
//! - `commit()` is a no-op because `valerie-context` commits durably on every `put` with strong
//!   search consistency.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, RequestBuilder, Response, StatusCode};

use crate::context::{
    ContextGraphStore, ContextNodeInput, ContextRecallRequest, ContextRecallResponse,
    LineageOptions, LineageResponse, ShortestPathRequest, ShortestPathResponse,
    UpsertContextNodesRequest,
};
use crate::wire::{
    CountResponse, ErrorBody, MetaResponse, OpenNamespaceResponse, PutRecordsRequest,
};
use crate::{
    MemoryBackend, MemoryError, MemoryRecord, MemoryStore, Recall, RecallQuery, Result,
    validate_namespace,
};

const BACKEND: &str = "valerie-context";
/// Records sent per HTTP `put` request so bulk ingests/rebuilds stay well under request timeouts.
const REMOTE_PUT_CHUNK: usize = 32;

#[derive(Debug, Clone)]
pub struct RemoteConfig {
    /// Base URL of the `valerie-context` writer service (e.g. `http://context:8789`).
    pub write_url: String,
    /// Optional base URL of a read-only `valerie-context` replica for read scale-out.
    pub read_url: Option<String>,
    /// Optional shared bearer token (`VALERIE_CONTEXT_TOKEN`).
    pub token: Option<String>,
    /// HTTP request timeout in seconds.
    pub timeout_secs: u64,
}

impl RemoteConfig {
    pub fn new(write_url: impl Into<String>) -> Self {
        Self {
            write_url: write_url.into(),
            read_url: None,
            token: None,
            timeout_secs: 60,
        }
    }
}

struct Shared {
    http: Client,
    write_url: String,
    read_url: String,
    token: Option<String>,
}

impl Shared {
    fn auth(&self, req: RequestBuilder) -> RequestBuilder {
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    fn write_endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.write_url)
    }

    fn read_endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.read_url)
    }
}

pub struct RemoteMemoryBackend {
    shared: Arc<Shared>,
    description: String,
}

impl RemoteMemoryBackend {
    /// Connects to `valerie-context` and verifies `/v1/meta`.
    pub async fn connect(cfg: RemoteConfig) -> Result<Self> {
        let http = Client::builder()
            .user_agent("valerie-memory-remote")
            .timeout(Duration::from_secs(cfg.timeout_secs.max(5)))
            .build()
            .map_err(backend_err)?;
        let write_url = cfg.write_url.trim_end_matches('/').to_owned();
        let read_url = cfg
            .read_url
            .as_deref()
            .map(|u| u.trim_end_matches('/').to_owned())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| write_url.clone());

        let shared = Arc::new(Shared {
            http,
            write_url,
            read_url,
            token: cfg.token.filter(|t| !t.is_empty()),
        });

        let resp = shared
            .auth(shared.http.get(shared.write_endpoint("/v1/meta")))
            .send()
            .await
            .map_err(backend_err)?;
        let meta: MetaResponse = decode_json(resp).await?;

        Ok(Self {
            shared,
            description: meta.description,
        })
    }
}

#[async_trait]
impl MemoryBackend for RemoteMemoryBackend {
    fn describe(&self) -> String {
        self.description.clone()
    }

    async fn open(&self, namespace: &str) -> Result<Option<Arc<dyn MemoryStore>>> {
        validate_namespace(namespace)?;
        let resp = self
            .shared
            .auth(
                self.shared.http.post(
                    self.shared
                        .read_endpoint(&format!("/v1/namespaces/{namespace}/open")),
                ),
            )
            .send()
            .await
            .map_err(backend_err)?;
        let body: OpenNamespaceResponse = decode_json(resp).await?;
        if !body.exists {
            return Ok(None);
        }
        Ok(Some(Arc::new(RemoteMemoryStore {
            shared: self.shared.clone(),
            namespace: namespace.to_owned(),
        })))
    }

    async fn create(&self, namespace: &str) -> Result<Arc<dyn MemoryStore>> {
        validate_namespace(namespace)?;
        let resp = self
            .shared
            .auth(
                self.shared.http.post(
                    self.shared
                        .write_endpoint(&format!("/v1/namespaces/{namespace}/create")),
                ),
            )
            .send()
            .await
            .map_err(backend_err)?;
        check_empty(resp).await?;
        Ok(Arc::new(RemoteMemoryStore {
            shared: self.shared.clone(),
            namespace: namespace.to_owned(),
        }))
    }

    async fn open_or_create(&self, namespace: &str) -> Result<Arc<dyn MemoryStore>> {
        validate_namespace(namespace)?;
        let resp = self
            .shared
            .auth(
                self.shared.http.post(
                    self.shared
                        .write_endpoint(&format!("/v1/namespaces/{namespace}/open-or-create")),
                ),
            )
            .send()
            .await
            .map_err(backend_err)?;
        check_empty(resp).await?;
        Ok(Arc::new(RemoteMemoryStore {
            shared: self.shared.clone(),
            namespace: namespace.to_owned(),
        }))
    }
}

#[async_trait]
impl ContextGraphStore for RemoteMemoryBackend {
    async fn upsert_nodes(&self, namespace: &str, nodes: Vec<ContextNodeInput>) -> Result<()> {
        validate_namespace(namespace)?;
        if nodes.is_empty() {
            return Ok(());
        }
        let resp = self
            .shared
            .auth(
                self.shared.http.post(
                    self.shared
                        .write_endpoint(&format!("/v1/namespaces/{namespace}/context/nodes")),
                ),
            )
            .json(&UpsertContextNodesRequest { nodes })
            .send()
            .await
            .map_err(backend_err)?;
        check_empty(resp).await
    }

    async fn recall_context(
        &self,
        namespace: &str,
        request: ContextRecallRequest,
    ) -> Result<ContextRecallResponse> {
        validate_namespace(namespace)?;
        let resp = self
            .shared
            .auth(
                self.shared.http.post(
                    self.shared
                        .read_endpoint(&format!("/v1/namespaces/{namespace}/context/recall")),
                ),
            )
            .json(&request)
            .send()
            .await
            .map_err(backend_err)?;
        decode_json(resp).await
    }

    async fn lineage(
        &self,
        namespace: &str,
        node_id: &str,
        options: LineageOptions,
    ) -> Result<Option<LineageResponse>> {
        validate_namespace(namespace)?;
        let depth = options.max_depth.to_string();
        let limit = options.limit.to_string();
        let resp = self
            .shared
            .auth(
                self.shared
                    .http
                    .get(
                        self.shared
                            .read_endpoint(&format!("/v1/namespaces/{namespace}/context/lineage")),
                    )
                    .query(&[
                        ("id", node_id),
                        ("depth", depth.as_str()),
                        ("limit", limit.as_str()),
                    ]),
            )
            .send()
            .await
            .map_err(backend_err)?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(decode_json(resp).await?))
    }

    async fn shortest_path(
        &self,
        namespace: &str,
        request: ShortestPathRequest,
    ) -> Result<ShortestPathResponse> {
        validate_namespace(namespace)?;
        let resp = self
            .shared
            .auth(
                self.shared.http.post(
                    self.shared
                        .read_endpoint(&format!("/v1/namespaces/{namespace}/context/path")),
                ),
            )
            .json(&request)
            .send()
            .await
            .map_err(backend_err)?;
        decode_json(resp).await
    }
}

struct RemoteMemoryStore {
    shared: Arc<Shared>,
    namespace: String,
}

#[async_trait]
impl MemoryStore for RemoteMemoryStore {
    async fn put(&self, records: Vec<MemoryRecord>) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut seen = std::collections::HashSet::with_capacity(records.len());
        for rec in &records {
            if !seen.insert(rec.id.as_str()) {
                return Err(MemoryError::DuplicateId(rec.id.clone()));
            }
        }
        let endpoint = self
            .shared
            .write_endpoint(&format!("/v1/namespaces/{}/records", self.namespace));
        for chunk in records.chunks(REMOTE_PUT_CHUNK) {
            let resp = self
                .shared
                .auth(self.shared.http.post(&endpoint))
                .json(&PutRecordsRequest {
                    records: chunk.to_vec(),
                })
                .send()
                .await
                .map_err(backend_err)?;
            check_empty(resp).await?;
        }
        Ok(())
    }

    async fn commit(&self) -> Result<()> {
        // `valerie-context` commits durably on every `put` with strong search consistency.
        Ok(())
    }

    async fn recall(&self, query: RecallQuery) -> Result<Recall> {
        let resp = self
            .shared
            .auth(
                self.shared.http.post(
                    self.shared
                        .read_endpoint(&format!("/v1/namespaces/{}/recall", self.namespace)),
                ),
            )
            .json(&query)
            .send()
            .await
            .map_err(backend_err)?;
        decode_json(resp).await
    }

    async fn count(&self) -> Result<usize> {
        let resp = self
            .shared
            .auth(
                self.shared.http.get(
                    self.shared
                        .read_endpoint(&format!("/v1/namespaces/{}/count", self.namespace)),
                ),
            )
            .send()
            .await
            .map_err(backend_err)?;
        let body: CountResponse = decode_json(resp).await?;
        Ok(body.count)
    }
}

fn backend_err(e: impl std::fmt::Display) -> MemoryError {
    MemoryError::Backend {
        backend: BACKEND,
        message: e.to_string(),
    }
}

async fn decode_json<T: serde::de::DeserializeOwned>(resp: Response) -> Result<T> {
    let status = resp.status();
    if status.is_success() {
        return resp.json::<T>().await.map_err(backend_err);
    }
    Err(map_error(status, resp).await)
}

async fn check_empty(resp: Response) -> Result<()> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    Err(map_error(status, resp).await)
}

async fn map_error(status: StatusCode, resp: Response) -> MemoryError {
    let text = resp.text().await.unwrap_or_default();
    if let Ok(body) = serde_json::from_str::<ErrorBody>(&text) {
        if body.code == "duplicate_id" {
            let id = body.duplicate_id.unwrap_or(body.message);
            return MemoryError::DuplicateId(id);
        }
        if body.code == "invalid_namespace" {
            return MemoryError::Namespace(body.message);
        }
        return MemoryError::Backend {
            backend: BACKEND,
            message: format!("HTTP {} ({}): {}", status.as_u16(), body.code, body.message),
        };
    }
    MemoryError::Backend {
        backend: BACKEND,
        message: format!("HTTP {}: {}", status.as_u16(), text.trim()),
    }
}
