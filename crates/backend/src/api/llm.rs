// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The gateway's HTTP side (see [`crate::gateway`]). Each vendor's endpoint speaks that
//! vendor's protocol so rig's client for it works unchanged: the caller's valerie credential
//! arrives where the client sends its key, errors use the vendor's error shape, and upstream
//! statuses (429, 529, 503, …) are relayed so the client's retry logic still applies.
//!
//! - `POST /llm/sessions/{id}/anthropic/v1/messages`: Anthropic Messages; key in `x-api-key`.
//! - `POST /llm/sessions/{id}/google/v1beta/models/{model}:{method}`: Gemini
//!   `generateContent`/`streamGenerateContent`; key in `x-goog-api-key`.

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures::StreamExt;
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use valerie_compression::Dialect;
use valerie_core::Vendor;
use valerie_types::{
    ApiKeyUpdate, LlmSettingsResponse, LlmStatus, Permission, RunId, UpdateLlmSettingsRequest,
    Usage,
};

use super::auth::{AuthFailure, principal, require_permission};
use crate::auth::Principal;
use crate::error::AppError;
use crate::gateway::usage::{GeminiSseTap, SseUsageTap, UsageTap, from_json, gemini_from_json};
use crate::state::AppState;
use crate::storage::{RunStore, UsageRecord};

/// Reply headers worth passing back to the client.
const RELAYED: [&str; 4] = [
    "content-type",
    "request-id",
    "retry-after",
    "x-should-retry",
];

fn anthropic_error(status: StatusCode, kind: &str, message: impl Into<String>) -> Response {
    let body = json!({"type": "error", "error": {"type": kind, "message": message.into()}});
    (status, Json(body)).into_response()
}

fn google_error(status: StatusCode, message: impl Into<String>) -> Response {
    let reason = match status {
        StatusCode::BAD_REQUEST => "INVALID_ARGUMENT",
        StatusCode::UNAUTHORIZED => "UNAUTHENTICATED",
        StatusCode::NOT_FOUND => "NOT_FOUND",
        StatusCode::SERVICE_UNAVAILABLE => "UNAVAILABLE",
        _ => "INTERNAL",
    };
    let body =
        json!({"error": {"code": status.as_u16(), "message": message.into(), "status": reason}});
    (status, Json(body)).into_response()
}

fn vendor_error(
    vendor: Vendor,
    status: StatusCode,
    kind: &str,
    message: impl Into<String>,
) -> Response {
    match vendor {
        Vendor::Anthropic => anthropic_error(status, kind, message),
        Vendor::Google => google_error(status, message),
    }
}

pub async fn status(State(state): State<AppState>) -> Json<LlmStatus> {
    Json(state.llm.status().await)
}

fn key_action_label(action: &ApiKeyUpdate) -> &'static str {
    match action {
        ApiKeyUpdate::Keep => "keep",
        ApiKeyUpdate::Set { .. } => "set",
        ApiKeyUpdate::Clear => "clear",
    }
}

/// `GET /api/llm/settings`: inspect model gateway providers, key sources/states, and policy
/// (admin only; never returns raw API keys).
pub async fn get_settings(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
) -> Result<Json<LlmSettingsResponse>, AppError> {
    require_permission(&caller, Permission::LlmManage)?;
    Ok(Json(state.llm.get_settings().await?))
}

/// `PUT /api/llm/settings`: update upstreams, policy, and write-only encrypted provider keys
/// (admin only; hot-reloads immediately into `Gateway`).
pub async fn update_settings(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Json(req): Json<UpdateLlmSettingsRequest>,
) -> Result<Json<LlmSettingsResponse>, AppError> {
    require_permission(&caller, Permission::LlmManage)?;
    let actor = caller.actor();
    let updated = state.llm.update_settings(&req, actor.clone()).await?;
    tracing::info!(
        actor = actor.as_deref().unwrap_or("admin"),
        anthropic_upstream = %updated.anthropic.upstream,
        google_upstream = %updated.google.upstream,
        anthropic_key = key_action_label(&req.anthropic_api_key),
        google_key = key_action_label(&req.google_api_key),
        max_tokens_cap = updated.max_tokens_cap,
        session_idle_timeout_secs = updated.session_idle_timeout_secs,
        "updated LLM provider settings"
    );
    Ok(Json(updated))
}

