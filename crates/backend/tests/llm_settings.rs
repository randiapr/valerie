// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! End-to-end integration tests for admin LLM Provider management (`/api/llm/settings`,
//! `/api/llm/settings/reencrypt`), live `Gateway` hot-reload, degraded-mode missing/lost master
//! key recovery, and zero-downtime key rotation.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::post;
use http_body_util::BodyExt;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use valerie_backend::auth::{AuthStore, LoginLimiter};
use valerie_backend::gateway::{Gateway, LlmConfig, LlmSettingsStore, MasterKey, MasterKeyRing};
use valerie_backend::memory::MemoryService;
use valerie_backend::runner::{Executor, RunManager, RunnerConfig};
use valerie_backend::state::AppState;
use valerie_backend::storage::{self, CatalogConfig, RunStore, StorageConfig};
use valerie_core::{AgentError, AgentSettings, EventSink, RunOutcome};
use valerie_types::{
    ApiKeyUpdate, CSRF_TOKEN_HEADER, CreateSessionResponse, DashboardLoginResponse, LlmKeySource,
    LlmSettingsResponse, LlmStoredKeyState, Role, SdlcRole, SdlcRoleModels,
    UpdateLlmSettingsRequest,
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
        unreachable!("no server runs in llm_settings tests")
    }
}

struct TestApp {
    router: Router,
    auth: Arc<AuthStore>,
    _dir: tempfile::TempDir,
}

async fn build_app(
    settings_dir: &Path,
    key_ring: MasterKeyRing,
    env_anthropic: Option<&str>,
    env_google: Option<&str>,
) -> TestApp {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn RunStore> = storage::open_store(&StorageConfig {
        catalog: CatalogConfig::Memory,
        ..StorageConfig::default()
    })
    .await
    .unwrap();
    let auth = Arc::new(AuthStore::memory().await.unwrap());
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
    let settings_store = LlmSettingsStore::on_disk(settings_dir, key_ring).unwrap();
    let llm = Arc::new(
        Gateway::new(LlmConfig::default(), env_anthropic.map(str::to_owned))
            .with_google_key(env_google.map(str::to_owned))
            .with_settings_store(settings_store)
            .with_live(runs.clone()),
    );
    llm.load_persisted().await.unwrap();
    let state = AppState {
        store,
        runs,
        llm,
        auth: auth.clone(),
        login: Arc::new(LoginLimiter::default()),
        memory: Arc::new(MemoryService::disabled()),
        api_token: None,
    };
    TestApp {
        router: valerie_backend::api::router(state, None),
        auth,
        _dir: dir,
    }
}

