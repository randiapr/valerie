// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! End-to-end API tests: real router, real (in-memory) Iceberg store, fake agent.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use valerie_backend::auth::{AuthStore, LoginLimiter};
use valerie_backend::gateway::Gateway;
use valerie_backend::gateway::LlmConfig;
use valerie_backend::runner::{Executor, RunManager, RunnerConfig};
use valerie_backend::state::AppState;
use valerie_backend::storage::{
    self, CatalogConfig, EventRecord, RtkSavingsRecord, RunQuery, RunRecord, RunStore,
    StorageConfig, UsageQuery, UsageRecord,
};
use valerie_core::{AgentError, AgentSettings, EventSink, RunOutcome};
use valerie_types::{
    AgentEvent, CSRF_TOKEN_HEADER, CreateRunResponse, RunDetail, RunEvent, RunId, RunStatus,
    RunSummary, Usage, UsageSummary,
};

const TOKEN: &str = "test-token";

/// Emits a tool round-trip and usage, or waits for cancellation when the prompt says "hang".
struct FakeExecutor;

#[async_trait]
impl Executor for FakeExecutor {
    async fn execute(
        &self,
        settings: &AgentSettings,
        prompt: &str,
        _workspace: &Path,
        sink: &dyn EventSink,
        cancel: CancellationToken,
    ) -> Result<RunOutcome, AgentError> {
        if prompt == "hang" {
            cancel.cancelled().await;
            return Err(AgentError::Cancelled);
        }
        sink.emit(AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "shell".into(),
            args: serde_json::json!({"command": "git status"}),
        });
        sink.emit(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "shell".into(),
            output: "exit_code: 0\nrtk_command: rtk git status\n---\nclean".into(),
            is_error: false,
            exit_code: Some(0),
            rewritten: Some("rtk git status".into()),
        });
        let usage = Usage {
            provider: "anthropic".into(),
            model: settings.model.clone(),
            input_tokens: 1_200,
            output_tokens: 300,
            cost_micros: 10_800,
            ..Usage::default()
        };
        sink.emit(AgentEvent::Usage(usage.clone()));
        sink.emit(AgentEvent::AssistantMessage {
            text: "done".into(),
        });
        Ok(RunOutcome {
            final_text: "done".into(),
            usage,
            rtk: None,
        })
    }
}

/// A store whose `flush` waits until the gate is opened, holding finished runs in the
/// window between their terminal status and their final Iceberg commit.
struct GatedFlush {
    inner: Arc<dyn RunStore>,
    gate: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl RunStore for GatedFlush {
    async fn append_run(&self, r: RunRecord) -> storage::Result<()> {
        self.inner.append_run(r).await
    }
    async fn append_events(&self, e: Vec<EventRecord>) -> storage::Result<()> {
        self.inner.append_events(e).await
    }
    async fn append_usage(&self, u: Vec<UsageRecord>) -> storage::Result<()> {
        self.inner.append_usage(u).await
    }
    async fn append_rtk_savings(&self, s: RtkSavingsRecord) -> storage::Result<()> {
        self.inner.append_rtk_savings(s).await
    }
    async fn flush(&self) -> storage::Result<()> {
        let _open = self.gate.acquire().await.expect("gate never closes");
        self.inner.flush().await
    }
    async fn list_runs(&self, q: RunQuery) -> storage::Result<Vec<RunSummary>> {
        self.inner.list_runs(q).await
    }
    async fn get_run(&self, id: RunId) -> storage::Result<Option<RunSummary>> {
        self.inner.get_run(id).await
    }
    async fn run_record(&self, id: RunId) -> storage::Result<Option<RunRecord>> {
        self.inner.run_record(id).await
    }
    async fn open_cli_sessions(&self) -> storage::Result<Vec<RunRecord>> {
        self.inner.open_cli_sessions().await
    }
    async fn events(&self, id: RunId, after_seq: Option<u64>) -> storage::Result<Vec<RunEvent>> {
        self.inner.events(id, after_seq).await
    }
    async fn usage(&self, q: UsageQuery) -> storage::Result<UsageSummary> {
        self.inner.usage(q).await
    }
    async fn append_memories(&self, m: Vec<storage::MemoryRow>) -> storage::Result<()> {
        self.inner.append_memories(m).await
    }
    async fn memory_count(&self, namespace: &str) -> storage::Result<usize> {
        self.inner.memory_count(namespace).await
    }
    async fn memory_rows(&self, namespace: &str) -> storage::Result<Vec<storage::MemoryRow>> {
        self.inner.memory_rows(namespace).await
    }
    async fn rtk_savings(&self, id: RunId) -> storage::Result<valerie_types::RtkSavings> {
        self.inner.rtk_savings(id).await
    }
}

async fn memory_store() -> Arc<dyn RunStore> {
    storage::open_store(&StorageConfig {
        catalog: CatalogConfig::Memory,
        ..StorageConfig::default()
    })
    .await
    .unwrap()
}

async fn app() -> (Router, tempfile::TempDir) {
    let (app, dir, _) = app_with(memory_store().await).await;
    (app, dir)
}

async fn app_with(store: Arc<dyn RunStore>) -> (Router, tempfile::TempDir, Arc<RunManager>) {
    let dir = tempfile::tempdir().unwrap();
    let runs = Arc::new(RunManager::new(
        store.clone(),
        Arc::new(FakeExecutor),
        RunnerConfig {
            data_dir: dir.path().to_owned(),
            model: "claude-opus-5-5".into(),
            max_turns: 5,
            max_concurrent_runs: 2,
        },
    ));
    let state = AppState {
        store,
        runs: runs.clone(),
        llm: Arc::new(Gateway::new(LlmConfig::default(), None)),
        auth: Arc::new(AuthStore::memory().await.unwrap()),
        login: Arc::new(LoginLimiter::default()),
        memory: Arc::new(valerie_backend::memory::MemoryService::disabled()),
        api_token: Some(Arc::from(TOKEN)),
    };
    (valerie_backend::api::router(state, None), dir, runs)
}

struct DashboardSession {
    cookie: String,
    csrf: String,
}

async fn open_dashboard_session(app: &Router) -> DashboardSession {
    let me = Request::get("/api/me")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(me).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|v| v.to_str().ok()?.split(';').next().map(str::to_owned))
        .expect("missing Set-Cookie");
    let csrf = resp
        .headers()
        .get(CSRF_TOKEN_HEADER)
        .expect("missing x-csrf-token")
        .to_str()
        .unwrap()
        .to_owned();
    DashboardSession { cookie, csrf }
}