/// `POST /api/llm/settings/reencrypt`: re-encrypt stored provider API keys under the current
/// primary `VALERIE_LLM_MASTER_KEY` (zero-downtime key rotation, admin only).
pub async fn reencrypt_settings(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
) -> Result<Json<LlmSettingsResponse>, AppError> {
    require_permission(&caller, Permission::LlmManage)?;
    let actor = caller.actor();
    let updated = state.llm.reencrypt_settings(actor.clone()).await?;
    tracing::info!(
        actor = actor.as_deref().unwrap_or("admin"),
        primary_key_id = updated.primary_key_id.as_deref().unwrap_or("none"),
        "re-encrypted stored LLM provider API keys"
    );
    Ok(Json(updated))
}

pub async fn messages(
    State(state): State<AppState>,
    Path(id): Path<RunId>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let presented = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    let caller = match principal(&state, presented).await {
        Ok(p) => p,
        Err(AuthFailure::Unauthorized) => {
            return anthropic_error(
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "invalid valerie credential; run `valerie login`",
            );
        }
        Err(AuthFailure::Internal) => {
            return anthropic_error(StatusCode::INTERNAL_SERVER_ERROR, "api_error", "auth error");
        }
    };
    let gw = &state.llm;
    let session = match gw.session(id, state.store.as_ref()).await {
        // Someone else's session looks like no session at all.
        Ok(Some(session)) if caller.may_use(session.actor.as_deref()) => session,
        Ok(_) => {
            return anthropic_error(
                StatusCode::NOT_FOUND,
                "not_found_error",
                "unknown or finished session; restart valerie",
            );
        }
        Err(e) => {
            tracing::error!(%id, error = %e, "looking up a session failed");
            return anthropic_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "storage error",
            );
        }
    };
    if !gw.configured() {
        return anthropic_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "api_error",
            "the backend has no Anthropic API key (configure it in the dashboard LLM Provider menu or set ANTHROPIC_API_KEY)",
        );
    }
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "body is not JSON",
        );
    };
    let model = request["model"].as_str().unwrap_or_default().to_owned();
    if model != session.model {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!(
                "model `{model}` does not match this session's governed model `{}`",
                session.model
            ),
        );
    }
    if !gw.model_allowed(&model) {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!("model `{model}` is not allowed by this backend"),
        );
    }
    if let Some(max) = request["max_tokens"].as_u64()
        && max > gw.max_tokens_cap()
    {
        return anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!(
                "max_tokens {max} is above this backend's cap of {}",
                gw.max_tokens_cap()
            ),
        );
    }
    let streamed = request["stream"].as_bool().unwrap_or(false);

    // Only tool output is rewritten, deterministically, so the provider's prompt cache sees the
    // same history on every call of the session.
    let body = gw
        .compress(id, Dialect::Anthropic, request, body, state.store.as_ref())
        .await;
    let upstream = match gw.forward(&headers, body).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(%id, error = %e, upstream = %gw.upstream(), "gateway upstream failed");
            return anthropic_error(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "the backend could not reach its model upstream",
            );
        }
    };
    relay(&state, id, upstream, streamed, model, Vendor::Anthropic)
}

