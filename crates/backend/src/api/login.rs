// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Browser login for the CLI (sequence step 3), built-in accounts.
//!
//! 1. The CLI listens on a loopback port, opens
//!    `GET /auth/cli/authorize?port&state&code_challenge&code_challenge_method=S256`.
//! 2. The user signs in on that page; `POST /auth/cli/authorize` checks the password and
//!    redirects only to `http://127.0.0.1:<port>/callback?code&state`.
//! 3. The CLI checks `state` and trades the code plus its PKCE verifier for a token at
//!    `POST /auth/cli/token`. `DELETE /auth/cli/token` revokes the presented token.

use axum::Form;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use tower_sessions::Session;
use valerie_types::{
    AuthSetupStatus, CliTokenRequest, CliTokenResponse, DashboardLoginRequest,
    DashboardLoginResponse, InitAdminRequest, Me, Role,
};

use super::auth::{bearer, csrf_header, save_session_csrf};
use crate::auth::{AuthError, DEFAULT_TOKEN_TTL, Principal, normalize_email, secret};
use crate::state::AppState;

const MAX_STATE_LEN: usize = 128;

/// The browser-facing parameters, shared by the page and its form.
#[derive(Debug, Deserialize)]
pub struct Authorize {
    port: u16,
    state: String,
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: Option<String>,
}

impl Authorize {
    fn check(&self) -> Result<(), &'static str> {
        if self.port < 1024 {
            return Err("invalid callback port");
        }
        let state_ok = (1..=MAX_STATE_LEN).contains(&self.state.len())
            && self
                .state
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !state_ok {
            return Err("invalid state");
        }
        if !secret::valid_challenge(&self.code_challenge) {
            return Err("invalid code challenge");
        }
        if self
            .code_challenge_method
            .as_deref()
            .is_some_and(|m| m != "S256")
        {
            return Err("only S256 code challenges are supported");
        }
        Ok(())
    }
}

/// The sign-in form. Not `#[serde(flatten)]`-ed over [`Authorize`]: flatten buffers form values
/// as strings, and `port` then fails to parse.
#[derive(Debug, Deserialize)]
pub struct SignIn {
    email: String,
    password: String,
    port: u16,
    state: String,
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: Option<String>,
}

