// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The model gateway for `gemini-*` sessions (compression engine included), against a fake
//! Gemini API.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, RawQuery, State};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use http_body_util::BodyExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use valerie_backend::auth::{AuthStore, LoginLimiter};
use valerie_backend::gateway::Gateway;
use valerie_backend::gateway::LlmConfig;
use valerie_backend::memory::MemoryService;
use valerie_backend::runner::{Executor, RunManager, RunnerConfig};
use valerie_backend::state::AppState;
use valerie_backend::storage::{self, CatalogConfig, RunStore, StorageConfig};
use valerie_compression::{Compressor, Policy};
use valerie_core::{AgentError, AgentSettings, EventSink, RunOutcome};
use valerie_types::{
    CSRF_TOKEN_HEADER, CreateSessionResponse, FinishSessionResponse, LlmStatus, RetrieveResponse,
    RunDetail,
};

const TOKEN: &str = "admin-token";
const GOOGLE_KEY: &str = "org-google-key";
const MODEL: &str = "gemini-3.8-flash";

/// Two chunks, CRLF-separated as Gemini sends them; the last carries the final usage.
const STREAM: &str = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hel\"}]}}],\"usageMetadata\":{\"promptTokenCount\":1000,\"candidatesTokenCount\":1}}\r\n\r\n\
data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"lo\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":1000,\"cachedContentTokenCount\":600,\"candidatesTokenCount\":20,\"thoughtsTokenCount\":80}}\r\n\r\n";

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

#[derive(Default)]
struct Upstream {
    /// `call?query`, headers, body.
    calls: Mutex<Vec<(String, HeaderMap, String)>>,
    fail: Mutex<Option<StatusCode>>,
}

async fn generate(
    State(up): State<Arc<Upstream>>,
    UrlPath(call): UrlPath<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: String,
) -> Response {
    let target = format!("{call}?{}", query.unwrap_or_default());
    up.calls.lock().unwrap().push((target, headers, body));
    if let Some(status) = *up.fail.lock().unwrap() {
        let body = r#"{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}"#;
        return (
            status,
            [("content-type", "application/json"), ("retry-after", "9")],
            body,
        )
            .into_response();
    }
    if call.ends_with(":streamGenerateContent") {
        ([("content-type", "text/event-stream")], STREAM).into_response()
    } else {
        (
            [("content-type", "application/json")],
            r#"{"candidates":[],"usageMetadata":{"promptTokenCount":50,"candidatesTokenCount":5}}"#,
        )
            .into_response()
    }
}

struct App {
    router: Router,
    up: Arc<Upstream>,
    store: Arc<dyn RunStore>,
    _dir: tempfile::TempDir,
}

