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
//! | POST   | /api/sessions             | open a CLI session → `CreateSessionResponse` |
//! | POST   | /api/sessions/{id}/finish | close it → `FinishSessionResponse` (compression savings) |
//! | POST   | /api/sessions/{id}/heartbeat | 204 while open; 409 once closed (e.g. abandoned) |
//! | POST   | /api/sessions/{id}/events | the CLI's agent events (`SessionEventsRequest`), streamed live and stored |
//! | POST   | /api/sessions/{id}/memory/recall | `MemoryRecallRequest` → hits from the project's earlier sessions |
//! | POST   | /api/sessions/{id}/memory/turns | store one finished turn verbatim (`MemoryTurnRequest`) |
//! | POST   | /api/sessions/{id}/memory/remember | store a fact the agent chose to keep (`RememberRequest`) |
//! | POST   | /api/sessions/{id}/retrieve | `RetrieveRequest` → the full text of a shortened tool result |
//! | GET    | /api/llm/status           | `LlmStatus` (provider key, upstream reachable) |
//! | GET    | /api/me                   | `Me`: who the token belongs to         |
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

use std::path::Path;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

use crate::state::AppState;

/// Long conversations with big tool results, sent whole on every call.
const GATEWAY_BODY_LIMIT: usize = 64 * 1024 * 1024;

pub fn router(state: AppState, dashboard_dir: Option<&Path>) -> Router {
    let api = Router::new()
        .route("/runs", post(runs::create).get(runs::list))
        .route("/runs/{id}", get(runs::get))
        .route("/runs/{id}/cancel", post(runs::cancel))
        .route("/runs/{id}/events", get(events::stream))
        .route("/usage", get(usage::get))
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
        .route("/sessions/{id}/retrieve", post(sessions::retrieve))
        .route("/llm/status", get(llm::status))
        .route("/me", get(login::me))
        .layer(from_fn_with_state(state.clone(), auth::require_token));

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

    let mut app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .nest("/api", api)
        .merge(gateway)
        .merge(login);
    if let Some(dir) = dashboard_dir.filter(|d| d.join("index.html").is_file()) {
        app = app.fallback_service(
            // `fallback` (not `not_found_service`) so client-side routes get 200 + index.html.
            ServeDir::new(dir).fallback(ServeFile::new(dir.join("index.html"))),
        );
    }
    app.layer(TraceLayer::new_for_http()).with_state(state)
}
