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
use valerie_backend::gateway::Gateway;
use valerie_backend::gateway::LlmConfig;
use valerie_backend::runner::{Executor, RunManager, RunnerConfig};
use valerie_backend::state::AppState;
use valerie_backend::storage::{self, CatalogConfig, RunStore, StorageConfig};
use valerie_core::{AgentError, AgentSettings, EventSink, RunOutcome};
use valerie_types::{
    AuthSetupStatus, CSRF_TOKEN_HEADER, CliTokenResponse, CreateRunResponse, CreateSessionResponse,
    DashboardLoginResponse, Me, Permission, RevokeTokensResponse, Role, RunSummary, UserProfile,
    UserSummary,
};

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
    // Direct non-dashboard GET /api/runs (Bearer only, no dashboard session) is rejected.
    assert_eq!(
        send(
            &a.router,
            with_token("GET", "/api/runs", &alice, serde_json::json!({})),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // Through a dashboard session (bootstrapped via /api/me), /api/runs succeeds.
    let (_, me_headers, _) = send(
        &a.router,
        with_token("GET", "/api/me", &alice, serde_json::json!({})),
    )
    .await;
    let alice_cookie = cookie_pair(&me_headers);
    let alice_csrf = me_headers
        .get(CSRF_TOKEN_HEADER)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let (_, _, body) = send(
        &a.router,
        Request::get("/api/runs")
            .header(header::AUTHORIZATION, format!("Bearer {alice}"))
            .header(header::COOKIE, &alice_cookie)
            .header(CSRF_TOKEN_HEADER, &alice_csrf)
            .body(Body::empty())
            .unwrap(),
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
    let (status, headers, body) = send(&open.router, get("/api/me")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!serde_json::from_str::<Me>(&body).unwrap().admin);
    assert!(
        headers.get(CSRF_TOKEN_HEADER).is_none(),
        "anonymous /api/me must not establish a dashboard CSRF session"
    );
    assert_eq!(
        send(&open.router, get("/api/runs")).await.0,
        StatusCode::FORBIDDEN,
        "anonymous callers cannot access dashboard /api/runs"
    );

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

fn cookie_pair(headers: &HeaderMap) -> String {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|v| v.to_str().ok()?.split(';').next().map(str::to_owned))
        .expect("expected Set-Cookie header")
}

async fn dashboard_login(
    router: &Router,
    email: &str,
    password: &str,
) -> (String, String, String, DashboardLoginResponse) {
    let req = Request::post("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"email": email, "password": password}).to_string(),
        ))
        .unwrap();
    let (status, headers, body) = send(router, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let cookie = cookie_pair(&headers);
    let csrf = headers
        .get(CSRF_TOKEN_HEADER)
        .expect("missing x-csrf-token response header")
        .to_str()
        .unwrap()
        .to_owned();
    let parsed: DashboardLoginResponse = serde_json::from_str(&body).unwrap();
    let from_header = UserProfile::from_header_json(&csrf).unwrap();
    assert_eq!(from_header, parsed.profile);
    (parsed.token.clone(), cookie, csrf, parsed)
}

#[tokio::test]
async fn dashboard_login_tower_sessions_csrf_and_logout() {
    let a = app(Some(ADMIN), true).await;

    // Wrong password -> 401.
    let bad = Request::post("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({"email": "alice@example.com", "password": "wrong password"})
                .to_string(),
        ))
        .unwrap();
    assert_eq!(send(&a.router, bad).await.0, StatusCode::UNAUTHORIZED);

    // Valid dashboard login -> issues vlr_ token, session cookie, and x-csrf-token JSON profile.
    let (token, cookie, csrf, resp) =
        dashboard_login(&a.router, "alice@example.com", ALICE_PW).await;
    assert_eq!(resp.profile.role, Role::Member);
    assert_eq!(
        resp.profile.permissions,
        vec![Permission::RunsRead, Permission::RunsCreate]
    );
    assert!(cookie.starts_with("valerie.sid="));

    // Direct non-dashboard access (valid Bearer token, no session cookie / x-csrf-token) -> 403.
    let direct_get = Request::get("/api/runs")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&a.router, direct_get).await.0, StatusCode::FORBIDDEN);

    // Browser address-bar navigation (has session cookie, no x-csrf-token header) -> 403.
    let cookie_only_get = Request::get("/api/runs")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&a.router, cookie_only_get).await.0,
        StatusCode::FORBIDDEN
    );

    // Mutating request with session cookie WITHOUT x-csrf-token -> 403 (CSRF defense).
    let missing_csrf = Request::post("/api/runs")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::COOKIE, &cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"prompt":"hello"}"#))
        .unwrap();
    assert_eq!(send(&a.router, missing_csrf).await.0, StatusCode::FORBIDDEN);

    // Mutating request with tampered x-csrf-token (role escalation) -> 403.
    let escalated = UserProfile::for_role(
        Some("alice@example.com".into()),
        Some("Alice".into()),
        Role::Admin,
    )
    .to_header_json();
    let tampered = Request::post("/api/runs")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::COOKIE, &cookie)
        .header(CSRF_TOKEN_HEADER, escalated)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"prompt":"hello"}"#))
        .unwrap();
    assert_eq!(send(&a.router, tampered).await.0, StatusCode::FORBIDDEN);

    // Malformed x-csrf-token -> 403.
    let malformed = Request::get("/api/runs")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::COOKIE, &cookie)
        .header(CSRF_TOKEN_HEADER, "not-json")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&a.router, malformed).await.0, StatusCode::FORBIDDEN);

    // Matching session cookie + x-csrf-token succeeds.
    let ok_create = Request::post("/api/runs")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::COOKIE, &cookie)
        .header(CSRF_TOKEN_HEADER, &csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"prompt":"hello"}"#))
        .unwrap();
    assert_eq!(send(&a.router, ok_create).await.0, StatusCode::CREATED);

    // Logout flushes session and revokes the vlr_ token.
    let logout = Request::post("/api/auth/logout")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::COOKIE, &cookie)
        .header(CSRF_TOKEN_HEADER, &csrf)
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&a.router, logout).await.0, StatusCode::NO_CONTENT);
    assert_eq!(
        send(
            &a.router,
            with_token("GET", "/api/me", &token, serde_json::json!({}))
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn rbac_enforces_admin_head_lead_member_hierarchy() {
    let a = app(Some(ADMIN), false).await;
    let pw = "hierarchy long password";
    for (email, name, role) in [
        ("member@example.com", "M", Role::Member),
        ("other@example.com", "O", Role::Member),
        ("lead@example.com", "L", Role::Lead),
        ("head@example.com", "H", Role::Head),
        ("admin@example.com", "A", Role::Admin),
    ] {
        a.auth
            .add_user_with_role(email, name, pw, role)
            .await
            .unwrap();
    }

    let (member_tok, member_cookie, member_csrf, _) =
        dashboard_login(&a.router, "member@example.com", pw).await;
    let (other_tok, other_cookie, other_csrf, _) =
        dashboard_login(&a.router, "other@example.com", pw).await;
    let (lead_tok, lead_cookie, lead_csrf, _) =
        dashboard_login(&a.router, "lead@example.com", pw).await;
    let (head_tok, head_cookie, head_csrf, _) =
        dashboard_login(&a.router, "head@example.com", pw).await;
    let (admin_tok, admin_cookie, admin_csrf, _) =
        dashboard_login(&a.router, "admin@example.com", pw).await;

    // GET /api/me returns x-csrf-token matching each role (including shared admin token).
    let (status, headers, body) = send(
        &a.router,
        with_token("GET", "/api/me", ADMIN, serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let admin_me: Me = serde_json::from_str(&body).unwrap();
    assert!(admin_me.admin);
    assert_eq!(admin_me.role, Role::Admin);
    let me_csrf =
        UserProfile::from_header_json(headers.get(CSRF_TOKEN_HEADER).unwrap().to_str().unwrap())
            .unwrap();
    assert_eq!(me_csrf.role, Role::Admin);
    assert!(me_csrf.has_permission(Permission::UsersManage));

    // Member creates a run -> recorded under member@example.com.
    let create = Request::post("/api/runs")
        .header(header::AUTHORIZATION, format!("Bearer {member_tok}"))
        .header(header::COOKIE, &member_cookie)
        .header(CSRF_TOKEN_HEADER, &member_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"prompt":"member task"}"#))
        .unwrap();
    let (status, _, body) = send(&a.router, create).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let CreateRunResponse { run_id } = serde_json::from_str(&body).unwrap();

    // Another member cannot cancel member's run -> 403.
    let other_cancel = Request::post(format!("/api/runs/{run_id}/cancel"))
        .header(header::AUTHORIZATION, format!("Bearer {other_tok}"))
        .header(header::COOKIE, &other_cookie)
        .header(CSRF_TOKEN_HEADER, &other_csrf)
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&a.router, other_cancel).await.0, StatusCode::FORBIDDEN);

    // Lead CAN attempt cancel of member's run (reaches cancel handler: 202 or 409, never 403).
    let lead_cancel = Request::post(format!("/api/runs/{run_id}/cancel"))
        .header(header::AUTHORIZATION, format!("Bearer {lead_tok}"))
        .header(header::COOKIE, &lead_cookie)
        .header(CSRF_TOKEN_HEADER, &lead_csrf)
        .body(Body::empty())
        .unwrap();
    let lead_cancel_status = send(&a.router, lead_cancel).await.0;
    assert!(
        matches!(
            lead_cancel_status,
            StatusCode::ACCEPTED | StatusCode::CONFLICT
        ),
        "expected lead to pass RBAC on cancel, got {lead_cancel_status}"
    );

    // Usage analytics: denied to member & lead (403), allowed to head & admin (200).
    for (tok, cookie, csrf, expected) in [
        (
            &member_tok,
            &member_cookie,
            &member_csrf,
            StatusCode::FORBIDDEN,
        ),
        (&lead_tok, &lead_cookie, &lead_csrf, StatusCode::FORBIDDEN),
        (&head_tok, &head_cookie, &head_csrf, StatusCode::OK),
        (&admin_tok, &admin_cookie, &admin_csrf, StatusCode::OK),
    ] {
        let req = Request::get("/api/usage?days=7")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::COOKIE, cookie)
            .header(CSRF_TOKEN_HEADER, csrf)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&a.router, req).await.0, expected);
    }
}

