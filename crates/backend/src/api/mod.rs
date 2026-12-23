// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! HTTP API.
//!
//! | method | path                      |                                        |
//! |--------|---------------------------|----------------------------------------|
//! | GET    | /healthz                  | liveness (no auth)                     |
//! | POST   | /api/runs                 | start a run → `CreateRunResponse`      |
//! | GET    | /api/runs?limit&status    | `Vec<RunSummary>`                      |
//! | GET    | /api/runs/{id}            | `RunDetail` (summary + events)         |
//! | POST   | /api/runs/{id}/cancel     | 202, 404, or 409 if already finished   |
//! | GET    | /api/runs/{id}/events     | SSE `run_event` stream, then `end`     |
//! | GET    | /api/usage?days           | `UsageSummary`                         |
//! | GET    | /api/users                | `Vec<UserSummary>` (admin only)        |
//! | POST   | /api/users                | create user → `UserSummary` (admin only) |
//! | PATCH  | /api/users/{email}        | update name/role/disabled → `UserSummary` (admin only) |
//! | POST   | /api/users/{email}/reset-password | 204; resets password & revokes tokens (admin only) |
//! | POST   | /api/users/{email}/tokens/revoke | `RevokeTokensResponse` (admin only) |
//! | GET    | /api/llm/settings         | `LlmSettingsResponse` (admin only, non-secret) |
//! | PUT    | /api/llm/settings         | update gateway upstreams, keys & policy (admin only) |
//! | POST   | /api/llm/settings/reencrypt | re-encrypt stored keys under primary master key (admin only) |
//! | POST   | /api/sessions             | open a CLI session → `CreateSessionResponse` |
//! | POST   | /api/sessions/{id}/finish | close it → `FinishSessionResponse` (compression savings) |
//! | POST   | /api/sessions/{id}/heartbeat | 204 while open; 409 once closed (e.g. abandoned) |
//! | POST   | /api/sessions/{id}/events | the CLI's agent events (`SessionEventsRequest`), streamed live and stored |
//! | POST   | /api/sessions/{id}/memory/recall | `MemoryRecallRequest` → hits from the project's earlier sessions |
//! | POST   | /api/sessions/{id}/memory/turns | store one finished turn verbatim (`MemoryTurnRequest`) |
//! | POST   | /api/sessions/{id}/memory/remember | store a fact the agent chose to keep (`RememberRequest`) |
//! | POST   | /api/sessions/{id}/context/nodes | upsert SDLC context nodes and edges (`UpsertContextNodesRequest`) |
//! | POST   | /api/sessions/{id}/context/recall | scoped SDLC context recall (`ContextRecallRequest`) |
//! | GET    | /api/sessions/{id}/context/lineage | cross-stage 1-hop & multi-hop lineage (`?id=&depth=&limit=`) |
//! | POST   | /api/sessions/{id}/context/path | unweighted shortest path between context nodes (`ShortestPathRequest`) |
//! | POST   | /api/sessions/{id}/retrieve | `RetrieveRequest` → the full text of a shortened tool result |
//! | GET    | /api/llm/status           | `LlmStatus` (provider key, upstream reachable) |
//! | GET    | /api/auth/setup           | `AuthSetupStatus` (whether first-run admin init is open) |
//! | POST   | /api/auth/setup           | initialize first admin account → `DashboardLoginResponse` + `x-csrf-token` |
//! | POST   | /api/auth/login           | dashboard email+password login → `DashboardLoginResponse` + `x-csrf-token` |
//! | POST   | /api/auth/logout          | flush `tower-sessions` CSRF state and revoke `vlr_` token |
//! | GET    | /api/me                   | `Me` + `x-csrf-token`: who the token belongs to and their RBAC profile |
//! | POST   | /llm/sessions/{id}/anthropic/v1/messages | model gateway; Anthropic protocol, `x-api-key` auth |
//! | POST   | /llm/sessions/{id}/google/v1beta/models/{model}:{method} | model gateway; Gemini protocol, `x-goog-api-key` auth |
//! | GET/POST | /auth/cli/authorize     | browser sign-in page (no auth) → redirect to the CLI's loopback |
//! | POST   | /auth/cli/token           | login code + PKCE verifier → `CliTokenResponse` |
//! | DELETE | /auth/cli/token           | revoke the presented token (`valerie logout`) |
//!
//! Anything else is served from the dashboard build, with `index.html` as the SPA fallback.

pub mod auth;
pub mod events;
pub mod llm;
pub mod login;
pub mod memory;
pub mod runs;
pub mod sessions;
pub mod usage;
pub mod users;

use std::path::Path;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::{get, patch, post};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;
use tower_sessions::cookie::{SameSite, time::Duration as CookieDuration};
use tower_sessions::{Expiry, MemoryStore, SessionManagerLayer};

