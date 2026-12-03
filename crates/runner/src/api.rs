// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! HTTP API for `valerie-runner`:
//! - `GET /healthz`: liveness
//! - `POST /v1/runs/{id}/execute`: prepares an ephemeral workspace, runs the agent, streams
//!   newline-delimited JSON [`RunnerFrame`]s, and removes the workspace on completion.
//! - `POST /v1/runs/{id}/cancel`: cancels an in-flight run on this worker.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use subtle::ConstantTimeEq;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_util::sync::CancellationToken;
use tower_http::trace::TraceLayer;
use valerie_core::{AgentError, AgentSettings, EventSink, Rtk, RunOutcome};
use valerie_types::{AgentEvent, RunId};

use crate::wire::{ExecuteRunRequest, RunnerFrame};
use crate::workspace::{prepare, workspace_dir};

#[async_trait]
pub trait WorkerExecutor: Send + Sync + 'static {
    async fn execute(
        &self,
        settings: &AgentSettings,
        prompt: &str,
        workspace: &Path,
        sink: &dyn EventSink,
        cancel: CancellationToken,
    ) -> Result<RunOutcome, AgentError>;
}

pub struct RigWorkerExecutor {
    pub rtk: Rtk,
}

#[async_trait]
impl WorkerExecutor for RigWorkerExecutor {
    async fn execute(
        &self,
        settings: &AgentSettings,
        prompt: &str,
        workspace: &Path,
        sink: &dyn EventSink,
        cancel: CancellationToken,
    ) -> Result<RunOutcome, AgentError> {
        valerie_core::run_agent(settings, prompt, workspace, &self.rtk, sink, cancel).await
    }
}

#[derive(Clone)]
pub struct AppState {
    pub work_dir: PathBuf,
    pub executor: Arc<dyn WorkerExecutor>,
    pub active: Arc<Mutex<HashMap<RunId, CancellationToken>>>,
    pub token: Option<Arc<str>>,
}

impl AppState {
    pub fn new(
        work_dir: PathBuf,
        executor: Arc<dyn WorkerExecutor>,
        token: Option<String>,
    ) -> Self {
        Self {
            work_dir,
            executor,
            active: Arc::new(Mutex::new(HashMap::new())),
            token: token.filter(|t| !t.is_empty()).map(Arc::from),
        }
    }

    pub fn cancel_all(&self) {
        let map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        for tok in map.values() {
            tok.cancel();
        }
    }
}

pub fn router(state: AppState) -> Router {
    let v1 = Router::new()
        .route("/runs/{id}/execute", post(execute_run))
        .route("/runs/{id}/cancel", post(cancel_run))
        .layer(from_fn_with_state(state.clone(), require_token));

    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .nest("/v1", v1)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn require_token(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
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
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

struct ChannelSink(mpsc::UnboundedSender<RunnerFrame>);

impl EventSink for ChannelSink {
    fn emit(&self, event: AgentEvent) {
        let _ = self.0.send(RunnerFrame::Event { event });
    }
}

async fn execute_run(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<RunId>,
    Json(req): Json<ExecuteRunRequest>,
) -> Response {
    let cancel = CancellationToken::new();
    {
        let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.contains_key(&run_id) {
            return (StatusCode::CONFLICT, "run already executing on this worker").into_response();
        }
        active.insert(run_id, cancel.clone());
    }

    let (tx, rx) = mpsc::unbounded_channel::<RunnerFrame>();
    let state_bg = state.clone();
    tokio::spawn(async move {
        let ws = workspace_dir(&state_bg.work_dir, run_id);
        let settings = AgentSettings {
            model: req.model,
            max_turns: req.max_turns.clamp(1, 200),
            ..AgentSettings::default()
        };
        let sink = ChannelSink(tx.clone());
        let final_frame = match prepare(&ws, req.repo.as_deref()).await {
            Ok(()) => match state_bg
                .executor
                .execute(&settings, &req.prompt, &ws, &sink, cancel)
                .await
            {
                Ok(outcome) => RunnerFrame::Completed {
                    text: outcome.final_text,
                },
                Err(AgentError::Cancelled) => RunnerFrame::Cancelled,
                Err(other) => RunnerFrame::Failed {
                    message: other.to_string(),
                },
            },
            Err(e) => RunnerFrame::Failed {
                message: e.to_string(),
            },
        };
        let _ = tx.send(final_frame);
        state_bg
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&run_id);
        // Ephemeral compute: best-effort cleanup of the run workspace.
        let _ = tokio::fs::remove_dir_all(&ws).await;
    });

    let stream = UnboundedReceiverStream::new(rx).map(|frame| {
        let mut line = serde_json::to_string(&frame).unwrap_or_else(|e| {
            format!(
                "{{\"frame\":\"failed\",\"message\":\"{}\"}}",
                e.to_string().replace('"', "'")
            )
        });
        line.push('\n');
        Ok::<_, std::io::Error>(line)
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn cancel_run(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<RunId>,
) -> StatusCode {
    let token = state
        .active
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&run_id)
        .cloned();
    match token {
        Some(t) => {
            t.cancel();
            StatusCode::ACCEPTED
        }
        None => StatusCode::NOT_FOUND,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    struct FakeWorker;

    #[async_trait]
    impl WorkerExecutor for FakeWorker {
        async fn execute(
            &self,
            _settings: &AgentSettings,
            prompt: &str,
            workspace: &Path,
            sink: &dyn EventSink,
            cancel: CancellationToken,
        ) -> Result<RunOutcome, AgentError> {
            assert!(workspace.is_dir());
            sink.emit(AgentEvent::AssistantMessage {
                text: format!("working on {prompt}"),
            });
            if prompt == "hang" {
                cancel.cancelled().await;
                return Err(AgentError::Cancelled);
            }
            Ok(RunOutcome {
                final_text: format!("done: {prompt}"),
                usage: Default::default(),
                rtk: None,
            })
        }
    }

    #[tokio::test]
    async fn streams_events_and_cleans_up_ephemeral_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            dir.path().to_owned(),
            Arc::new(FakeWorker),
            Some("runner-secret".into()),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });

        let run_id = RunId::new();
        let client = reqwest::Client::new();
        let resp = client
            .post(format!("http://{addr}/v1/runs/{run_id}/execute"))
            .bearer_auth("runner-secret")
            .json(&ExecuteRunRequest {
                prompt: "hello".into(),
                model: "claude-opus-5-5".into(),
                max_turns: 4,
                repo: None,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.text().await.unwrap();
        let frames: Vec<RunnerFrame> = body
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(frames.len(), 2);
        assert!(matches!(
            &frames[0],
            RunnerFrame::Event {
                event: AgentEvent::AssistantMessage { text }
            } if text == "working on hello"
        ));
        assert!(matches!(
            &frames[1],
            RunnerFrame::Completed { text } if text == "done: hello"
        ));
        assert!(!workspace_dir(dir.path(), run_id).exists());

        server.abort();
    }
}
