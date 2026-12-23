// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! HTTP API for `valerie-context`.
//!
//! | method | path | |
//! |--------|------|---|
//! | GET | `/healthz` | liveness (`200` on `open`/`fenced`, `503` on `failed`/`closed`; no auth) |
//! | GET | `/readyz` | readiness (`200` when open & index authorities ready, `503` otherwise) |
//! | GET | `/v1/meta` | backend description, model name, dimension, mode |
//! | POST | `/v1/flush` | flush writer memtable to L0 for clean writer handoff (writer only) |
//! | POST | `/v1/namespaces/{ns}/open` | check if namespace exists with matching model/dim |
//! | POST | `/v1/namespaces/{ns}/create` | create/reset namespace (writer only) |
//! | POST | `/v1/namespaces/{ns}/open-or-create` | open existing or create new (writer only) |
//! | POST | `/v1/namespaces/{ns}/records` | embed and durably store records (writer only) |
//! | POST | `/v1/namespaces/{ns}/recall` | semantic, lexical, or hybrid RRF recall |
//! | GET | `/v1/namespaces/{ns}/count` | exact committed record count |
//! | POST | `/v1/namespaces/{ns}/context/nodes` | upsert SDLC context nodes and edges (writer only) |
//! | POST | `/v1/namespaces/{ns}/context/recall` | scoped native hybrid/substring SDLC context recall |
//! | GET | `/v1/namespaces/{ns}/context/lineage` | cross-stage 1-hop and multi-hop node lineage |
//! | POST | `/v1/namespaces/{ns}/context/path` | unweighted bidirectional shortest path between nodes |

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use helix_db_engine::StorageState;
use serde::Deserialize;
use subtle::ConstantTimeEq;
use tower_http::trace::TraceLayer;
use valerie_memory::context::{
    ContextGraphStore, ContextRecallRequest, ContextRecallResponse, DEFAULT_LINEAGE_DEPTH,
    DEFAULT_LINEAGE_LIMIT, LineageOptions, LineageResponse, ShortestPathRequest,
    ShortestPathResponse, UpsertContextNodesRequest,
};
use valerie_memory::wire::{
    CountResponse, ErrorBody, MetaResponse, OpenNamespaceResponse, PutRecordsRequest,
};
use valerie_memory::{MemoryBackend, MemoryError, Recall, RecallQuery};

use crate::helix::HelixContextBackend;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub backend: Arc<HelixContextBackend>,
    pub token: Option<Arc<str>>,
}

pub fn router(state: AppState) -> Router {
    let v1 = Router::new()
        .route("/meta", get(meta))
        .route("/flush", post(flush))
        .route("/namespaces/{ns}/open", post(open_ns))
        .route("/namespaces/{ns}/create", post(create_ns))
        .route("/namespaces/{ns}/open-or-create", post(open_or_create_ns))
        .route(
            "/namespaces/{ns}/records",
            post(put_records).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .route("/namespaces/{ns}/recall", post(recall))
        .route("/namespaces/{ns}/count", get(count))
        .route(
            "/namespaces/{ns}/context/nodes",
            post(upsert_context_nodes).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .route("/namespaces/{ns}/context/recall", post(recall_context))
        .route("/namespaces/{ns}/context/lineage", get(context_lineage))
        .route("/namespaces/{ns}/context/path", post(context_shortest_path))
        .layer(from_fn_with_state(state.clone(), require_token));

    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .nest("/v1", v1)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn require_token(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let Some(expected) = &state.token else {
        return Ok(next.run(req).await);
    };
    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    match provided {
        Some(tok) if bool::from(tok.as_bytes().ct_eq(expected.as_bytes())) => {
            Ok(next.run(req).await)
        }
        _ => Err(ApiError::unauthorized()),
    }
}

async fn healthz(State(state): State<AppState>) -> Response {
    if state.backend.is_live() {
        return (StatusCode::OK, "ok").into_response();
    }
    let storage = state.backend.storage_state();
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorBody::new(
            format!("storage_{}", storage.as_str()),
            format!("embedded helix-db storage is {}", storage.as_str()),
        )),
    )
        .into_response()
}

async fn readyz(State(state): State<AppState>) -> Response {
    match state.backend.storage_state() {
        StorageState::Open if state.backend.is_ready() => (StatusCode::OK, "ready").into_response(),
        StorageState::Open => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorBody::new(
                "indexes_not_ready",
                "embedded helix-db index runtime authorities are not ready",
            )),
        )
            .into_response(),
        StorageState::Fenced => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorBody::new(
                "writer_fenced",
                "embedded helix-db writer was fenced by another writer",
            )),
        )
            .into_response(),
        StorageState::Failed => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorBody::new(
                "storage_failed",
                "embedded helix-db storage closed after a background task failure",
            )),
        )
            .into_response(),
        StorageState::Closed => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorBody::new(
                "storage_closed",
                "embedded helix-db storage is closed",
            )),
        )
            .into_response(),
    }
}

