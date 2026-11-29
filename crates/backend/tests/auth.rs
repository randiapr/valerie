// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Built-in accounts and the CLI's browser login, through the real router.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::post;
use http_body_util::BodyExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use valerie_backend::auth::{AuthStore, LoginLimiter, secret};
use valerie_backend::config::LlmConfig;
use valerie_backend::gateway::Gateway;
use valerie_backend::runner::{Executor, RunManager, RunnerConfig};
use valerie_backend::state::AppState;
use valerie_backend::storage::{self, CatalogConfig, RunStore, StorageConfig};
use valerie_core::{AgentError, AgentSettings, EventSink, RunOutcome};
use valerie_types::{CliTokenResponse, CreateSessionResponse, Me, RunSummary};

const ADMIN: &str = "admin-token";
const ALICE_PW: &str = "alice long password";
const BOB_PW: &str = "bob long password!!";
const PORT: u16 = 50123;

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

async fn upstream() -> String {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            (
                [("content-type", "application/json")],
                r#"{"type":"message","content":[],"usage":{"input_tokens":1,"output_tokens":1}}"#,
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

struct App {
    router: Router,
    auth: Arc<AuthStore>,
    store: Arc<dyn RunStore>,
    _dir: tempfile::TempDir,
}

async fn app(admin: Option<&str>, with_users: bool) -> App {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn RunStore> = storage::open_store(&StorageConfig {
        catalog: CatalogConfig::Memory,
        ..StorageConfig::default()
    })
    .await
    .unwrap();
    let auth = Arc::new(AuthStore::memory().await.unwrap());
    if with_users {
        auth.add_user("alice@example.com", "Alice", ALICE_PW)
            .await
            .unwrap();
        auth.add_user("bob@example.com", "Bob", BOB_PW)
            .await
            .unwrap();
    }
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
    let llm = Arc::new(Gateway::new(
        LlmConfig {
            upstream: upstream().await,
            ..LlmConfig::default()
        },
        Some("org-key".into()),
    ));
    let state = AppState {
        store: store.clone(),
        runs,
        llm,
        auth: auth.clone(),
        login: Arc::new(LoginLimiter::default()),
        memory: Arc::new(valerie_backend::memory::MemoryService::disabled()),
        api_token: admin.map(Arc::from),
    };
    App {
        router: valerie_backend::api::router(state, None),
        auth,
        store,
        _dir: dir,
    }
}

async fn send(app: &Router, r: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let resp = app.clone().oneshot(r).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

fn with_token(method: &str, uri: &str, token: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn sign_in(email: &str, password: &str, state: &str, challenge: &str) -> Request<Body> {
    let form = [
        ("email", email),
        ("password", password),
        ("port", &PORT.to_string()),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={}", encode(v)))
    .collect::<Vec<_>>()
    .join("&");
    Request::post("/auth/cli/authorize")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap()
}

fn exchange(code: &str, verifier: &str) -> Request<Body> {
    Request::post("/auth/cli/token")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"code": code, "code_verifier": verifier, "port": PORT,
                               "label": "test-laptop"})
            .to_string(),
        ))
        .unwrap()
}

/// The code the sign-in redirected to the CLI's loopback with.
fn code_from(location: &str, state: &str) -> String {
    let prefix = format!("http://127.0.0.1:{PORT}/callback?code=");
    let rest = location
        .strip_prefix(&prefix)
        .unwrap_or_else(|| panic!("{location}"));
    let (code, got_state) = rest.split_once("&state=").unwrap();
    assert_eq!(got_state, state);
    code.to_owned()
}

/// The whole browser login, as the CLI and the user's browser do it.
async fn login(app: &Router, email: &str, password: &str) -> String {
    let verifier = secret::random_verifier();
    let challenge = secret::pkce_challenge(&verifier);
    let (status, headers, _) = send(app, sign_in(email, password, "st4te", &challenge)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let code = code_from(headers[header::LOCATION].to_str().unwrap(), "st4te");
    let (status, _, body) = send(app, exchange(&code, &verifier)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let t: CliTokenResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(t.email, email);
    t.token
}

#[tokio::test]
async fn browser_login_issues_a_token_for_the_user() {
    let a = app(Some(ADMIN), true).await;
    let challenge = secret::pkce_challenge(&secret::random_verifier());

    let (status, headers, html) = send(
        &a.router,
        get(&format!(
            "/auth/cli/authorize?port={PORT}&state=st4te&code_challenge={challenge}&code_challenge_method=S256"
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<form method=post action=/auth/cli/authorize>"));
    assert!(
        headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");

    for bad in [
        format!("/auth/cli/authorize?port=80&state=s&code_challenge={challenge}"),
        format!("/auth/cli/authorize?port={PORT}&state=a%20b&code_challenge={challenge}"),
        format!("/auth/cli/authorize?port={PORT}&state=s&code_challenge=short"),
        format!(
            "/auth/cli/authorize?port={PORT}&state=s&code_challenge={challenge}&code_challenge_method=plain"
        ),
    ] {
        assert_eq!(
            send(&a.router, get(&bad)).await.0,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }

    let (status, _, html) = send(
        &a.router,
        sign_in("alice@example.com", "wrong password", "st4te", &challenge),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(html.contains("Wrong email or password."));
    let (status, _, _) = send(
        &a.router,
        sign_in("nobody@example.com", ALICE_PW, "st4te", &challenge),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unknown email looks the same"
    );

    // A wrong verifier spends the code.
    let verifier = secret::random_verifier();
    let challenge = secret::pkce_challenge(&verifier);
    let (_, headers, _) = send(
        &a.router,
        sign_in("Alice@Example.com", ALICE_PW, "st4te", &challenge),
    )
    .await;
    let code = code_from(headers[header::LOCATION].to_str().unwrap(), "st4te");
    assert_eq!(
        send(&a.router, exchange(&code, &secret::random_verifier()))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send(&a.router, exchange(&code, &verifier)).await.0,
        StatusCode::BAD_REQUEST
    );

    let token = login(&a.router, "alice@example.com", ALICE_PW).await;
    let (status, _, body) = send(
        &a.router,
        with_token("GET", "/api/me", &token, serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let me: Me = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (me.email.as_deref(), me.admin),
        (Some("alice@example.com"), false)
    );
    let (_, _, body) = send(
        &a.router,
        with_token("GET", "/api/me", ADMIN, serde_json::json!({})),
    )
    .await;
    assert!(serde_json::from_str::<Me>(&body).unwrap().admin);
    assert_eq!(
        a.auth.list_tokens("alice@example.com").await.unwrap()[0].label,
        "test-laptop"
    );
}

#[tokio::test]
async fn users_only_reach_their_own_sessions() {
    let a = app(Some(ADMIN), true).await;
    let alice = login(&a.router, "alice@example.com", ALICE_PW).await;
    let bob = login(&a.router, "bob@example.com", BOB_PW).await;

    let (status, _, body) = send(&a.router, {
        let mut r = with_token(
            "POST",
            "/api/sessions",
            &alice,
            serde_json::json!({"model": "claude-opus-5-5"}),
        );
        r.headers_mut()
            .insert("x-valerie-actor", "mallory".parse().unwrap());
        r
    })
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let CreateSessionResponse { run_id, .. } = serde_json::from_str(&body).unwrap();

    let call = |key: &str| {
        Request::post(format!("/llm/sessions/{run_id}/anthropic/v1/messages"))
            .header("x-api-key", key)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"model":"claude-opus-5-5","max_tokens":10,"messages":[]}"#,
            ))
            .unwrap()
    };
    assert_eq!(send(&a.router, call(&alice)).await.0, StatusCode::OK);
    assert_eq!(
        send(&a.router, call(&bob)).await.0,
        StatusCode::NOT_FOUND,
        "bob's view"
    );
    assert_eq!(
        send(&a.router, call("vlr_forged")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&a.router, call(ADMIN)).await.0,
        StatusCode::OK,
        "admin may"
    );

    let hb = |t: &str| {
        with_token(
            "POST",
            &format!("/api/sessions/{run_id}/heartbeat"),
            t,
            serde_json::json!({}),
        )
    };
    assert_eq!(send(&a.router, hb(&bob)).await.0, StatusCode::FORBIDDEN);
    assert_eq!(send(&a.router, hb(&alice)).await.0, StatusCode::NO_CONTENT);
    let finish = |t: &str| {
        with_token(
            "POST",
            &format!("/api/sessions/{run_id}/finish"),
            t,
            serde_json::json!({"status": "succeeded"}),
        )
    };
    assert_eq!(send(&a.router, finish(&bob)).await.0, StatusCode::FORBIDDEN);
    assert_eq!(send(&a.router, finish(&alice)).await.0, StatusCode::OK);

    // The session is recorded under the logged-in user, whatever the client claims.
    let record = a.store.run_record(run_id).await.unwrap().unwrap();
    assert_eq!(record.actor.as_deref(), Some("alice@example.com"));
    let (_, _, body) = send(
        &a.router,
        with_token("GET", "/api/runs", &alice, serde_json::json!({})),
    )
    .await;
    let runs: Vec<RunSummary> = serde_json::from_str(&body).unwrap();
    let listed = runs.iter().find(|r| r.run_id == run_id).unwrap();
    assert_eq!(
        listed.actor.as_deref(),
        Some("alice@example.com"),
        "the API shows who ran it"
    );
}

#[tokio::test]
async fn logout_disable_and_lockout() {
    let a = app(Some(ADMIN), true).await;
    let token = login(&a.router, "alice@example.com", ALICE_PW).await;
    let me = |t: &str| with_token("GET", "/api/me", t, serde_json::json!({}));

    let revoke = Request::delete("/auth/cli/token")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&a.router, revoke).await.0, StatusCode::NO_CONTENT);
    assert_eq!(
        send(&a.router, me(&token)).await.0,
        StatusCode::UNAUTHORIZED
    );

    let token = login(&a.router, "alice@example.com", ALICE_PW).await;
    a.auth
        .set_disabled("alice@example.com", true)
        .await
        .unwrap();
    assert_eq!(
        send(&a.router, me(&token)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let challenge = secret::pkce_challenge(&secret::random_verifier());
    assert_eq!(
        send(
            &a.router,
            sign_in("alice@example.com", ALICE_PW, "s", &challenge)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED,
        "disabled accounts can't sign in"
    );

    for _ in 0..5 {
        send(
            &a.router,
            sign_in("bob@example.com", "wrong guess", "s", &challenge),
        )
        .await;
    }
    let (status, _, html) = send(
        &a.router,
        sign_in("bob@example.com", BOB_PW, "s", &challenge),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "locked even with the right password"
    );
    assert!(html.contains("Too many failed sign-ins"));
}

#[tokio::test]
async fn auth_is_off_only_without_an_admin_token_and_accounts() {
    let open = app(None, false).await;
    let (status, _, body) = send(&open.router, get("/api/me")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!serde_json::from_str::<Me>(&body).unwrap().admin);

    // The first account switches auth on, with no restart.
    open.auth
        .add_user("carol@example.com", "Carol", "carol long password")
        .await
        .unwrap();
    assert_eq!(
        send(&open.router, get("/api/me")).await.0,
        StatusCode::UNAUTHORIZED
    );

    let admin_only = app(Some(ADMIN), false).await;
    assert_eq!(
        send(&admin_only.router, get("/api/me")).await.0,
        StatusCode::UNAUTHORIZED
    );
}