/// `POST /llm/sessions/{id}/google/v1beta/models/{call}`, `call` being `<model>:<method>`.
pub async fn google(
    State(state): State<AppState>,
    Path((id, call)): Path<(RunId, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let presented = headers.get("x-goog-api-key").and_then(|v| v.to_str().ok());
    let caller = match principal(&state, presented).await {
        Ok(p) => p,
        Err(AuthFailure::Unauthorized) => {
            return google_error(
                StatusCode::UNAUTHORIZED,
                "invalid valerie credential; run `valerie login`",
            );
        }
        Err(AuthFailure::Internal) => {
            return google_error(StatusCode::INTERNAL_SERVER_ERROR, "auth error");
        }
    };
    let gw = &state.llm;
    let session = match gw.session(id, state.store.as_ref()).await {
        Ok(Some(session)) if caller.may_use(session.actor.as_deref()) => session,
        Ok(_) => {
            return google_error(
                StatusCode::NOT_FOUND,
                "unknown or finished session; restart valerie",
            );
        }
        Err(e) => {
            tracing::error!(%id, error = %e, "looking up a session failed");
            return google_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    };
    let (model, streamed) = match call.split_once(':') {
        Some((m, "streamGenerateContent")) => (m.to_owned(), true),
        Some((m, "generateContent")) => (m.to_owned(), false),
        _ => {
            return google_error(
                StatusCode::NOT_FOUND,
                format!("`{call}` is not a generateContent call"),
            );
        }
    };
    if model != session.model {
        return google_error(
            StatusCode::BAD_REQUEST,
            format!(
                "model `{model}` does not match this session's governed model `{}`",
                session.model
            ),
        );
    }
    if Vendor::of(&model) != Some(Vendor::Google) || !gw.model_allowed(&model) {
        return google_error(
            StatusCode::BAD_REQUEST,
            format!("model `{model}` is not allowed by this backend"),
        );
    }
    if !gw.serves(Vendor::Google) {
        return google_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the backend has no Google Gemini API key (configure it in the dashboard LLM Provider menu or set GEMINI_API_KEY)",
        );
    }
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return google_error(StatusCode::BAD_REQUEST, "body is not JSON");
    };
    if let Some(max) = request
        .pointer("/generationConfig/maxOutputTokens")
        .and_then(Value::as_u64)
        && max > gw.max_tokens_cap()
    {
        return google_error(
            StatusCode::BAD_REQUEST,
            format!(
                "maxOutputTokens {max} is above this backend's cap of {}",
                gw.max_tokens_cap()
            ),
        );
    }
    let body = gw
        .compress(id, Dialect::Gemini, request, body, state.store.as_ref())
        .await;
    let upstream = match gw.forward_google(&call, streamed, body).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(%id, error = %e, upstream = %gw.google_upstream(), "gateway upstream failed");
            return google_error(
                StatusCode::BAD_GATEWAY,
                "the backend could not reach its model upstream",
            );
        }
    };
    relay(&state, id, upstream, streamed, model, Vendor::Google)
}

/// Passes an upstream reply back to the client unchanged and records the call's usage.
fn relay(
    state: &AppState,
    id: RunId,
    upstream: reqwest::Response,
    streamed: bool,
    model: String,
    vendor: Vendor,
) -> Response {
    let status = upstream.status();
    let mut reply = Response::builder().status(status.as_u16());
    for name in RELAYED {
        if let Some(v) = upstream.headers().get(name) {
            reply = reply.header(name, v.as_bytes());
        }
    }
    let fallback = move || {
        vendor_error(
            vendor,
            StatusCode::BAD_GATEWAY,
            "api_error",
            "invalid upstream reply",
        )
    };
    let store = state.store.clone();

    if !status.is_success() {
        let body = Body::from_stream(upstream.bytes_stream());
        return reply.body(body).unwrap_or_else(|_| fallback());
    }
    if !streamed {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let bytes = upstream.bytes().await.unwrap_or_default();
            let usage = match vendor {
                Vendor::Anthropic => Some(from_json(&bytes))
                    .filter(|u| !u.is_empty())
                    .map(|u| u.to_usage(&model)),
                Vendor::Google => Some(gemini_from_json(&bytes))
                    .filter(|u| !u.is_empty())
                    .map(|u| u.to_usage(&model)),
            };
            record(store, id, usage).await;
            let _ = tx.send(bytes);
        });
        let body = futures::stream::once(async move {
            rx.await
                .map_err(|_| std::io::Error::other("upstream reply lost"))
        });
        return reply
            .body(Body::from_stream(body))
            .unwrap_or_else(|_| fallback());
    }

    // Read the upstream to the end in its own task, so usage is recorded even if the client
    // goes away mid-stream (the tokens are billed either way).
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    tokio::spawn(async move {
        let mut tap = match vendor {
            Vendor::Anthropic => UsageTap::Anthropic(SseUsageTap::default()),
            Vendor::Google => UsageTap::Google(GeminiSseTap::default()),
        };
        let mut body = upstream.bytes_stream();
        let mut client_gone = false;
        while let Some(chunk) = body.next().await {
            match chunk {
                Ok(bytes) => {
                    tap.push(&bytes);
                    if !client_gone && tx.send(Ok(bytes)).await.is_err() {
                        client_gone = true;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    break;
                }
            }
        }
        // Queue the usage row before the client's stream ends, so a session finished right
        // after its last reply (which flushes the store) includes it.
        record(store, id, tap.finish(&model)).await;
        drop(tx);
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    reply
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| fallback())
}

async fn record(store: std::sync::Arc<dyn RunStore>, id: RunId, usage: Option<Usage>) {
    let Some(usage) = usage else { return };
    let row = UsageRecord {
        run_id: id,
        ts: Timestamp::now(),
        usage,
    };
    if let Err(e) = store.append_usage(vec![row]).await {
        tracing::error!(%id, error = %e, "recording gateway usage failed");
    }
}