fn req(
    session: &DashboardSession,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::COOKIE, &session.cookie)
        .header(CSRF_TOKEN_HEADER, &session.csrf);
    match body {
        Some(b) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

async fn send(app: &Router, r: Request<Body>) -> (StatusCode, Vec<u8>) {
    let resp = app.clone().oneshot(r).await.unwrap();
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, body)
}

async fn wait_for_status(
    app: &Router,
    session: &DashboardSession,
    run_id: &str,
    want: RunStatus,
) -> RunDetail {
    for _ in 0..100 {
        let (status, body) = send(
            app,
            req(session, "GET", &format!("/api/runs/{run_id}"), None),
        )
        .await;
        if status == StatusCode::OK {
            let detail: RunDetail = serde_json::from_slice(&body).unwrap();
            if detail.run.status == want {
                return detail;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("run {run_id} never reached {want}");
}

#[tokio::test]
async fn health_needs_no_auth_but_api_does() {
    let (app, _dir) = app().await;
    let ok = Request::get("/healthz").body(Body::empty()).unwrap();
    assert_eq!(send(&app, ok).await.0, StatusCode::OK);

    let no_token = Request::get("/api/runs").body(Body::empty()).unwrap();
    assert_eq!(send(&app, no_token).await.0, StatusCode::UNAUTHORIZED);

    // Direct non-dashboard access to `/api/runs` and `/api/usage` is rejected (403), even
    // with a valid Bearer or query token, until a dashboard session is established.
    let direct_runs = Request::get(format!("/api/runs?token={TOKEN}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, direct_runs).await.0, StatusCode::FORBIDDEN);

    let direct_usage = Request::get("/api/usage?days=7")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, direct_usage).await.0, StatusCode::FORBIDDEN);

    // Accessing `/api/runs` via a dashboard session (cookie + x-csrf-token) succeeds.
    let session = open_dashboard_session(&app).await;
    assert_eq!(
        send(&app, req(&session, "GET", "/api/runs", None)).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn run_lifecycle_end_to_end() {
    let (app, _dir) = app().await;
    let session = open_dashboard_session(&app).await;

    let (status, body) = send(
        &app,
        req(
            &session,
            "POST",
            "/api/runs",
            Some(serde_json::json!({"prompt": "check git status"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let CreateRunResponse { run_id } = serde_json::from_slice(&body).unwrap();
    let id = run_id.to_string();

    let detail = wait_for_status(&app, &session, &id, RunStatus::Succeeded).await;
    let kinds: Vec<&str> = detail.events.iter().map(|e| e.event.kind()).collect();
    assert_eq!(
        kinds,
        [
            "status",
            "status",
            "tool_call",
            "tool_result",
            "usage",
            "assistant_message",
            "status"
        ]
    );
    assert!(detail.events.windows(2).all(|w| w[0].seq + 1 == w[1].seq));

    // Finished runs are flushed to Iceberg and dropped from memory; poll until the list
    // reflects the stored copy with usage totals.
    let mut listed = None;
    for _ in 0..100 {
        let (_, body) = send(&app, req(&session, "GET", "/api/runs", None)).await;
        let runs: Vec<RunSummary> = serde_json::from_slice(&body).unwrap();
        if let Some(r) = runs.into_iter().find(|r| {
            r.run_id == run_id && r.status == RunStatus::Succeeded && r.cost_micros == 10_800
        }) {
            listed = Some(r);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let listed = listed.expect("run listed with usage");
    assert_eq!(listed.input_tokens, 1_200);

    // SSE replays everything then sends `end`.
    let (status, body) = send(
        &app,
        req(&session, "GET", &format!("/api/runs/{id}/events"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    assert_eq!(text.matches("event: run_event").count(), 7);
    assert!(text.contains("event: end"));
    assert!(text.contains("rtk git status"));

    let (status, body) = send(&app, req(&session, "GET", "/api/usage?days=7", None)).await;
    assert_eq!(status, StatusCode::OK);
    let usage: UsageSummary = serde_json::from_slice(&body).unwrap();
    assert_eq!(usage.total_cost_micros, 10_800);

    // Cancelling a finished run conflicts.
    let (status, _) = send(
        &app,
        req(&session, "POST", &format!("/api/runs/{id}/cancel"), None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn cancel_active_run() {
    let (app, _dir) = app().await;
    let session = open_dashboard_session(&app).await;
    let (_, body) = send(
        &app,
        req(
            &session,
            "POST",
            "/api/runs",
            Some(serde_json::json!({"prompt": "hang"})),
        ),
    )
    .await;
    let CreateRunResponse { run_id } = serde_json::from_slice(&body).unwrap();
    let id = run_id.to_string();
    wait_for_status(&app, &session, &id, RunStatus::Running).await;

    let (status, _) = send(
        &app,
        req(&session, "POST", &format!("/api/runs/{id}/cancel"), None),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    wait_for_status(&app, &session, &id, RunStatus::Cancelled).await;
}

/// A finished run stays in memory until its final flush lands. Cancelling it in that window
/// must conflict like cancelling a stored finished run, not report a cancel as accepted.
#[tokio::test]
async fn cancel_finished_run_before_flush_conflicts() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (app, _dir, runs) = app_with(Arc::new(GatedFlush {
        inner: memory_store().await,
        gate: gate.clone(),
    }))
    .await;
    let session = open_dashboard_session(&app).await;
    let (_, body) = send(
        &app,
        req(
            &session,
            "POST",
            "/api/runs",
            Some(serde_json::json!({"prompt": "check git status"})),
        ),
    )
    .await;
    let CreateRunResponse { run_id } = serde_json::from_slice(&body).unwrap();
    let id = run_id.to_string();
    // Served from memory: the flush is held, so the run is finished but still active.
    wait_for_status(&app, &session, &id, RunStatus::Succeeded).await;
    assert_eq!(runs.active_count(), 1);

    let cancel = || req(&session, "POST", &format!("/api/runs/{id}/cancel"), None);
    let (status, body) = send(&app, cancel()).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert!(String::from_utf8_lossy(&body).contains("already succeeded"));

    // Still a conflict once the flush lands and the run is served from the store.
    gate.add_permits(1);
    for _ in 0..100 {
        if runs.active_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(runs.active_count(), 0, "run never left memory");
    assert_eq!(send(&app, cancel()).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn rejects_bad_input() {
    let (app, _dir) = app().await;
    let session = open_dashboard_session(&app).await;
    let (status, _) = send(
        &app,
        req(
            &session,
            "POST",
            "/api/runs",
            Some(serde_json::json!({"prompt": "  "})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send(
        &app,
        req(
            &session,
            "POST",
            "/api/runs",
            Some(serde_json::json!({"prompt": "x", "repo": "--upload-pack=evil"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let missing = "/api/runs/0190a2f0-0000-7000-8000-000000000000";
    assert_eq!(
        send(&app, req(&session, "GET", missing, None)).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, _) = send(&app, req(&session, "GET", "/api/runs?status=bogus", None)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