async fn app(google_key: Option<&str>) -> App {
    let up = Arc::new(Upstream::default());
    let fake = Router::new()
        .route("/v1beta/models/{call}", post(generate))
        .with_state(up.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let (storage, store) = storage::open_parts(&StorageConfig {
        catalog: CatalogConfig::Memory,
        ..StorageConfig::default()
    })
    .await
    .unwrap();
    let store: Arc<dyn RunStore> = store;
    let compressor = Arc::new(
        Compressor::start(&storage, Policy::default())
            .await
            .unwrap(),
    );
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
    let llm = Gateway::new(
        LlmConfig {
            google_upstream: format!("http://{addr}"),
            // Nothing listens there; keeps /api/llm/status off the real API.
            upstream: "http://127.0.0.1:9".into(),
            max_tokens_cap: 8_000,
            ..LlmConfig::default()
        },
        Some("org-anthropic-key".into()),
    )
    .with_google_key(google_key.map(str::to_owned))
    .with_live(runs.clone())
    .with_compressor(compressor);
    let state = AppState {
        store: store.clone(),
        runs,
        llm: Arc::new(llm),
        auth: Arc::new(AuthStore::memory().await.unwrap()),
        login: Arc::new(LoginLimiter::default()),
        memory: Arc::new(MemoryService::disabled()),
        api_token: Some(Arc::from(TOKEN)),
    };
    App {
        router: valerie_backend::api::router(state, None),
        up,
        store,
        _dir: dir,
    }
}

impl App {
    async fn send(&self, r: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let resp = self.router.clone().oneshot(r).await.unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    async fn api(&self, method: &str, uri: &str, body: serde_json::Value) -> (StatusCode, String) {
        let r = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (status, _, body) = self.send(r).await;
        (status, body)
    }

    async fn dashboard_get(&self, uri: &str) -> (StatusCode, String) {
        let me = Request::get("/api/me")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let (_, headers, _) = self.send(me).await;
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
        let r = Request::get(uri)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::COOKIE, cookie)
            .header(CSRF_TOKEN_HEADER, csrf)
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = self.send(r).await;
        (status, body)
    }

    async fn open(&self, model: &str) -> (StatusCode, String) {
        self.api("POST", "/api/sessions", serde_json::json!({"model": model}))
            .await
    }

    async fn gemini(
        &self,
        session: &str,
        key: &str,
        call: &str,
        body: serde_json::Value,
    ) -> (StatusCode, HeaderMap, String) {
        let suffix = if call.ends_with(":streamGenerateContent") {
            "?alt=sse"
        } else {
            ""
        };
        let r = Request::post(format!(
            "/llm/sessions/{session}/google/v1beta/models/{call}{suffix}"
        ))
        .header("x-goog-api-key", key)
        .header(header::AUTHORIZATION, "Bearer must-not-be-forwarded")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
        self.send(r).await
    }
}

fn request(max_output: u64) -> serde_json::Value {
    serde_json::json!({
        "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
        "generationConfig": {"maxOutputTokens": max_output}
    })
}

#[tokio::test]
async fn gemini_calls_go_through_with_the_org_key_and_are_billed() {
    let a = app(Some(GOOGLE_KEY)).await;
    let (status, body) = a.open(MODEL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_str::<CreateSessionResponse>(&body)
        .unwrap()
        .run_id
        .to_string();

    let (status, headers, body) = a
        .gemini(
            &id,
            TOKEN,
            &format!("{MODEL}:streamGenerateContent"),
            request(4_000),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers[header::CONTENT_TYPE], "text/event-stream");
    assert_eq!(body, STREAM, "relayed byte for byte");
    let (status, _, _) = a
        .gemini(
            &id,
            TOKEN,
            &format!("{MODEL}:generateContent"),
            request(4_000),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    {
        let calls = a.up.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let (target, headers, sent) = &calls[0];
        assert_eq!(target, &format!("{MODEL}:streamGenerateContent?alt=sse"));
        assert_eq!(
            headers["x-goog-api-key"], GOOGLE_KEY,
            "the org key, not the caller's"
        );
        assert!(headers.get(header::AUTHORIZATION).is_none());
        assert_eq!(sent, &request(4_000).to_string());
        assert_eq!(calls[1].0, format!("{MODEL}:generateContent?"));
    }

    let (status, body) = a
        .api(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            serde_json::json!({"status": "succeeded"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    a.store.flush().await.unwrap();
    let (_, body) = a.dashboard_get(&format!("/api/runs/{id}")).await;
    let run = serde_json::from_str::<RunDetail>(&body).unwrap().run;
    // Streamed: 1000 in (600 cached), 20 + 80 thinking out. One-shot: 50 in, 5 out.
    assert_eq!((run.input_tokens, run.output_tokens), (1_050, 105));
    let streamed: f64 = 400.0 * 0.75 + 600.0 * 0.075 + 100.0 * 3.75;
    let one_shot: f64 = 50.0 * 0.75 + 5.0 * 3.75;
    assert_eq!(
        run.cost_micros,
        streamed.round() as i64 + one_shot.round() as i64
    );

    let (_, body) = a.api("GET", "/api/llm/status", serde_json::json!({})).await;
    let s: LlmStatus = serde_json::from_str(&body).unwrap();
    assert_eq!(s.providers, ["anthropic", "google"]);
    assert!(s.compressed);
}

#[tokio::test]
async fn gemini_function_responses_are_compressed() {
    let a = app(Some(GOOGLE_KEY)).await;
    let (_, body) = a.open(MODEL).await;
    let id = serde_json::from_str::<CreateSessionResponse>(&body)
        .unwrap()
        .run_id
        .to_string();
    let log: String = (0..600)
        .map(|i| format!("\u{1b}[2m{i:04}\u{1b}[0m test case_{i} ... ok\n"))
        .collect();
    let call = serde_json::json!({
        "contents": [
            {"role": "user", "parts": [{"text": "run the tests"}]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "shell", "args": {"command": "cargo test"}}, "thoughtSignature": "c2ln"},
                {"functionCall": {"name": "Read", "args": {"path": "out.txt"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "shell", "response": {"result": log}}},
                {"functionResponse": {"name": "Read", "response": {"result": log}}}
            ]}
        ],
        "generationConfig": {"maxOutputTokens": 1000}
    });
    let (status, _, body) = a
        .gemini(&id, TOKEN, &format!("{MODEL}:streamGenerateContent"), call)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let sent: serde_json::Value = {
        let calls = a.up.calls.lock().unwrap();
        serde_json::from_str(&calls[0].2).unwrap()
    };
    let parts = &sent["contents"][2]["parts"];
    let shell = parts[0]["functionResponse"]["response"]["result"]
        .as_str()
        .unwrap();
    assert!(shell.contains("Call retrieve with hash \""), "{shell}");
    assert!(shell.len() * 4 < log.len());
    assert_eq!(
        parts[1]["functionResponse"]["response"]["result"],
        log.as_str()
    );
    assert_eq!(sent["contents"][1]["parts"][0]["thoughtSignature"], "c2ln");

    let start = shell.find("hash \"").unwrap() + "hash \"".len();
    let (status, body) = a
        .api(
            "POST",
            &format!("/api/sessions/{id}/retrieve"),
            serde_json::json!({"hash": &shell[start..start + 16]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let full: RetrieveResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(full.text.lines().count(), 600);

    let (_, body) = a
        .api(
            "POST",
            &format!("/api/sessions/{id}/finish"),
            serde_json::json!({"status": "succeeded"}),
        )
        .await;
    let finished: FinishSessionResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(finished.rtk.expect("saved").commands, 1);
}

#[tokio::test]
async fn gemini_calls_are_checked() {
    let a = app(Some(GOOGLE_KEY)).await;
    let (_, body) = a.open(MODEL).await;
    let id = serde_json::from_str::<CreateSessionResponse>(&body)
        .unwrap()
        .run_id
        .to_string();
    let stream = format!("{MODEL}:streamGenerateContent");

    let (status, _, body) = a.gemini(&id, "wrong", &stream, request(100)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        body.contains("\"UNAUTHENTICATED\""),
        "Google's error shape: {body}"
    );
    assert_eq!(
        a.gemini(&id, TOKEN, &stream, request(9_000)).await.0,
        StatusCode::BAD_REQUEST,
        "over the cap"
    );
    assert_eq!(
        a.gemini(&id, TOKEN, "gemma-3:generateContent", request(100))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        a.gemini(&id, TOKEN, "claude-opus-5-5:generateContent", request(100))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        a.gemini(&id, TOKEN, &format!("{MODEL}:countTokens"), request(100))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        a.gemini(&unknown_session(), TOKEN, &stream, request(100))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert!(
        a.up.calls.lock().unwrap().is_empty(),
        "nothing refused reached Google"
    );

    *a.up.fail.lock().unwrap() = Some(StatusCode::TOO_MANY_REQUESTS);
    let (status, headers, body) = a.gemini(&id, TOKEN, &stream, request(100)).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "relayed so the client retries"
    );
    assert_eq!(headers["retry-after"], "9");
    assert!(body.contains("RESOURCE_EXHAUSTED"));

    // Without a Gemini key, a gemini session is refused up front, and calls get 503.
    let b = app(None).await;
    let (status, body) = b.open(MODEL).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("no google key"), "{body}");
    let (_, body) = b.open("claude-opus-5-5").await;
    let claude = serde_json::from_str::<CreateSessionResponse>(&body)
        .unwrap()
        .run_id
        .to_string();
    assert_eq!(
        b.gemini(&claude, TOKEN, &stream, request(100)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        b.open("gpt-6").await.0,
        StatusCode::BAD_REQUEST,
        "not an allowed model"
    );
}

/// A run id no session has.
fn unknown_session() -> String {
    valerie_types::RunId::new().to_string()
}