use crate::state::AppState;

/// Long conversations with big tool results, sent whole on every call.
const GATEWAY_BODY_LIMIT: usize = 64 * 1024 * 1024;

pub fn router(state: AppState, dashboard_dir: Option<&Path>) -> Router {
    // Dashboard-only `/api/*` routes: require both a valid Bearer token (`require_token`) AND an
    // active `tower-sessions` dashboard session cookie + matching `x-csrf-token` header (or
    // `?csrf=` on SSE `/events`). Direct non-dashboard access returns 403 Forbidden.
    let api_dashboard = Router::new()
        .route("/runs", post(runs::create).get(runs::list))
        .route("/runs/{id}", get(runs::get))
        .route("/runs/{id}/cancel", post(runs::cancel))
        .route("/runs/{id}/events", get(events::stream))
        .route("/usage", get(usage::get))
        .route("/users", get(users::list).post(users::create))
        .route("/users/{email}", patch(users::update))
        .route("/users/{email}/reset-password", post(users::reset_password))
        .route("/users/{email}/tokens/revoke", post(users::revoke_tokens))
        .route(
            "/llm/settings",
            get(llm::get_settings).put(llm::update_settings),
        )
        .route("/llm/settings/reencrypt", post(llm::reencrypt_settings))
        .route("/auth/logout", post(login::dashboard_logout))
        .layer(from_fn(auth::require_dashboard_session))
        .layer(from_fn_with_state(state.clone(), auth::require_token));

    // CLI + dashboard session-bootstrap `/api/*` routes: Bearer-token authenticated.
    let api_cli = Router::new()
        .route("/sessions", post(sessions::create))
        .route("/sessions/{id}/finish", post(sessions::finish))
        .route("/sessions/{id}/heartbeat", post(sessions::heartbeat))
        // Batches of tool output, each clipped to 64 KiB.
        .route(
            "/sessions/{id}/events",
            post(sessions::events).layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route("/sessions/{id}/memory/recall", post(memory::recall))
        .route("/sessions/{id}/memory/turns", post(memory::turn))
        .route("/sessions/{id}/memory/remember", post(memory::remember))
        .route(
            "/sessions/{id}/context/nodes",
            post(memory::upsert_context_nodes),
        )
        .route(
            "/sessions/{id}/context/recall",
            post(memory::recall_context),
        )
        .route(
            "/sessions/{id}/context/lineage",
            get(memory::context_lineage),
        )
        .route(
            "/sessions/{id}/context/path",
            post(memory::context_shortest_path),
        )
        .route("/sessions/{id}/retrieve", post(sessions::retrieve))
        .route("/llm/status", get(llm::status))
        .route("/me", get(login::me))
        .layer(from_fn_with_state(state.clone(), auth::require_token));

    // Public dashboard login/setup under `/api` so `trunk serve`'s `/api/` proxy forwards them.
    let api_public = Router::new()
        .route("/auth/login", post(login::dashboard_login))
        .route(
            "/auth/setup",
            get(login::setup_status).post(login::setup_init_admin),
        );

    // Authenticated by the handler (`x-api-key`, as Anthropic clients send it). Long
    // conversations and big tool results are far over axum's 2 MB default body limit.
    let gateway = Router::new()
        .route(
            "/llm/sessions/{id}/anthropic/v1/messages",
            post(llm::messages),
        )
        .route(
            "/llm/sessions/{id}/google/v1beta/models/{call}",
            post(llm::google),
        )
        .layer(DefaultBodyLimit::max(GATEWAY_BODY_LIMIT));

    // The browser login and token exchange authenticate on their own terms.
    let login = Router::new()
        .route(
            "/auth/cli/authorize",
            get(login::authorize_page).post(login::authorize),
        )
        .route("/auth/cli/token", post(login::token).delete(login::revoke));

    // Memory-based tower-sessions store holding each browser session's `x-csrf-token` JSON
    // profile and permissions.
    let session_layer = SessionManagerLayer::new(MemoryStore::default())
        .with_name("valerie.sid")
        .with_http_only(true)
        .with_same_site(SameSite::Lax)
        .with_secure(false)
        .with_expiry(Expiry::OnInactivity(CookieDuration::hours(24)));

    let mut app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .nest("/api", api_dashboard.merge(api_cli).merge(api_public))
        .merge(gateway)
        .merge(login);
    if let Some(dir) = dashboard_dir.filter(|d| d.join("index.html").is_file()) {
        app = app.fallback_service(
            // `fallback` (not `not_found_service`) so client-side routes get 200 + index.html.
            ServeDir::new(dir).fallback(ServeFile::new(dir.join("index.html"))),
        );
    }
    app.layer(session_layer)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
