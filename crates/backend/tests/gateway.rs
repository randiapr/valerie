// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The model gateway and CLI sessions, end to end through the real router (compression engine
//! included), against a fake Anthropic upstream.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use http_body_util::BodyExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use valerie_backend::auth::{AuthStore, LoginLimiter};
use valerie_backend::gateway::Gateway;
use valerie_backend::gateway::LlmConfig;
use valerie_backend::runner::{Executor, RunManager, RunnerConfig};
use valerie_backend::state::AppState;
use valerie_backend::storage::{self, CatalogConfig, RunStore, StorageConfig};
use valerie_compression::{Compressor, Policy};
use valerie_core::{AgentError, AgentSettings, EventSink, RunOutcome};
use valerie_types::{
    CSRF_TOKEN_HEADER, CreateSessionResponse, FinishSessionResponse, RetrieveResponse, RunSource,
    RunStatus, RunSummary, UsageSummary,
};

const TOKEN: &str = "valerie-token";
const ORG_KEY: &str = "org-provider-key";

/// Server-side runs are not used here.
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

/// A canned Anthropic stream with usage in `message_start` and `message_delta`.
const STREAM: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":1000,\"cache_read_input_tokens\":2000,\"cache_creation_input_tokens\":0,\"output_tokens\":1}}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":100}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";

#[derive(Default)]
struct Upstream {
    calls: Mutex<Vec<(HeaderMap, String)>>,
    /// When set, every call answers this status and body.
    fail: Mutex<Option<(StatusCode, String)>>,
}

async fn upstream_messages(
    State(up): State<Arc<Upstream>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let streamed = body.contains("\"stream\":true");
    up.calls.lock().unwrap().push((headers, body));
    if let Some((status, body)) = up.fail.lock().unwrap().clone() {
        return (
            status,
            [("content-type", "application/json"), ("retry-after", "7")],
            body,
        )
            .into_response();
    }
    if streamed {
        ([("content-type", "text/event-stream")], STREAM).into_response()
    } else {
        (
            [("content-type", "application/json")],
            r#"{"id":"m","type":"message","content":[],"usage":{"input_tokens":10,"output_tokens":5}}"#,
        )
            .into_response()
    }
}

async fn fake_upstream() -> (String, Arc<Upstream>) {
    let up = Arc::new(Upstream::default());
    let app = Router::new()
        .route("/v1/messages", post(upstream_messages))
        .with_state(up.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), up)
}

async fn app(key: Option<&str>) -> (Router, Arc<Upstream>, tempfile::TempDir) {
    let (upstream, up) = fake_upstream().await;
    let stack = memory_stack().await;
    let (router, _, dir) = backend(&stack, &upstream, key).await;
    (router, up, dir)
}

/// Storage shared by every backend process of a test: the store and the compression engine
/// (one writer per table, as in production).
struct Stack {
    store: Arc<dyn RunStore>,
    compressor: Arc<Compressor>,
}

async fn memory_stack() -> Stack {
    let (storage, store) = storage::open_parts(&StorageConfig {
        catalog: CatalogConfig::Memory,
        ..StorageConfig::default()
    })
    .await
    .unwrap();
    let compressor = Compressor::start(&storage, Policy::default())
        .await
        .unwrap();
    Stack {
        store,
        compressor: Arc::new(compressor),
    }
}

/// One backend process over `stack`: a fresh gateway, so two calls model a restart.
async fn backend(
    stack: &Stack,
    upstream: &str,
    key: Option<&str>,
) -> (Router, Arc<Gateway>, tempfile::TempDir) {
    let store = stack.store.clone();
    let dir = tempfile::tempdir().unwrap();
    let runs = Arc::new(RunManager::new(
        store.clone(),
        Arc::new(NoExecutor),
        RunnerConfig {
            data_dir: dir.path().to_owned(),
            model: "claude-opus-5-5".into(),
            max_turns: 5,
            max_concurrent_runs: 1,
        },
    ));
    let llm = Arc::new(
        Gateway::new(
            LlmConfig {
                upstream: upstream.to_owned(),
                max_tokens_cap: 8_000,
                ..LlmConfig::default()
            },
            key.map(str::to_owned),
        )
        .with_compressor(stack.compressor.clone()),
    );
    let state = AppState {
        store,
        runs,
        llm: llm.clone(),
        auth: Arc::new(AuthStore::memory().await.unwrap()),
        login: Arc::new(LoginLimiter::default()),
        memory: Arc::new(valerie_backend::memory::MemoryService::disabled()),
        api_token: Some(Arc::from(TOKEN)),
    };
    (valerie_backend::api::router(state, None), llm, dir)
}