async fn meta(State(state): State<AppState>) -> Json<MetaResponse> {
    Json(MetaResponse {
        description: state.backend.describe(),
        model: state.backend.model_name().to_owned(),
        dimension: state.backend.dimension(),
        mode: state.backend.mode().as_str().to_owned(),
    })
}

async fn flush(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    state.backend.flush_writer_memtable().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn open_ns(
    State(state): State<AppState>,
    Path(ns): Path<String>,
) -> Result<Json<OpenNamespaceResponse>, ApiError> {
    let exists = state.backend.open(&ns).await?.is_some();
    Ok(Json(OpenNamespaceResponse { exists }))
}

async fn create_ns(
    State(state): State<AppState>,
    Path(ns): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.backend.create(&ns).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn open_or_create_ns(
    State(state): State<AppState>,
    Path(ns): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.backend.open_or_create(&ns).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn put_records(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Json(req): Json<PutRecordsRequest>,
) -> Result<StatusCode, ApiError> {
    let store = state.backend.open_or_create(&ns).await?;
    store.put(req.records).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn recall(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Json(query): Json<RecallQuery>,
) -> Result<Json<Recall>, ApiError> {
    let Some(store) = state.backend.open(&ns).await? else {
        return Ok(Json(Recall::default()));
    };
    Ok(Json(store.recall(query).await?))
}

async fn count(
    State(state): State<AppState>,
    Path(ns): Path<String>,
) -> Result<Json<CountResponse>, ApiError> {
    let Some(store) = state.backend.open(&ns).await? else {
        return Ok(Json(CountResponse { count: 0 }));
    };
    Ok(Json(CountResponse {
        count: store.count().await?,
    }))
}

#[derive(Debug, Deserialize)]
struct LineageQuery {
    id: String,
    #[serde(default)]
    depth: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn upsert_context_nodes(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Json(req): Json<UpsertContextNodesRequest>,
) -> Result<StatusCode, ApiError> {
    state.backend.upsert_nodes(&ns, req.nodes).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn recall_context(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Json(req): Json<ContextRecallRequest>,
) -> Result<Json<ContextRecallResponse>, ApiError> {
    Ok(Json(state.backend.recall_context(&ns, req).await?))
}

async fn context_lineage(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Query(q): Query<LineageQuery>,
) -> Result<Response, ApiError> {
    let options = LineageOptions {
        max_depth: q.depth.unwrap_or(DEFAULT_LINEAGE_DEPTH),
        limit: q.limit.unwrap_or(DEFAULT_LINEAGE_LIMIT),
    };
    match state.backend.lineage(&ns, &q.id, options).await? {
        Some(resp) => Ok(Json::<LineageResponse>(resp).into_response()),
        None => Ok((
            StatusCode::NOT_FOUND,
            Json(ErrorBody::new(
                "not_found",
                format!("node `{}` not found", q.id),
            )),
        )
            .into_response()),
    }
}

async fn context_shortest_path(
    State(state): State<AppState>,
    Path(ns): Path<String>,
    Json(req): Json<ShortestPathRequest>,
) -> Result<Json<ShortestPathResponse>, ApiError> {
    Ok(Json(state.backend.shortest_path(&ns, req).await?))
}

struct ApiError {
    status: StatusCode,
    body: ErrorBody,
}

impl ApiError {
    fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            body: ErrorBody::new("unauthorized", "invalid or missing bearer token"),
        }
    }
}

impl From<MemoryError> for ApiError {
    fn from(err: MemoryError) -> Self {
        match err {
            MemoryError::Namespace(ns) => Self {
                status: StatusCode::BAD_REQUEST,
                body: ErrorBody::new("invalid_namespace", ns),
            },
            MemoryError::DuplicateId(id) => Self {
                status: StatusCode::CONFLICT,
                body: ErrorBody::duplicate_id(id),
            },
            MemoryError::Model(msg) => Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                body: ErrorBody::new("model_error", msg),
            },
            MemoryError::Backend { message, .. } => Self {
                status: if message.contains("read-only") {
                    StatusCode::METHOD_NOT_ALLOWED
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                },
                body: ErrorBody::new("backend_error", message),
            },
            MemoryError::Io(e) => Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                body: ErrorBody::new("io_error", e.to_string()),
            },
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{HybridCacheConfig, ServiceMode, StorageConfig};
    use crate::helix::test_support::HashEmbedder;
    use tokio::net::TcpListener;
    use valerie_memory::remote::{RemoteConfig, RemoteMemoryBackend};
    use valerie_memory::{MemoryRecord, RecallMode};

    #[tokio::test]
    async fn remote_client_round_trips_against_context_service() {
        let backend = Arc::new(
            HelixContextBackend::open(
                &StorageConfig::Memory {
                    database: "http-roundtrip".into(),
                },
                &HybridCacheConfig::default(),
                ServiceMode::Writer,
                Arc::new(HashEmbedder::new(64)),
            )
            .await
            .unwrap(),
        );
        let app = router(AppState {
            backend: backend.clone(),
            token: Some(Arc::from("secret-context-token")),
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut cfg = RemoteConfig::new(format!("http://{addr}"));
        cfg.token = Some("secret-context-token".into());
        let remote = RemoteMemoryBackend::connect(cfg).await.unwrap();
        assert!(remote.describe().contains("helix-db v3.10.1"));
        assert!(remote.open("p-1").await.unwrap().is_none());

        let store = remote.open_or_create("p-1").await.unwrap();
        store
            .put(vec![MemoryRecord {
                id: "t1".into(),
                text: "deploy pipeline checks cargo deny and clippy".into(),
                timestamp: Some(1_764_000_000),
            }])
            .await
            .unwrap();
        assert!(matches!(
            store
                .put(vec![MemoryRecord {
                    id: "t1".into(),
                    text: "duplicate".into(),
                    timestamp: Some(1_764_000_001),
                }])
                .await,
            Err(MemoryError::DuplicateId(id)) if id == "t1"
        ));
        assert_eq!(store.count().await.unwrap(), 1);

        let recalled = store
            .recall(RecallQuery {
                text: "cargo deny clippy".into(),
                k: 3,
                mode: RecallMode::Hybrid,
            })
            .await
            .unwrap();
        assert_eq!(recalled.hits.len(), 1);
        assert_eq!(recalled.hits[0].id, "t1");

        // SDLC context multi-hop lineage & shortest-path round-trip through RemoteMemoryBackend.
        use valerie_memory::context::{
            ContextLinkInput, ContextNodeInput, NodeStatus, PathDirection, SdlcStage,
        };
        remote
            .upsert_nodes(
                "p-1",
                vec![
                    ContextNodeInput {
                        id: "plan/1".into(),
                        stage: SdlcStage::Planning,
                        kind: "adr".into(),
                        title: "Plan one".into(),
                        content: "Initial architecture".into(),
                        status: NodeStatus::Active,
                        file_paths: vec![],
                        artifact_ref: None,
                        timestamp: Some(10),
                        supersedes: vec![],
                        resolves: vec![],
                        links: vec![],
                    },
                    ContextNodeInput {
                        id: "code/1".into(),
                        stage: SdlcStage::Coding,
                        kind: "pr".into(),
                        title: "Code one".into(),
                        content: "Implements plan one".into(),
                        status: NodeStatus::Active,
                        file_paths: vec![],
                        artifact_ref: None,
                        timestamp: Some(20),
                        supersedes: vec![],
                        resolves: vec![],
                        links: vec![ContextLinkInput {
                            relation: "IMPLEMENTS".into(),
                            target_id: "plan/1".into(),
                        }],
                    },
                    ContextNodeInput {
                        id: "test/1".into(),
                        stage: SdlcStage::Testing,
                        kind: "suite".into(),
                        title: "Test one".into(),
                        content: "Verifies code one".into(),
                        status: NodeStatus::Active,
                        file_paths: vec![],
                        artifact_ref: None,
                        timestamp: Some(30),
                        supersedes: vec![],
                        resolves: vec![],
                        links: vec![ContextLinkInput {
                            relation: "VERIFIES".into(),
                            target_id: "code/1".into(),
                        }],
                    },
                ],
            )
            .await
            .unwrap();
        let lineage = remote
            .lineage(
                "p-1",
                "test/1",
                LineageOptions {
                    max_depth: 3,
                    limit: 10,
                },
            )
            .await
            .unwrap()
            .expect("remote lineage");
        let reach_ids: Vec<&str> = lineage
            .outgoing_reachable
            .iter()
            .map(|h| h.id.as_str())
            .collect();
        assert_eq!(reach_ids, vec!["code/1", "plan/1"]);
        let path = remote
            .shortest_path(
                "p-1",
                ShortestPathRequest {
                    from: "test/1".into(),
                    to: "plan/1".into(),
                    relation: None,
                    direction: PathDirection::Out,
                    max_depth: 4,
                },
            )
            .await
            .unwrap();
        assert!(path.found);
        let path_ids: Vec<&str> = path.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(path_ids, vec!["test/1", "code/1", "plan/1"]);

        // Missing token must be rejected.
        let bad = RemoteMemoryBackend::connect(RemoteConfig::new(format!("http://{addr}"))).await;
        assert!(bad.is_err());

        // Health, readiness, and handoff flush probes reflect live storage state.
        let http = reqwest::Client::new();
        assert_eq!(
            http.get(format!("http://{addr}/healthz"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            http.get(format!("http://{addr}/readyz"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            http.post(format!("http://{addr}/v1/flush"))
                .bearer_auth("secret-context-token")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );

        // Once closed, both liveness and readiness report 503.
        backend.close().await.unwrap();
        assert_eq!(
            http.get(format!("http://{addr}/healthz"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            http.get(format!("http://{addr}/readyz"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        server.abort();
    }
}