async fn send(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let resp = router.clone().oneshot(req).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn dashboard_login(router: &Router, email: &str, password: &str) -> (String, String, String) {
    let req = Request::post("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "email": email, "password": password }).to_string(),
        ))
        .unwrap();
    let (status, headers, body) = send(router, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let login: DashboardLoginResponse = serde_json::from_str(&body).unwrap();
    let cookie = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|v| v.to_str().ok()?.split(';').next().map(str::to_owned))
        .expect("session cookie");
    let csrf = headers
        .get(CSRF_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .expect("csrf header")
        .to_owned();
    (login.token, cookie, csrf)
}

async fn spawn_fake_anthropic() -> (String, Arc<Mutex<Vec<String>>>) {
    let seen_keys = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = seen_keys.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap| {
            let seen = seen.clone();
            async move {
                let key = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                seen.lock().unwrap().push(key);
                axum::Json(json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-opus-5-5",
                    "content": [{"type": "text", "text": "ok"}],
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), seen_keys)
}

#[tokio::test]
async fn rbac_hot_reload_degraded_recovery_and_rotation() {
    let settings_dir = tempfile::tempdir().unwrap();
    let key_v1 = MasterKey::from_bytes([0x11; 32]);
    let key_v2 = MasterKey::from_bytes([0x22; 32]);
    let wrong_key = MasterKey::from_bytes([0x99; 32]);
    let (fake_upstream, seen_keys) = spawn_fake_anthropic().await;

    let app1 = build_app(
        settings_dir.path(),
        MasterKeyRing::new(Some(key_v1.clone()), None).unwrap(),
        Some("env-fallback-anthropic-key"),
        None,
    )
    .await;

    let pw = "secure admin password";
    for (email, name, role) in [
        ("member@example.com", "Member", Role::Member),
        ("lead@example.com", "Lead", Role::Lead),
        ("head@example.com", "Head", Role::Head),
        ("admin@example.com", "Admin", Role::Admin),
    ] {
        app1.auth
            .add_user_with_role(email, name, pw, role)
            .await
            .unwrap();
    }

    let (member_tok, member_cookie, member_csrf) =
        dashboard_login(&app1.router, "member@example.com", pw).await;
    let (lead_tok, lead_cookie, lead_csrf) =
        dashboard_login(&app1.router, "lead@example.com", pw).await;
    let (head_tok, head_cookie, head_csrf) =
        dashboard_login(&app1.router, "head@example.com", pw).await;
    let (admin_tok, admin_cookie, admin_csrf) =
        dashboard_login(&app1.router, "admin@example.com", pw).await;

    // 1. Non-admin roles are forbidden from reading/updating LLM settings.
    for (tok, cookie, csrf) in [
        (&member_tok, &member_cookie, &member_csrf),
        (&lead_tok, &lead_cookie, &lead_csrf),
        (&head_tok, &head_cookie, &head_csrf),
    ] {
        let req = Request::get("/api/llm/settings")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::COOKIE, cookie)
            .header(CSRF_TOKEN_HEADER, csrf)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app1.router, req).await.0, StatusCode::FORBIDDEN);
    }

    // Direct non-dashboard call without session cookie/CSRF is rejected.
    let no_session = Request::get("/api/llm/settings")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&app1.router, no_session).await.0,
        StatusCode::FORBIDDEN
    );

    // 2. Admin reads defaults (env fallback active for Anthropic).
    let get_req = Request::get("/api/llm/settings")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&app1.router, get_req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("env-fallback-anthropic-key"));
    let initial: LlmSettingsResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(initial.anthropic.key_source, LlmKeySource::Env);
    assert_eq!(initial.anthropic.stored_key_state, LlmStoredKeyState::None);
    assert!(initial.encryption_configured);
    assert_eq!(
        initial.primary_key_id.as_deref(),
        Some(key_v1.kid().as_str())
    );

    // 3. Admin updates upstream, policy, Core SDLC Role models, and saves an encrypted Anthropic key -> live hot-reload!
    let mut role_models = SdlcRoleModels::uniform("claude-opus-5-5");
    role_models.set_for(SdlcRole::Architect, "claude-opus-5-5".into());
    let update = UpdateLlmSettingsRequest {
        anthropic_upstream: fake_upstream.clone(),
        anthropic_api_key: ApiKeyUpdate::Set {
            value: "sk-ant-stored-live-key-9999".into(),
        },
        google_upstream: "https://generativelanguage.googleapis.com".into(),
        google_api_key: ApiKeyUpdate::Keep,
        allowed_models: vec!["claude-opus-*".into()],
        role_models,
        max_tokens_cap: 4_096,
        session_idle_timeout_secs: 300,
    };
    let put_req = Request::put("/api/llm/settings")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::COOKIE, &admin_cookie)
        .header(CSRF_TOKEN_HEADER, &admin_csrf)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_string(&update).unwrap()))
        .unwrap();
    let (status, _, body) = send(&app1.router, put_req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("sk-ant-stored-live-key-9999"));
    let saved: LlmSettingsResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(saved.anthropic.key_source, LlmKeySource::Stored);
    assert_eq!(saved.anthropic.stored_key_state, LlmStoredKeyState::Active);
    assert_eq!(
        saved.anthropic.stored_key_hint.as_deref(),
        Some("sk-a…9999")
    );
    assert_eq!(saved.updated_by.as_deref(), Some("admin@example.com"));

    // Verify governance: client-chosen model is forbidden; omitting model resolves from SDLC role.
    let denied_session = Request::post("/api/sessions")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "model": "claude-haiku-5-5" }).to_string(),
        ))
        .unwrap();
    assert_eq!(
        send(&app1.router, denied_session).await.0,
        StatusCode::BAD_REQUEST
    );

    let ok_session = Request::post("/api/sessions")
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({}).to_string()))
        .unwrap();
    let (status, _, body) = send(&app1.router, ok_session).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let session: CreateSessionResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(session.model, "claude-opus-5-5");
    assert_eq!(session.sdlc_role, SdlcRole::Developer);

    // Mismatched model inside the session -> 400.
    let wrong_model = Request::post(format!(
        "/llm/sessions/{}/anthropic/v1/messages",
        session.run_id
    ))
    .header("x-api-key", &admin_tok)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
        json!({ "model": "claude-opus-5", "max_tokens": 1000, "messages": [] }).to_string(),
    ))
    .unwrap();
    assert_eq!(
        send(&app1.router, wrong_model).await.0,
        StatusCode::BAD_REQUEST
    );

    // Above hot-reloaded max_tokens_cap -> 400.
    let over_cap = Request::post(format!(
        "/llm/sessions/{}/anthropic/v1/messages",
        session.run_id
    ))
    .header("x-api-key", &admin_tok)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
        json!({ "model": "claude-opus-5-5", "max_tokens": 5000, "messages": [] }).to_string(),
    ))
    .unwrap();
    assert_eq!(
        send(&app1.router, over_cap).await.0,
        StatusCode::BAD_REQUEST
    );

    // Within cap -> forwarded to fake_upstream with decrypted stored key!
    let msg_req = Request::post(format!(
        "/llm/sessions/{}/anthropic/v1/messages",
        session.run_id
    ))
    .header("x-api-key", &admin_tok)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(
        json!({ "model": "claude-opus-5-5", "max_tokens": 1000, "messages": [] }).to_string(),
    ))
    .unwrap();
    assert_eq!(send(&app1.router, msg_req).await.0, StatusCode::OK);
    assert_eq!(
        seen_keys.lock().unwrap().as_slice(),
        &["sk-ant-stored-live-key-9999"]
    );

    // 4. Restart with WRONG master key -> degraded boot (DecryptFailed), falls back to env key!
    let app_wrong = build_app(
        settings_dir.path(),
        MasterKeyRing::new(Some(wrong_key), None).unwrap(),
        Some("env-fallback-anthropic-key"),
        None,
    )
    .await;
    app_wrong
        .auth
        .add_user_with_role("admin@example.com", "Admin", pw, Role::Admin)
        .await
        .unwrap();
    let (tok_w, cookie_w, csrf_w) =
        dashboard_login(&app_wrong.router, "admin@example.com", pw).await;
    let (_, _, body) = send(
        &app_wrong.router,
        Request::get("/api/llm/settings")
            .header(header::AUTHORIZATION, format!("Bearer {tok_w}"))
            .header(header::COOKIE, &cookie_w)
            .header(CSRF_TOKEN_HEADER, &csrf_w)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let degraded: LlmSettingsResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        degraded.anthropic.stored_key_state,
        LlmStoredKeyState::DecryptFailed
    );
    assert_eq!(degraded.anthropic.key_source, LlmKeySource::Env);
    assert_eq!(degraded.max_tokens_cap, 4_096);

    // 5. Zero-downtime rotation: boot with primary=key_v2, previous=key_v1 -> reencrypt -> boot with key_v2 alone!
    let app_rot = build_app(
        settings_dir.path(),
        MasterKeyRing::new(Some(key_v2.clone()), Some(key_v1)).unwrap(),
        None,
        None,
    )
    .await;
    app_rot
        .auth
        .add_user_with_role("admin@example.com", "Admin", pw, Role::Admin)
        .await
        .unwrap();
    let (tok_r, cookie_r, csrf_r) = dashboard_login(&app_rot.router, "admin@example.com", pw).await;

    let (_, _, body) = send(
        &app_rot.router,
        Request::get("/api/llm/settings")
            .header(header::AUTHORIZATION, format!("Bearer {tok_r}"))
            .header(header::COOKIE, &cookie_r)
            .header(CSRF_TOKEN_HEADER, &csrf_r)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let pre_rot: LlmSettingsResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        pre_rot.anthropic.stored_key_state,
        LlmStoredKeyState::NeedsRotation
    );
    assert_eq!(pre_rot.anthropic.key_source, LlmKeySource::Stored);

    let (status, _, body) = send(
        &app_rot.router,
        Request::post("/api/llm/settings/reencrypt")
            .header(header::AUTHORIZATION, format!("Bearer {tok_r}"))
            .header(header::COOKIE, &cookie_r)
            .header(CSRF_TOKEN_HEADER, &csrf_r)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rotated: LlmSettingsResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        rotated.anthropic.stored_key_state,
        LlmStoredKeyState::Active
    );
    assert_eq!(
        rotated.anthropic.stored_key_id.as_deref(),
        Some(key_v2.kid().as_str())
    );

    // Restart with key_v2 ONLY (previous removed) -> still Active and serves live calls!
    let app_v2 = build_app(
        settings_dir.path(),
        MasterKeyRing::new(Some(key_v2), None).unwrap(),
        None,
        None,
    )
    .await;
    app_v2
        .auth
        .add_user_with_role("admin@example.com", "Admin", pw, Role::Admin)
        .await
        .unwrap();
    let (tok_2, cookie_2, csrf_2) = dashboard_login(&app_v2.router, "admin@example.com", pw).await;
    let (_, _, body) = send(
        &app_v2.router,
        Request::get("/api/llm/settings")
            .header(header::AUTHORIZATION, format!("Bearer {tok_2}"))
            .header(header::COOKIE, &cookie_2)
            .header(CSRF_TOKEN_HEADER, &csrf_2)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let final_state: LlmSettingsResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        final_state.anthropic.stored_key_state,
        LlmStoredKeyState::Active
    );
    assert_eq!(final_state.anthropic.key_source, LlmKeySource::Stored);
}

