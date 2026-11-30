// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Who a request is from. `/api/*` takes `Authorization: Bearer <token>` (or `?token=`, since
//! `EventSource` can't set headers); the model gateway takes `x-api-key`. A token is either the
//! shared `VALERIE_API_TOKEN` ([`Principal::Admin`]) or a user's CLI token from the browser
//! login ([`Principal::User`]). Auth is off ([`Principal::Anonymous`]) only while there is no
//! admin token and no account at all (local development).

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use subtle::ConstantTimeEq;
use tower_sessions::Session;
use valerie_types::{CSRF_TOKEN_HEADER, Permission, UserProfile};

use crate::auth::Principal;
use crate::error::AppError;
use crate::state::AppState;

#[derive(Debug)]
pub(crate) enum AuthFailure {
    Unauthorized,
    /// The accounts store failed.
    Internal,
}

/// Resolves `presented` (or its absence) to a principal.
pub(crate) async fn principal(
    state: &AppState,
    presented: Option<&str>,
) -> Result<Principal, AuthFailure> {
    let Some(token) = presented.filter(|t| !t.is_empty()) else {
        let open = state.api_token.is_none()
            && !state.auth.has_users().await.map_err(|e| {
                tracing::error!(error = %e, "reading accounts failed");
                AuthFailure::Internal
            })?;
        return if open {
            Ok(Principal::Anonymous)
        } else {
            Err(AuthFailure::Unauthorized)
        };
    };
    if let Some(admin) = state.api_token.as_deref()
        && bool::from(token.as_bytes().ct_eq(admin.as_bytes()))
    {
        return Ok(Principal::Admin);
    }
    match state.auth.user_for_token(token).await {
        Ok(Some(user)) => Ok(Principal::User(user)),
        Ok(None) => Err(AuthFailure::Unauthorized),
        Err(e) => {
            tracing::error!(error = %e, "checking a token failed");
            Err(AuthFailure::Internal)
        }
    }
}

pub(crate) fn bearer(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// Serializes `profile` as ASCII-safe JSON and saves it in the `tower-sessions` store under
/// [`CSRF_TOKEN_HEADER`].
pub(crate) async fn save_session_csrf(
    session: &Session,
    profile: &UserProfile,
) -> Result<String, AuthFailure> {
    let json = profile.to_header_json();
    session
        .insert(CSRF_TOKEN_HEADER, &json)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "saving x-csrf-token in session failed");
            AuthFailure::Internal
        })?;
    Ok(json)
}

pub(crate) fn csrf_header(json: &str) -> (HeaderName, HeaderValue) {
    let value = HeaderValue::from_str(json).unwrap_or_else(|_| HeaderValue::from_static("{}"));
    (HeaderName::from_static(CSRF_TOKEN_HEADER), value)
}

pub(crate) fn require_permission(caller: &Principal, perm: Permission) -> Result<(), AppError> {
    if caller.has_permission(perm) {
        Ok(())
    } else {
        Err(AppError::ForbiddenReason(format!(
            "missing permission: {perm}"
        )))
    }
}

fn forbidden(msg: &str) -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "error": msg }))).into_response()
}

/// Validates a presented `x-csrf-token` string against the authoritative [`Principal`] profile
/// and (when present) the `tower-sessions` stored value.
fn verify_csrf_value(
    presented: &str,
    expected_profile: &UserProfile,
    stored_csrf: Option<&str>,
) -> Result<(), &'static str> {
    let Ok(parsed) = UserProfile::from_header_json(presented) else {
        return Err("invalid x-csrf-token header");
    };
    if parsed != *expected_profile {
        return Err("x-csrf-token profile mismatch");
    }
    if let Some(stored) = stored_csrf
        && !bool::from(presented.as_bytes().ct_eq(stored.as_bytes()))
    {
        return Err("x-csrf-token mismatch with session");
    }
    Ok(())
}

/// Middleware for `/api/*`: resolves and attaches [`Principal`] from `Authorization: Bearer`
/// (or `?token=` for SSE), or answers 401. If an `x-csrf-token` header is sent, validates it
/// against the authoritative profile.
pub async fn require_token(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let presented = bearer(req.headers())
        .map(str::to_owned)
        .or_else(|| query_param(req.uri().query(), "token"));
    let principal = match principal(&state, presented.as_deref()).await {
        Ok(p) => p,
        Err(AuthFailure::Unauthorized) => {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "missing or invalid token; run `valerie login`",
            )
                .into_response();
        }
        Err(AuthFailure::Internal) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "auth error").into_response();
        }
    };

    if let Some(raw_header) = req.headers().get(CSRF_TOKEN_HEADER) {
        let Ok(raw_csrf) = raw_header.to_str() else {
            return forbidden("invalid x-csrf-token header");
        };
        let expected_profile = principal.profile();
        if let Err(msg) = verify_csrf_value(raw_csrf, &expected_profile, None) {
            return forbidden(msg);
        }
    }

    req.extensions_mut().insert(principal);
    next.run(req).await
}

/// Middleware for dashboard-only `/api/*` routes (`/api/runs*`, `/api/usage`, `/api/auth/logout`):
/// requires an active `tower-sessions` session (`valerie.sid` cookie with stored `x-csrf-token`)
/// AND a matching `x-csrf-token` header (or `?csrf=` query parameter on `GET` SSE `/events`),
/// rejecting direct non-dashboard `/api` access with `403 Forbidden`.
pub async fn require_dashboard_session(req: Request, next: Next) -> Response {
    let Some(principal) = req.extensions().get::<Principal>().cloned() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "missing principal").into_response();
    };
    let Some(session) = req.extensions().get::<Session>().cloned() else {
        return forbidden("dashboard session required; access /api via the dashboard");
    };
    let stored_csrf = match session.get::<String>(CSRF_TOKEN_HEADER).await {
        Ok(Some(v)) if !v.is_empty() => v,
        Ok(_) => {
            return forbidden("dashboard session required; access /api via the dashboard");
        }
        Err(e) => {
            tracing::error!(error = %e, "reading x-csrf-token from session failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "session error").into_response();
        }
    };

    let is_sse = *req.method() == Method::GET && req.uri().path().ends_with("/events");
    let presented_csrf = match req.headers().get(CSRF_TOKEN_HEADER) {
        Some(v) => match v.to_str() {
            Ok(s) => Some(s.to_owned()),
            Err(_) => return forbidden("invalid x-csrf-token header"),
        },
        None if is_sse => query_param(req.uri().query(), "csrf"),
        None => None,
    };
    let Some(presented_csrf) = presented_csrf else {
        return forbidden("missing x-csrf-token header");
    };

    let expected_profile = principal.profile();
    if let Err(msg) = verify_csrf_value(&presented_csrf, &expected_profile, Some(&stored_csrf)) {
        return forbidden(msg);
    }

    next.run(req).await
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    query?
        .split('&')
        .find_map(|pair| pair.strip_prefix(&prefix))
        .map(percent_decode)
}

/// Minimal `%XX` / `+` decoding for the token query parameter.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push(hi << 4 | lo);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_params_from_query() {
        assert_eq!(
            query_param(Some("after=3&token=abc%2Fd"), "token"),
            Some("abc/d".into())
        );
        assert_eq!(
            query_param(Some("token=t&csrf=%7B%22role%22%3A%22admin%22%7D"), "csrf"),
            Some(r#"{"role":"admin"}"#.into())
        );
        assert_eq!(query_param(Some("after=3"), "token"), None);
        assert_eq!(query_param(None, "token"), None);
        assert_eq!(percent_decode("a%2"), "a%2");
    }
}
