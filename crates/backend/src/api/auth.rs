// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Who a request is from. `/api/*` takes `Authorization: Bearer <token>` (or `?token=`, since
//! `EventSource` can't set headers); the model gateway takes `x-api-key`. A token is either the
//! shared `VALERIE_API_TOKEN` ([`Principal::Admin`]) or a user's CLI token from the browser
//! login ([`Principal::User`]). Auth is off ([`Principal::Anonymous`]) only while there is no
//! admin token and no account at all (local development).

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

use crate::auth::Principal;
use crate::state::AppState;

#[derive(Debug)]
pub(crate) enum AuthFailure {
    Unauthorized,
    /// The accounts database failed.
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

/// Middleware for `/api/*`: attaches the [`Principal`] to the request, or answers 401.
pub async fn require_token(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let presented = bearer(req.headers())
        .map(str::to_owned)
        .or_else(|| query_token(req.uri().query()));
    match principal(&state, presented.as_deref()).await {
        Ok(p) => {
            req.extensions_mut().insert(p);
            next.run(req).await
        }
        Err(AuthFailure::Unauthorized) => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "missing or invalid token; run `valerie login`",
        )
            .into_response(),
        Err(AuthFailure::Internal) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "auth error").into_response()
        }
    }
}

fn query_token(query: Option<&str>) -> Option<String> {
    query?
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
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
    fn reads_token_from_query() {
        assert_eq!(
            query_token(Some("after=3&token=abc%2Fd")),
            Some("abc/d".into())
        );
        assert_eq!(query_token(Some("after=3")), None);
        assert_eq!(query_token(None), None);
        assert_eq!(percent_decode("a%2"), "a%2");
    }
}