#[tokio::test]
async fn sessions_resolve_governed_model_from_user_sdlc_role() {
    let settings_dir = tempfile::tempdir().unwrap();
    let app = build_app(
        settings_dir.path(),
        MasterKeyRing::new(None, None).unwrap(),
        Some("env-anthropic-key"),
        Some("env-google-key"),
    )
    .await;

    let pw = "correct-horse-battery-staple";
    app.auth
        .add_user_with_roles(
            "admin@example.com",
            "Admin",
            pw,
            Role::Admin,
            SdlcRole::Architect,
        )
        .await
        .unwrap();
    app.auth
        .add_user_with_roles(
            "dev@example.com",
            "Dev",
            pw,
            Role::Member,
            SdlcRole::Developer,
        )
        .await
        .unwrap();
    app.auth
        .add_user_with_roles(
            "sec@example.com",
            "Sec",
            pw,
            Role::Member,
            SdlcRole::Security,
        )
        .await
        .unwrap();

    let (admin_tok, admin_cookie, admin_csrf) =
        dashboard_login(&app.router, "admin@example.com", pw).await;
    let (dev_tok, _, _) = dashboard_login(&app.router, "dev@example.com", pw).await;
    let (sec_tok, _, _) = dashboard_login(&app.router, "sec@example.com", pw).await;

    let mut role_models = SdlcRoleModels::default();
    role_models.set_for(SdlcRole::Architect, "claude-opus-5-5".into());
    role_models.set_for(SdlcRole::Developer, "gemini-3.5-flash-lite".into());
    role_models.set_for(SdlcRole::Security, "claude-sonnet-5-5".into());

    let update = UpdateLlmSettingsRequest {
        anthropic_upstream: "https://api.anthropic.com".into(),
        anthropic_api_key: ApiKeyUpdate::Keep,
        google_upstream: "https://generativelanguage.googleapis.com".into(),
        google_api_key: ApiKeyUpdate::Keep,
        allowed_models: vec!["claude-*".into(), "gemini-*".into()],
        role_models,
        max_tokens_cap: 16_000,
        session_idle_timeout_secs: 600,
    };
    let (status, _, body) = send(
        &app.router,
        Request::put("/api/llm/settings")
            .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
            .header(header::COOKIE, &admin_cookie)
            .header(CSRF_TOKEN_HEADER, &admin_csrf)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_string(&update).unwrap()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for (tok, expected_role, expected_model) in [
        (&admin_tok, SdlcRole::Architect, "claude-opus-5-5"),
        (&dev_tok, SdlcRole::Developer, "gemini-3.5-flash-lite"),
        (&sec_tok, SdlcRole::Security, "claude-sonnet-5-5"),
    ] {
        let (status, _, body) = send(
            &app.router,
            Request::post("/api/sessions")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let opened: CreateSessionResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(opened.sdlc_role, expected_role);
        assert_eq!(opened.model, expected_model);
    }

    // Disallowing a role's governed model must be rejected by settings validation.
    let mut bad_update = update;
    bad_update.allowed_models = vec!["claude-*".into()];
    let (status, _, _) = send(
        &app.router,
        Request::put("/api/llm/settings")
            .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
            .header(header::COOKIE, &admin_cookie)
            .header(CSRF_TOKEN_HEADER, &admin_csrf)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_string(&bad_update).unwrap()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
