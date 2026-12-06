// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! CLI sessions served live: uploaded events reach SSE readers as they arrive, are stored like
//! a server run's, end with the session's final status, and survive a backend restart.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use valerie_backend::auth::{AuthStore, DEFAULT_TOKEN_TTL, LoginLimiter};
use valerie_backend::gateway::Gateway;
use valerie_backend::gateway::LlmConfig;
use valerie_backend::memory::MemoryService;
use valerie_backend::runner::{Executor, MAX_EVENT_OUTPUT, RunManager, RunnerConfig};
use valerie_backend::state::AppState;
use valerie_backend::storage::{self, CatalogConfig, RunStore, StorageConfig};
use valerie_core::{AgentError, AgentSettings, EventSink, RunOutcome};
use valerie_types::{
    AgentEvent, CSRF_TOKEN_HEADER, CreateSessionResponse, RunDetail, RunEvent, RunId, RunSource,
    RunStatus, RunSummary, SessionEventsResponse, Usage,
};

struct NoExecutor;

#[async_trait]
impl Executor for NoExecutor {
    async fn execute(
        &self,
        _: &AgentSettings,
        _: &str,
        _: &Path,
        _: &dyn EventSink,
        _: CancellationToken,
    ) -> Result<RunOutcome, AgentError> {
        Err(AgentError::Run("not used".into()))
    }
}

struct App {
    router: Router,
    llm: Arc<Gateway>,
    runs: Arc<RunManager>,
    alice: String,
    bob: String,
}

/// A backend on `store` (pass the same store to simulate a restart).
async fn backend(store: Arc<dyn RunStore>, auth: Arc<AuthStore>, tokens: &(String, String)) -> App {
    let dir = tempfile::tempdir().unwrap().keep();
    let runs = Arc::new(RunManager::new(
        store.clone(),
        Arc::new(NoExecutor),
        RunnerConfig {
            data_dir: dir,
            model: "claude-opus-5-5".into(),
            max_turns: 5,
            max_concurrent_runs: 1,
        },
    ));
    let llm = Arc::new(
        Gateway::new(LlmConfig::default(), Some("org-key".into())).with_live(runs.clone()),
    );
    let state = AppState {
        store,
        runs: runs.clone(),
        llm: llm.clone(),
        auth,
        login: Arc::new(LoginLimiter::default()),
        memory: Arc::new(MemoryService::disabled()),
        api_token: Some(Arc::from("admin-token")),
    };
    App {
        router: valerie_backend::api::router(state, None),
        llm,
        runs,
        alice: tokens.0.clone(),
        bob: tokens.1.clone(),
    }
}

async fn setup() -> (Arc<dyn RunStore>, Arc<AuthStore>, (String, String)) {
    let store: Arc<dyn RunStore> = storage::open_store(&StorageConfig {
        catalog: CatalogConfig::Memory,
        ..StorageConfig::default()
    })
    .await
    .unwrap();
    let auth = Arc::new(AuthStore::memory().await.unwrap());
    let mut tokens = Vec::new();
    for (email, name) in [("alice@example.com", "Alice"), ("bob@example.com", "Bob")] {
        let user = auth
            .add_user(email, name, "a long enough password")
            .await
            .unwrap();
        tokens.push(
            auth.issue_token(&user, "t", DEFAULT_TOKEN_TTL)
                .await
                .unwrap()
                .0,
        );
    }
    let bob = tokens.pop().unwrap();
    (store, auth, (tokens.pop().unwrap(), bob))
}