#[tokio::test]
async fn setup_endpoint_initializes_first_admin_once_and_locks_down_auth() {
    let open = app(None, false).await;

    let (status, _, body) = send(&open.router, get("/api/auth/setup")).await;
    assert_eq!(status, StatusCode::OK);
    let initial: AuthSetupStatus = serde_json::from_str(&body).unwrap();
    assert!(initial.needs_setup);
    assert!(initial.organization.is_none());

    // Invalid password or empty org name fails with 400 and leaves setup open.
    for payload in [
        serde_json::json!({
            "organization_name": "   ",
            "email": "admin@example.com",
            "name": "Initial Admin",
            "password": "initial admin password!"
        }),
        serde_json::json!({
            "organization_name": "Acme Corp",
            "email": "admin@example.com",
            "name": "Initial Admin",
            "password": "short"
        }),
    ] {
        let bad = Request::post("/api/auth/setup")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        assert_eq!(send(&open.router, bad).await.0, StatusCode::BAD_REQUEST);
    }
    let (_, _, body) = send(&open.router, get("/api/auth/setup")).await;
    let still_open: AuthSetupStatus = serde_json::from_str(&body).unwrap();
    assert!(still_open.needs_setup);
    assert!(still_open.organization.is_none());

    // Valid setup creates the organization + first admin, signs them in, and turns auth on.
    let create = Request::post("/api/auth/setup")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "organization_name": "Acme Corp",
                "email": "admin@example.com",
                "name": "Initial Admin",
                "password": "initial admin password!"
            })
            .to_string(),
        ))
        .unwrap();
    let (status, headers, body) = send(&open.router, create).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let cookie = cookie_pair(&headers);
    let csrf = headers
        .get(CSRF_TOKEN_HEADER)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let resp: DashboardLoginResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(resp.profile.role, Role::Admin);
    assert!(resp.profile.has_permission(Permission::UsersManage));
    let org = resp.organization.expect("organization returned on setup");
    assert_eq!(org.name, "Acme Corp");
    assert_eq!(org.slug, "acme-corp");

    // Setup is now closed (returning the configured organization) and anonymous access is rejected.
    let (_, _, body) = send(&open.router, get("/api/auth/setup")).await;
    let after: AuthSetupStatus = serde_json::from_str(&body).unwrap();
    assert!(!after.needs_setup);
    assert_eq!(after.organization.as_ref(), Some(&org));
    assert_eq!(
        send(&open.router, get("/api/me")).await.0,
        StatusCode::UNAUTHORIZED
    );

    // Authenticated `/api/me` and `/api/auth/login` both return the initialized organization.
    let (status, _, me_body) = send(
        &open.router,
        with_token("GET", "/api/me", &resp.token, serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Me>(&me_body).unwrap().organization,
        Some(org.clone())
    );
    let (_, _, _, login_resp) =
        dashboard_login(&open.router, "admin@example.com", "initial admin password!").await;
    assert_eq!(login_resp.organization, Some(org));

    let second = Request::post("/api/auth/setup")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "organization_name": "Other Org",
                "email": "other@example.com",
                "name": "Other",
                "password": "another long password!"
            })
            .to_string(),
        ))
        .unwrap();
    assert_eq!(send(&open.router, second).await.0, StatusCode::CONFLICT);

    // The newly initialized admin can immediately reach `/api/users`.
    let list_req = Request::get("/api/users")
        .header(header::AUTHORIZATION, format!("Bearer {}", resp.token))
        .header(header::COOKIE, &cookie)
        .header(CSRF_TOKEN_HEADER, &csrf)
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&open.router, list_req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let users: Vec<UserSummary> = serde_json::from_str(&body).unwrap();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].email, "admin@example.com");
    assert_eq!(users[0].role, Role::Admin);

    // With `VALERIE_API_TOKEN` set, public setup is always disabled even before any accounts exist.
    let with_admin_token = app(Some(ADMIN), false).await;
    let (_, _, body) = send(&with_admin_token.router, get("/api/auth/setup")).await;
    assert!(
        !serde_json::from_str::<AuthSetupStatus>(&body)
            .unwrap()
            .needs_setup
    );
    let blocked = Request::post("/api/auth/setup")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "organization_name": "Evil Org",
                "email": "attacker@example.com",
                "name": "Attacker",
                "password": "attacker long password!"
            })
            .to_string(),
        ))
        .unwrap();
    assert_eq!(
        send(&with_admin_token.router, blocked).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn user_management_api_enforces_rbac_and_full_crud_lifecycle() {
    let a = app(None, false).await;
    let pw = "management long password";
    for (email, name, role) in [
        ("member@example.com", "M", Role::Member),
        ("lead@example.com", "L", Role::Lead),
        ("head@example.com", "H", Role::Head),
        ("admin@example.com", "Admin One", Role::Admin),
    ] {
        a.auth
            .add_user_with_role(email, name, pw, role)
            .await
            .unwrap();
    }

    let (member_tok, member_cookie, member_csrf, _) =
        dashboard_login(&a.router, "member@example.com", pw).await;
    let (lead_tok, lead_cookie, lead_csrf, _) =
        dashboard_login(&a.router, "lead@example.com", pw).await;
    let (head_tok, head_cookie, head_csrf, _) =
        dashboard_login(&a.router, "head@example.com", pw).await;
    let (admin_tok, admin_cookie, mut admin_csrf, _) =
        dashboard_login(&a.router, "admin@example.com", pw).await;

    // Non-admin roles cannot list or create users.
    for (tok, cookie, csrf) in [
        (&member_tok, &member_cookie, &member_csrf),
        (&lead_tok, &lead_cookie, &lead_csrf),
        (&head_tok, &head_cookie, &head_csrf),
    ] {
        let req = Request::get("/api/users")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::COOKIE, cookie)
            .header(CSRF_TOKEN_HEADER, csrf)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&a.router, req).await.0, StatusCode::FORBIDDEN);
    }

    // Direct non-dashboard call (no session cookie / CSRF) is rejected with 403.
    assert_eq!(
        send(
            &a.router,
            with_token("GET", "/api/users", &admin_tok, serde_json::json!({})),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // Admin creates a new user.
    let create = Request::post("/api/users")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "email": "newbie@example.com",
                "name": "Newbie",
                "password": "newbie long password!",
                "role": "lead"
            })
            .to_string(),
        ))
        .unwrap();
    let (status, _, body) = send(&a.router, create).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let created: UserSummary = serde_json::from_str(&body).unwrap();
    assert_eq!(created.email, "newbie@example.com");
    assert_eq!(created.role, Role::Lead);
    assert!(!created.disabled);

    // Duplicate email -> 409 Conflict.
    let dup = Request::post("/api/users")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "email": "newbie@example.com",
                "name": "Duplicate",
                "password": "newbie long password!",
                "role": "member"
            })
            .to_string(),
        ))
        .unwrap();
    assert_eq!(send(&a.router, dup).await.0, StatusCode::CONFLICT);

    // Admin cannot disable or demote themselves.
    let self_disable = Request::patch("/api/users/admin%40example.com")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"disabled":true}"#))
        .unwrap();
    assert_eq!(
        send(&a.router, self_disable).await.0,
        StatusCode::BAD_REQUEST
    );

    let self_demote = Request::patch("/api/users/admin%40example.com")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"role":"head"}"#))
        .unwrap();
    assert_eq!(
        send(&a.router, self_demote).await.0,
        StatusCode::BAD_REQUEST
    );

    // Self display-name edit succeeds and refreshes `x-csrf-token` so the next request still works.
    let self_rename = Request::patch("/api/users/admin%40example.com")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"name":"Admin Prime"}"#))
        .unwrap();
    let (status, headers, body) = send(&a.router, self_rename).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let renamed: UserSummary = serde_json::from_str(&body).unwrap();
    assert_eq!(renamed.name, "Admin Prime");
    admin_csrf = headers
        .get(CSRF_TOKEN_HEADER)
        .expect("refreshed x-csrf-token header on self edit")
        .to_str()
        .unwrap()
        .to_owned();

    // Update another user's name, role, and disabled state.
    let patch = Request::patch("/api/users/newbie%40example.com")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"name":"Senior Newbie","role":"head","disabled":true}"#,
        ))
        .unwrap();
    let (status, _, body) = send(&a.router, patch).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let updated: UserSummary = serde_json::from_str(&body).unwrap();
    assert_eq!(updated.name, "Senior Newbie");
    assert_eq!(updated.role, Role::Head);
    assert!(updated.disabled);

    // Reset password for member revokes existing dashboard token and allows login with new password.
    let reset = Request::post("/api/users/member%40example.com/reset-password")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"password":"brand new member password"}"#))
        .unwrap();
    assert_eq!(send(&a.router, reset).await.0, StatusCode::NO_CONTENT);
    assert_eq!(
        send(
            &a.router,
            with_token("GET", "/api/me", &member_tok, serde_json::json!({})),
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let (fresh_member_tok, _, _, _) =
        dashboard_login(&a.router, "member@example.com", "brand new member password").await;

    // Revoke tokens endpoint revokes the freshly issued token and reports the count.
    let revoke = Request::post("/api/users/member%40example.com/tokens/revoke")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&a.router, revoke).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revoked: RevokeTokensResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(revoked.revoked, 1);
    assert_eq!(
        send(
            &a.router,
            with_token("GET", "/api/me", &fresh_member_tok, serde_json::json!({})),
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    // Unknown user -> 404 Not Found.
    let missing = Request::patch("/api/users/nobody%40example.com")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"name":"Nobody"}"#))
        .unwrap();
    assert_eq!(send(&a.router, missing).await.0, StatusCode::NOT_FOUND);
}