impl SignIn {
    fn split(self) -> (String, String, Authorize) {
        let authorize = Authorize {
            port: self.port,
            state: self.state,
            code_challenge: self.code_challenge,
            code_challenge_method: self.code_challenge_method,
        };
        (self.email, self.password, authorize)
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The sign-in page. No scripts, no external resources, never framed or cached. `callback` is
/// the CLI's loopback port: browsers apply `form-action` to the redirect after a submit, so the
/// one origin the sign-in may redirect to has to be allowed.
fn page(status: StatusCode, callback: Option<u16>, body: &str) -> Response {
    let form_action = callback.map_or("'self'".to_owned(), |port| {
        format!("'self' http://127.0.0.1:{port}")
    });
    let csp = format!(
        "default-src 'none'; style-src 'unsafe-inline'; form-action {form_action}; \
         frame-ancestors 'none'; base-uri 'none'"
    );
    let html = format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>Sign in to valerie</title><style>\
         body{{font:16px/1.5 system-ui,sans-serif;max-width:22rem;margin:4rem auto;padding:0 1rem;color:#1f2328}}\
         h1{{font-size:1.4rem}}label{{display:block;margin:.8rem 0 .2rem}}\
         input{{width:100%;box-sizing:border-box;padding:.5rem;font:inherit}}\
         button{{margin-top:1.2rem;width:100%;padding:.6rem;font:inherit;cursor:pointer}}\
         .err{{color:#b42318}}.muted{{color:#59636e;font-size:.9rem}}\
         @media (prefers-color-scheme:dark){{body{{background:#0d1117;color:#e6edf3}}.muted{{color:#9198a1}}}}\
         </style></head><body>{body}</body></html>"
    );
    (
        status,
        [
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        [(header::CONTENT_SECURITY_POLICY, csp)],
        Html(html),
    )
        .into_response()
}

fn form(a: &Authorize, email: &str, error: Option<&str>) -> String {
    let error = error.map_or(String::new(), |e| format!("<p class=err>{}</p>", escape(e)));
    format!(
        "<h1>Sign in to valerie</h1>\
         <p class=muted>to authorize the valerie CLI on this computer.</p>{error}\
         <form method=post action=/auth/cli/authorize>\
         <input type=hidden name=port value=\"{port}\">\
         <input type=hidden name=state value=\"{state}\">\
         <input type=hidden name=code_challenge value=\"{challenge}\">\
         <input type=hidden name=code_challenge_method value=S256>\
         <label for=email>Email</label>\
         <input id=email name=email type=email autocomplete=username required value=\"{email}\">\
         <label for=password>Password</label>\
         <input id=password name=password type=password autocomplete=current-password required>\
         <button type=submit>Sign in</button></form>\
         <p class=muted>Didn't run <code>valerie</code> just now? Close this page.</p>",
        port = a.port,
        state = escape(&a.state),
        challenge = escape(&a.code_challenge),
        email = escape(email),
    )
}

fn bad_request(message: &str) -> Response {
    page(
        StatusCode::BAD_REQUEST,
        None,
        &format!(
            "<h1>Can't sign in</h1><p class=err>{}</p><p class=muted>Run <code>valerie login</code> again.</p>",
            escape(message)
        ),
    )
}

pub async fn authorize_page(Query(a): Query<Authorize>) -> Response {
    if let Err(e) = a.check() {
        return bad_request(e);
    }
    page(StatusCode::OK, Some(a.port), &form(&a, "", None))
}

pub async fn authorize(State(state): State<AppState>, Form(f): Form<SignIn>) -> Response {
    let (email, password, a) = f.split();
    if let Err(e) = a.check() {
        return bad_request(e);
    }
    let key = normalize_email(&email).unwrap_or_else(|_| email.trim().to_lowercase());
    if let Some(wait) = state.login.locked_for(&key) {
        let message = format!(
            "Too many failed sign-ins. Try again in {} seconds.",
            wait.as_secs().max(1)
        );
        return page(
            StatusCode::TOO_MANY_REQUESTS,
            Some(a.port),
            &form(&a, &email, Some(&message)),
        );
    }
    let user = match state.auth.check_password(&email, &password).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            state.login.failed(&key);
            tracing::info!(email = %key, "failed sign-in");
            return page(
                StatusCode::UNAUTHORIZED,
                Some(a.port),
                &form(&a, &email, Some("Wrong email or password.")),
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "sign-in failed");
            return page(
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                "<p class=err>Sign-in failed.</p>",
            );
        }
    };
    state.login.succeeded(&key);
    match state
        .auth
        .create_code(&user, &a.code_challenge, a.port)
        .await
    {
        Ok(code) => {
            tracing::info!(email = %user.email, "signed in for a CLI login");
            Redirect::to(&format!(
                "http://127.0.0.1:{}/callback?code={code}&state={}",
                a.port, a.state
            ))
            .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "creating a login code failed");
            page(
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                "<p class=err>Sign-in failed.</p>",
            )
        }
    }
}

pub async fn token(State(state): State<AppState>, Json(req): Json<CliTokenRequest>) -> Response {
    let user = match state
        .auth
        .redeem_code(&req.code, &req.code_verifier, req.port)
        .await
    {
        Ok(Some(user)) => user,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid, expired or used login code"})),
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(error = %e, "redeeming a login code failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let label = req.label.as_deref().unwrap_or("cli");
    match state
        .auth
        .issue_token(&user, label, DEFAULT_TOKEN_TTL)
        .await
    {
        Ok((token, expires_at)) => Json(CliTokenResponse {
            token,
            email: user.email,
            name: user.name,
            expires_at,
        })
        .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "issuing a token failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Revokes the token the request is made with (`valerie logout`).
pub async fn revoke(State(state): State<AppState>, headers: HeaderMap) -> StatusCode {
    let Some(token) = bearer(&headers) else {
        return StatusCode::UNAUTHORIZED;
    };
    match state.auth.revoke_token(token).await {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::UNAUTHORIZED,
        Err(e) => {
            tracing::error!(error = %e, "revoking a token failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

/// `GET /api/auth/setup`: whether first-run organization & administrator initialization is
/// available, along with any already-configured organization metadata. Only open when neither
/// `VALERIE_API_TOKEN` nor any built-in account exists yet.
pub async fn setup_status(State(state): State<AppState>) -> Response {
    let needs_setup = if state.api_token.is_some() {
        false
    } else {
        match state.auth.has_users().await {
            Ok(has) => !has,
            Err(e) => {
                tracing::error!(error = %e, "checking setup status failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": "auth error" })),
                )
                    .into_response();
            }
        }
    };
    let organization = match state.auth.organization().await {
        Ok(org) => org,
        Err(e) => {
            tracing::error!(error = %e, "reading organization metadata failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "auth error" })),
            )
                .into_response();
        }
    };
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(AuthSetupStatus {
            needs_setup,
            organization,
        }),
    )
        .into_response()
}

/// `POST /api/auth/setup`: initialize the organization and first administrator account when no
/// accounts and no `VALERIE_API_TOKEN` exist yet, and immediately sign the new admin into a
/// dashboard session.
pub async fn setup_init_admin(
    State(state): State<AppState>,
    session: Session,
    Json(req): Json<InitAdminRequest>,
) -> Response {
    if state.api_token.is_some() {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": "initial admin setup is not available" })),
        )
            .into_response();
    }
    let (user, organization) = match state
        .auth
        .init_first_admin_and_org(
            &req.organization_name,
            req.organization_slug.as_deref(),
            &req.email,
            &req.name,
            &req.password,
        )
        .await
    {
        Ok(pair) => pair,
        Err(AuthError::Invalid(msg)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response();
        }
        Err(AuthError::AlreadyInitialized | AuthError::AlreadyExists(_)) => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "error": "initial admin setup is already complete" })),
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(error = %e, "initializing organization and first admin failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "setup failed" })),
            )
                .into_response();
        }
    };
    tracing::info!(
        email = %user.email,
        organization = %organization.name,
        slug = %organization.slug,
        "initialized organization and first admin account"
    );

    let (token, expires_at) = match state
        .auth
        .issue_token(&user, "dashboard", DEFAULT_TOKEN_TTL)
        .await
    {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(error = %e, "issuing initial admin dashboard token failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "setup failed" })),
            )
                .into_response();
        }
    };

    let profile = Principal::User(user).profile();
    if let Err(e) = session.cycle_id().await {
        tracing::error!(error = %e, "cycling session id failed");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let Ok(csrf_json) = save_session_csrf(&session, &profile).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        StatusCode::CREATED,
        [
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            csrf_header(&csrf_json),
        ],
        Json(DashboardLoginResponse {
            token,
            profile,
            expires_at,
            organization: Some(organization),
        }),
    )
        .into_response()
}

/// `POST /api/auth/login`: dashboard email + password login. Saves `x-csrf-token` (JSON user
/// profile with permissions) in `tower-sessions` and returns it in the `x-csrf-token` header.
pub async fn dashboard_login(
    State(state): State<AppState>,
    session: Session,
    Json(req): Json<DashboardLoginRequest>,
) -> Response {
    let key = normalize_email(&req.email).unwrap_or_else(|_| req.email.trim().to_lowercase());
    if let Some(wait) = state.login.locked_for(&key) {
        let message = format!(
            "Too many failed sign-ins. Try again in {} seconds.",
            wait.as_secs().max(1)
        );
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({ "error": message })),
        )
            .into_response();
    }
    let user = match state.auth.check_password(&req.email, &req.password).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            state.login.failed(&key);
            tracing::info!(email = %key, "failed dashboard sign-in");
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "Wrong email or password." })),
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(error = %e, "dashboard sign-in failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "sign-in failed" })),
            )
                .into_response();
        }
    };
    state.login.succeeded(&key);
    let (token, expires_at) = match state
        .auth
        .issue_token(&user, "dashboard", DEFAULT_TOKEN_TTL)
        .await
    {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(error = %e, "issuing dashboard token failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "sign-in failed" })),
            )
                .into_response();
        }
    };

    let profile = Principal::User(user).profile();
    if let Err(e) = session.cycle_id().await {
        tracing::error!(error = %e, "cycling session id failed");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let Ok(csrf_json) = save_session_csrf(&session, &profile).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let organization = state.auth.organization().await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "reading organization metadata failed");
        None
    });
    (
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            csrf_header(&csrf_json),
        ],
        Json(DashboardLoginResponse {
            token,
            profile,
            expires_at,
            organization,
        }),
    )
        .into_response()
}