fn req(method: &str, uri: &str, token: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

impl App {
    async fn call(&self, r: Request<Body>) -> (StatusCode, String) {
        let resp = self.router.clone().oneshot(r).await.unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn open(&self) -> RunId {
        let (status, body) = self
            .call(req(
                "POST",
                "/api/sessions",
                &self.alice,
                serde_json::json!({"model": "claude-opus-5-5"}),
            ))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        serde_json::from_str::<CreateSessionResponse>(&body)
            .unwrap()
            .run_id
    }

    async fn upload(
        &self,
        token: &str,
        id: RunId,
        first: u64,
        events: &[AgentEvent],
    ) -> (StatusCode, String) {
        self.call(req(
            "POST",
            &format!("/api/sessions/{id}/events"),
            token,
            serde_json::json!({"first": first, "events": events}),
        ))
        .await
    }

    async fn dashboard_session(&self, token: &str) -> (String, String) {
        let me = Request::get("/api/me")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let resp = self.router.clone().oneshot(me).await.unwrap();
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
        (cookie, csrf)
    }

    async fn dashboard_call(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: serde_json::Value,
    ) -> (StatusCode, String) {
        let (cookie, csrf) = self.dashboard_session(token).await;
        let r = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::COOKIE, cookie)
            .header(CSRF_TOKEN_HEADER, csrf)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.call(r).await
    }

    async fn detail(&self, id: RunId) -> RunDetail {
        let (status, body) = self
            .dashboard_call(
                "GET",
                &format!("/api/runs/{id}"),
                &self.alice,
                serde_json::json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    /// Reads `/api/runs/{id}/events` until the `end` event, in the background.
    fn follow(&self, id: RunId) -> tokio::task::JoinHandle<Vec<RunEvent>> {
        let (router, token) = (self.router.clone(), self.bob.clone());
        tokio::spawn(async move {
            let me = Request::get("/api/me")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let resp = router.clone().oneshot(me).await.unwrap();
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
            let r = Request::get(format!("/api/runs/{id}/events"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::COOKIE, cookie)
                .header(CSRF_TOKEN_HEADER, csrf)
                .body(Body::empty())
                .unwrap();
            let mut body = router.oneshot(r).await.unwrap().into_body();
            let (mut buf, mut events) = (String::new(), Vec::new());
            while let Some(frame) = body.frame().await {
                let Ok(data) = frame.unwrap().into_data() else {
                    continue;
                };
                buf.push_str(&String::from_utf8_lossy(&data));
                while let Some(end) = buf.find("\n\n") {
                    let block: String = buf.drain(..end + 2).collect();
                    if block.contains("event: end") {
                        return events;
                    }
                    if let Some(json) = block.lines().find_map(|l| l.strip_prefix("data: ")) {
                        events.push(serde_json::from_str(json).unwrap());
                    }
                }
            }
            events
        })
    }
}

fn text(t: &str) -> AgentEvent {
    AgentEvent::AssistantMessage { text: t.into() }
}

fn kinds(events: &[RunEvent]) -> Vec<&'static str> {
    events.iter().map(|e| e.event.kind()).collect()
}

#[tokio::test]
async fn cli_session_events_stream_live_and_are_stored() {
    let (store, auth, tokens) = setup().await;
    let a = backend(store.clone(), auth, &tokens).await;
    let id = a.open().await;

    // Listed as active, by its user.
    let (_, body) = a
        .dashboard_call("GET", "/api/runs", &a.alice, serde_json::json!({}))
        .await;
    let listed: Vec<RunSummary> = serde_json::from_str(&body).unwrap();
    let me = listed.iter().find(|r| r.run_id == id).unwrap();
    assert_eq!(
        (me.source, me.status, me.actor.as_deref()),
        (
            RunSource::Cli,
            RunStatus::Running,
            Some("alice@example.com")
        )
    );

    // A teammate follows along on the dashboard.
    let follower = a.follow(id);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let usage = AgentEvent::Usage(Usage {
        model: "claude-opus-5-5".into(),
        input_tokens: 1200,
        output_tokens: 80,
        cost_micros: 7_000,
        ..Usage::default()
    });
    let batch = [
        AgentEvent::UserMessage {
            text: "what files are here?".into(),
        },
        AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "shell".into(),
            args: serde_json::json!({"command": "ls"}),
        },
        AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "shell".into(),
            output: "x".repeat(MAX_EVENT_OUTPUT + 10),
            is_error: false,
            exit_code: Some(0),
            rewritten: None,
        },
        text("README.md and src/"),
        usage.clone(),
    ];
    let (status, body) = a.upload(&a.alice, id, 0, &batch).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<SessionEventsResponse>(&body).unwrap(),
        SessionEventsResponse {
            accepted: 5,
            next: 5
        }
    );

    // A retry that overlaps what the backend has: only the new tail is added.
    let (_, body) = a
        .upload(
            &a.alice,
            id,
            3,
            &[text("README.md and src/"), usage, text("anything else?")],
        )
        .await;
    assert_eq!(
        serde_json::from_str::<SessionEventsResponse>(&body).unwrap(),
        SessionEventsResponse {
            accepted: 1,
            next: 6
        }
    );

    // The backend's own kinds, other users and the run cancel endpoint are refused.
    let status_event = AgentEvent::Status {
        status: RunStatus::Succeeded,
        error: None,
    };
    assert_eq!(
        a.upload(&a.alice, id, 6, &[status_event]).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        a.upload(&a.bob, id, 6, &[text("hi")]).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        a.dashboard_call(
            "POST",
            &format!("/api/runs/{id}/cancel"),
            &a.alice,
            serde_json::json!({})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    let live = a.detail(id).await;
    assert_eq!(
        kinds(&live.events),
        [
            "status",
            "user_message",
            "tool_call",
            "tool_result",
            "assistant_message",
            "usage",
            "assistant_message"
        ]
    );
    assert_eq!(
        (live.run.input_tokens, live.run.cost_micros),
        (1200, 7_000),
        "live totals from usage events"
    );
    let AgentEvent::ToolResult { output, .. } = &live.events[3].event else {
        panic!()
    };
    assert!(
        output.len() < MAX_EVENT_OUTPUT + 100 && output.ends_with("more bytes not recorded]"),
        "{}",
        output.len()
    );

    let (status, body) = a
        .call(req(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            &a.alice,
            serde_json::json!({"status": "succeeded"}),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The follower saw everything, in order, and its stream ended with the final status.
    let seen = tokio::time::timeout(std::time::Duration::from_secs(5), follower)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        seen.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (0..8).collect::<Vec<_>>()
    );
    assert!(matches!(
        seen.last().unwrap().event,
        AgentEvent::Status {
            status: RunStatus::Succeeded,
            ..
        }
    ));

    // Served from the store now, the same events; usage stays the gateway's (none here).
    let stored = a.detail(id).await;
    assert_eq!(stored.events.len(), 8);
    assert_eq!(stored.events, seen);
    assert_eq!(stored.run.status, RunStatus::Succeeded);
    assert_eq!(
        stored.run.input_tokens, 0,
        "uploaded usage events are not billed twice"
    );
    assert_eq!(
        a.upload(&a.alice, id, 6, &[text("late")]).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn a_restart_keeps_the_session_live_and_its_numbering() {
    let (store, auth, tokens) = setup().await;
    let first = backend(store.clone(), auth.clone(), &tokens).await;
    let id = first.open().await;
    let (status, body) = first
        .upload(&first.alice, id, 0, &[text("one"), text("two")])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Graceful shutdown, as main does it: what was uploaded reaches the store.
    first.runs.suspend_sessions().await;
    store.flush().await.unwrap();
    assert_eq!(store.events(id, None).await.unwrap().len(), 3);
    drop(first);

    // A new process on the same store: the session resumes on its next call.
    let second = backend(store.clone(), auth, &tokens).await;
    assert_eq!(second.llm.resume_open(store.as_ref()).await.unwrap(), 1);
    let (status, body) = second.upload(&second.alice, id, 2, &[text("three")]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let detail = second.detail(id).await;
    assert_eq!(
        detail.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(
        kinds(&detail.events),
        [
            "status",
            "assistant_message",
            "assistant_message",
            "assistant_message"
        ]
    );

    let follower = second.follow(id);
    second
        .call(req(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            &second.alice,
            serde_json::json!({"status": "cancelled"}),
        ))
        .await;
    let seen = tokio::time::timeout(std::time::Duration::from_secs(5), follower)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        seen.len(),
        5,
        "replay from before the restart, then the end: {:?}",
        kinds(&seen)
    );
}