async fn send(app: &Router, r: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let resp = app.clone().oneshot(r).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

fn api(method: &str, uri: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-valerie-actor", "alice")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn dashboard_get(app: &Router, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let (_, headers, _) = send(app, api("GET", "/api/me", serde_json::json!({}))).await;
    let cookie = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|v| v.to_str().ok()?.split(';').next().map(str::to_owned))
        .expect("missing Set-Cookie");
    let csrf = headers
        .get(CSRF_TOKEN_HEADER)
        .expect("missing x-csrf-token")
        .to_str()
        .unwrap()
        .to_owned();
    let req = Request::get(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::COOKIE, cookie)
        .header(CSRF_TOKEN_HEADER, csrf)
        .body(Body::empty())
        .unwrap();
    send(app, req).await
}

fn messages(session: &str, key: &str, body: serde_json::Value) -> Request<Body> {
    Request::post(format!("/llm/sessions/{session}/anthropic/v1/messages"))
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .header(header::AUTHORIZATION, "Bearer must-not-be-forwarded")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn call(stream: bool) -> serde_json::Value {
    serde_json::json!({
        "model": "claude-opus-5-5", "max_tokens": 1000, "stream": stream,
        "messages": [{"role": "user", "content": "hi"}]
    })
}

async fn open_session(app: &Router) -> String {
    let (status, _, body) = send(
        app,
        api(
            "POST",
            "/api/sessions",
            serde_json::json!({"model": "claude-opus-5-5", "workspace": "proj",
                               "project": "github.com/org/repo"}),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let CreateSessionResponse { run_id, .. } = serde_json::from_slice(&body).unwrap();
    run_id.to_string()
}

#[tokio::test]
async fn session_streams_through_the_gateway_with_the_org_key() {
    let (app, up, _dir) = app(Some(ORG_KEY)).await;
    let id = open_session(&app).await;

    let (status, headers, body) = send(&app, messages(&id, TOKEN, call(true))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/event-stream");
    assert_eq!(
        String::from_utf8(body).unwrap(),
        STREAM,
        "stream relayed unchanged"
    );

    {
        let calls = up.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (h, body) = &calls[0];
        assert_eq!(h["x-api-key"], ORG_KEY, "upstream gets the org key");
        assert!(
            h.get(header::AUTHORIZATION).is_none(),
            "client auth is not forwarded"
        );
        assert!(
            !format!("{h:?}").contains(TOKEN),
            "the valerie token never leaves"
        );
        assert!(
            !h.keys().any(|k| k.as_str().starts_with("x-rtk")),
            "no rtk-proxy headers: {h:?}"
        );
        assert_eq!(h["anthropic-version"], "2023-06-01");
        assert_eq!(
            body,
            &call(true).to_string(),
            "nothing to compress: the canonical body goes up byte for byte"
        );
    }

    let (status, _, body) = send(
        &app,
        api(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            serde_json::json!({"status": "succeeded"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let finished: FinishSessionResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(finished.rtk, None, "nothing was compressed");

    // The call's usage is on the session: 1000 uncached + 2000 cache-read in, 100 out.
    let (_, _, body) = dashboard_get(&app, "/api/usage?days=1").await;
    let usage: UsageSummary = serde_json::from_slice(&body).unwrap();
    let opus = (1000 * 4) + (2000 / 5) + (100 * 20);
    assert_eq!(usage.total_cost_micros, opus);

    let (_, _, body) = dashboard_get(&app, "/api/runs").await;
    let runs: Vec<RunSummary> = serde_json::from_slice(&body).unwrap();
    let run = runs
        .iter()
        .find(|r| r.run_id.to_string() == id)
        .expect("session listed");
    assert_eq!(
        (run.source, run.status),
        (RunSource::Cli, RunStatus::Succeeded)
    );
    assert_eq!(run.repo.as_deref(), Some("github.com/org/repo"));
    assert_eq!(run.input_tokens, 3000);

    // A finished session takes no more calls, and can't be finished twice.
    let (status, _, _) = send(&app, messages(&id, TOKEN, call(true))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let finish = || {
        api(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            serde_json::json!({"status": "succeeded"}),
        )
    };
    assert_eq!(send(&app, finish()).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn non_streamed_calls_record_usage() {
    let (app, _up, _dir) = app(Some(ORG_KEY)).await;
    let id = open_session(&app).await;
    let (status, _, _) = send(&app, messages(&id, TOKEN, call(false))).await;
    assert_eq!(status, StatusCode::OK);
    send(
        &app,
        api(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            serde_json::json!({"status": "succeeded"}),
        ),
    )
    .await;
    let (_, _, body) = dashboard_get(&app, "/api/usage?days=1").await;
    let usage: UsageSummary = serde_json::from_slice(&body).unwrap();
    assert_eq!(usage.total_cost_micros, 10 * 4 + 5 * 20);
}

#[tokio::test]
async fn gateway_refuses_bad_calls_without_reaching_upstream() {
    let (app, up, _dir) = app(Some(ORG_KEY)).await;
    let id = open_session(&app).await;

    let cases = [
        (
            messages(&id, "wrong", call(true)),
            StatusCode::UNAUTHORIZED,
            "authentication_error",
        ),
        (
            messages("0190a2f0-0000-7000-8000-000000000000", TOKEN, call(true)),
            StatusCode::NOT_FOUND,
            "not_found_error",
        ),
        (
            messages(
                &id,
                TOKEN,
                serde_json::json!({"model": "gpt-5.5", "max_tokens": 10}),
            ),
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
        ),
        (
            messages(
                &id,
                TOKEN,
                serde_json::json!({"model": "claude-opus-5-5", "max_tokens": 9_000}),
            ),
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
        ),
    ];
    for (req, want, kind) in cases {
        let (status, _, body) = send(&app, req).await;
        assert_eq!(status, want, "{}", String::from_utf8_lossy(&body));
        let err: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(err["type"], "error");
        assert_eq!(err["error"]["type"], kind);
    }
    assert!(up.calls.lock().unwrap().is_empty());

    // Sessions must use an allowed model and finish with a terminal status.
    let (status, _, _) = send(
        &app,
        api(
            "POST",
            "/api/sessions",
            serde_json::json!({"model": "gpt-5.5"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send(
        &app,
        api(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            serde_json::json!({"status": "running"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn upstream_errors_are_relayed_for_client_retries() {
    let (app, up, _dir) = app(Some(ORG_KEY)).await;
    let id = open_session(&app).await;
    let overloaded =
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
    *up.fail.lock().unwrap() = Some((StatusCode::TOO_MANY_REQUESTS, overloaded.into()));
    let (status, headers, body) = send(&app, messages(&id, TOKEN, call(true))).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers["retry-after"], "7");
    assert_eq!(String::from_utf8(body).unwrap(), overloaded);
}

#[tokio::test]
async fn without_a_provider_key_sessions_are_refused_up_front() {
    let (app, up, _dir) = app(None).await;
    let (status, _, body) = send(
        &app,
        api(
            "POST",
            "/api/sessions",
            serde_json::json!({"model": "claude-opus-5-5"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        String::from_utf8_lossy(&body).contains("no anthropic key"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert!(up.calls.lock().unwrap().is_empty());
}

/// Shell output past the compression floor: a coloured build log, as a failing build prints it.
fn noisy_build_log() -> String {
    let mut lines: Vec<String> = (0..600)
        .map(|i| format!("\u{1b}[32m   Compiling\u{1b}[0m crate_{i} v0.1.{i}   "))
        .collect();
    lines[300] = "error[E0425]: cannot find value `x` in this scope".into();
    lines.join("\n")
}

/// A call whose history holds the same large output from `shell` (t1) and `Read` (t2).
fn tool_call_body(stream: bool) -> serde_json::Value {
    let noisy = noisy_build_log();
    serde_json::json!({
        "model": "claude-opus-5-5", "max_tokens": 100, "stream": stream,
        "tools": [
            {"name": "shell", "description": "run", "input_schema": {"type": "object"}},
            {"name": "Read", "description": "read", "input_schema": {"type": "object"}},
            {"name": "retrieve", "description": "get", "input_schema": {"type": "object"}}
        ],
        "messages": [
            {"role": "user", "content": "build it"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "shell", "input": {"command": "cargo build"}},
                {"type": "tool_use", "id": "t2", "name": "Read", "input": {"path": "build.log"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": noisy}]},
                {"type": "tool_result", "tool_use_id": "t2", "content": [{"type": "text", "text": noisy}]}
            ]}
        ]
    })
}

fn forwarded_result(body: &str, id: &str) -> String {
    let forwarded: serde_json::Value = serde_json::from_str(body).unwrap();
    let blocks = forwarded["messages"][2]["content"].as_array().unwrap();
    let block = blocks.iter().find(|b| b["tool_use_id"] == id).unwrap();
    block["content"][0]["text"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn compression_shortens_shell_output_but_never_read_results() {
    let (app, up, _dir) = app(Some(ORG_KEY)).await;
    let id = open_session(&app).await;
    let noisy = noisy_build_log();

    let (status, _, reply) = send(&app, messages(&id, TOKEN, tool_call_body(false))).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&reply)
    );
    // The next call carries the same history; it must render it identically.
    let (status, _, _) = send(&app, messages(&id, TOKEN, tool_call_body(true))).await;
    assert_eq!(status, StatusCode::OK);

    let (first, second) = {
        let calls = up.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        (calls[0].1.clone(), calls[1].1.clone())
    };
    let shell = forwarded_result(&first, "t1");
    assert!(
        shell.contains("Call retrieve with hash \""),
        "shortened: {shell}"
    );
    assert!(shell.contains("error[E0425]"), "errors survive the cut");
    assert!(!shell.contains('\u{1b}'), "normalized");
    assert!(
        shell.len() * 4 < noisy.len(),
        "{} vs {}",
        shell.len(),
        noisy.len()
    );
    assert_eq!(
        forwarded_result(&first, "t2"),
        noisy,
        "a Read result is byte for byte"
    );
    let messages_of =
        |b: &str| serde_json::from_str::<serde_json::Value>(b).unwrap()["messages"].to_string();
    assert_eq!(
        messages_of(&first),
        messages_of(&second),
        "cache-stable history"
    );

    // The agent's `retrieve` tool gets the original back, from this session only.
    let start = shell.find("hash \"").unwrap() + "hash \"".len();
    let hash = &shell[start..start + 16];
    let retrieve = |session: &str, hash: &str, query: Option<&str>| {
        api(
            "POST",
            &format!("/api/sessions/{session}/retrieve"),
            serde_json::json!({"hash": hash, "query": query}),
        )
    };
    let (status, _, body) = send(&app, retrieve(&id, hash, None)).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let full: RetrieveResponse = serde_json::from_slice(&body).unwrap();
    assert!(full.text.contains("crate_599 v0.1.599") && !full.text.contains('\u{1b}'));
    assert_eq!(full.text.lines().count(), 600);
    let (_, _, body) = send(&app, retrieve(&id, hash, Some("E0425"))).await;
    let narrowed: RetrieveResponse = serde_json::from_slice(&body).unwrap();
    assert!(narrowed.text.contains("cannot find value") && narrowed.text.lines().count() < 10);
    assert_eq!(
        send(&app, retrieve(&id, "0000000000000000", None)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&app, retrieve(&id, "../../x", None)).await.0,
        StatusCode::BAD_REQUEST
    );
    let other = open_session(&app).await;
    assert_eq!(
        send(&app, retrieve(&other, hash, None)).await.0,
        StatusCode::NOT_FOUND
    );

    let (status, _, body) = send(
        &app,
        api(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            serde_json::json!({"status": "succeeded"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let finished: FinishSessionResponse = serde_json::from_slice(&body).unwrap();
    let rtk = finished.rtk.expect("savings at finish");
    assert_eq!(rtk.commands, 2, "both calls saved");
    assert!(
        rtk.saved_tokens > 0 && rtk.output_tokens + rtk.saved_tokens == rtk.input_tokens,
        "{rtk:?}"
    );

    let (_, _, body) = dashboard_get(&app, "/api/usage?days=1").await;
    let usage: UsageSummary = serde_json::from_slice(&body).unwrap();
    assert_eq!(usage.rtk_saved_tokens, rtk.saved_tokens);
    assert_eq!(usage.rtk_commands, 2);
}

fn heartbeat(id: &str) -> Request<Body> {
    api(
        "POST",
        &format!("/api/sessions/{id}/heartbeat"),
        serde_json::json!({}),
    )
}

#[tokio::test]
async fn abandoned_sessions_are_closed() {
    let (upstream, _up) = fake_upstream().await;
    let stack = memory_stack().await;
    let store = stack.store.clone();
    let (app, llm, _dir) = backend(&stack, &upstream, Some(ORG_KEY)).await;
    let id = open_session(&app).await;
    assert_eq!(send(&app, heartbeat(&id)).await.0, StatusCode::NO_CONTENT);

    // A live session is not reaped within the timeout.
    assert_eq!(
        llm.reap_idle(std::time::Duration::from_secs(600), store.as_ref())
            .await,
        0
    );
    // Its CLI went away: nothing heard for longer than the timeout.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(
        llm.reap_idle(std::time::Duration::from_millis(10), store.as_ref())
            .await,
        1
    );

    assert_eq!(send(&app, heartbeat(&id)).await.0, StatusCode::CONFLICT);
    assert_eq!(
        send(&app, messages(&id, TOKEN, call(true))).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, _, body) = dashboard_get(&app, "/api/runs").await;
    let runs: Vec<RunSummary> = serde_json::from_slice(&body).unwrap();
    let run = runs.iter().find(|r| r.run_id.to_string() == id).unwrap();
    assert_eq!(run.status, RunStatus::Failed);
    assert!(
        run.error
            .as_deref()
            .is_some_and(|e| e.starts_with("abandoned")),
        "{:?}",
        run.error
    );
}

#[tokio::test]
async fn sessions_survive_a_backend_restart() {
    let (upstream, up) = fake_upstream().await;
    let stack = memory_stack().await;
    let store = stack.store.clone();
    let (before, _, _d1) = backend(&stack, &upstream, Some(ORG_KEY)).await;
    let id = open_session(&before).await;
    let other = open_session(&before).await;
    // A call compression saves on, before the restart.
    let (status, _, _) = send(&before, messages(&id, TOKEN, tool_call_body(false))).await;
    assert_eq!(status, StatusCode::OK);
    // A graceful shutdown commits what was written.
    store.flush().await.unwrap();

    // A new process over the same storage resumes the open sessions at startup...
    let (after, llm, _d2) = backend(&stack, &upstream, Some(ORG_KEY)).await;
    assert_eq!(llm.resume_open(store.as_ref()).await.unwrap(), 2);
    let (status, _, _) = send(&after, messages(&id, TOKEN, call(true))).await;
    assert_eq!(status, StatusCode::OK, "resumed for model calls");
    assert_eq!(up.calls.lock().unwrap().len(), 2);

    // ...and a third, which skipped resume_open, still resumes a session on first use.
    let (lazy, _, _d3) = backend(&stack, &upstream, Some(ORG_KEY)).await;
    assert_eq!(
        send(&lazy, heartbeat(&other)).await.0,
        StatusCode::NO_CONTENT
    );
    let finish = |id: &str| {
        api(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            serde_json::json!({"status": "succeeded"}),
        )
    };
    assert_eq!(send(&lazy, finish(&other)).await.0, StatusCode::OK);
    // A finished session is not resumed.
    let (fresh, _, _d4) = backend(&stack, &upstream, Some(ORG_KEY)).await;
    assert_eq!(
        send(&fresh, heartbeat(&other)).await.0,
        StatusCode::CONFLICT
    );
    // The session's savings from before the restarts are still counted at the end.
    let (status, _, body) = send(&fresh, finish(&id)).await;
    assert_eq!(status, StatusCode::OK);
    let finished: FinishSessionResponse = serde_json::from_slice(&body).unwrap();
    let rtk = finished.rtk.expect("savings seeded from the store");
    assert_eq!(rtk.commands, 1);
    assert!(rtk.saved_tokens > 0);
}