/// `POST /api/auth/logout`: flushes the `tower-sessions` CSRF state and revokes any `vlr_` token.
pub async fn dashboard_logout(
    State(state): State<AppState>,
    session: Session,
    headers: HeaderMap,
) -> StatusCode {
    if let Err(e) = session.flush().await {
        tracing::warn!(error = %e, "flushing dashboard session failed");
    }
    if let Some(token) = bearer(&headers).filter(|t| t.starts_with("vlr_"))
        && let Err(e) = state.auth.revoke_token(token).await
    {
        tracing::error!(error = %e, "revoking dashboard token failed");
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    StatusCode::NO_CONTENT
}

/// `GET /api/me`. For authenticated principals (`Admin` or `User`), saves/refreshes
/// `x-csrf-token` in `tower-sessions` and returns it as a response header. `Anonymous` (auth
/// off) never establishes a dashboard session.
pub async fn me(
    State(state): State<AppState>,
    session: Session,
    axum::Extension(p): axum::Extension<Principal>,
) -> Response {
    let organization = state.auth.organization().await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "reading organization metadata failed");
        None
    });
    if matches!(p, Principal::Anonymous) {
        let profile = p.profile();
        return (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(Me {
                email: None,
                name: None,
                admin: false,
                role: profile.role,
                sdlc_role: profile.sdlc_role,
                permissions: profile.permissions,
                organization,
            }),
        )
            .into_response();
    }

    let profile = p.profile();
    let Ok(csrf_json) = save_session_csrf(&session, &profile).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let body = match p {
        Principal::User(u) => Me {
            email: Some(u.email),
            name: Some(u.name),
            admin: u.role == Role::Admin,
            role: profile.role,
            sdlc_role: profile.sdlc_role,
            permissions: profile.permissions,
            organization,
        },
        Principal::Admin => Me {
            email: None,
            name: None,
            admin: true,
            role: profile.role,
            sdlc_role: profile.sdlc_role,
            permissions: profile.permissions,
            organization,
        },
        Principal::Anonymous => unreachable!(),
    };
    (
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            csrf_header(&csrf_json),
        ],
        Json(body),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(port: u16, state: &str, challenge: &str) -> Authorize {
        Authorize {
            port,
            state: state.into(),
            code_challenge: challenge.into(),
            code_challenge_method: Some("S256".into()),
        }
    }

    #[test]
    fn validates_browser_parameters() {
        let challenge = secret::pkce_challenge("verifier");
        assert!(a(50000, "abc_DEF-1", &challenge).check().is_ok());
        assert!(a(80, "abc", &challenge).check().is_err(), "privileged port");
        assert!(
            a(50000, "a b", &challenge).check().is_err(),
            "state charset"
        );
        assert!(a(50000, "", &challenge).check().is_err());
        assert!(a(50000, &"x".repeat(129), &challenge).check().is_err());
        assert!(a(50000, "abc", "short").check().is_err());
        let mut plain = a(50000, "abc", &challenge);
        plain.code_challenge_method = Some("plain".into());
        assert!(plain.check().is_err());
    }

    #[test]
    fn escapes_echoed_values() {
        let html = form(
            &a(50000, "abc", &secret::pkce_challenge("v")),
            "\"><script>",
            Some("<b>"),
        );
        assert!(!html.contains("<script>") && html.contains("&quot;&gt;&lt;script&gt;"));
        assert!(html.contains("&lt;b&gt;"));
    }
}
