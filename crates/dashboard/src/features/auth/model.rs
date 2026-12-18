// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Auth Model: dashboard login, `/api/me` session verification, logout, and `x-csrf-token`
//! JSON profile decoding.

use valerie_types::{DashboardLoginRequest, DashboardLoginResponse, Me, Organization, UserProfile};

use crate::model::error::ApiError;
use crate::model::{http, storage};

/// Authenticated session payload returned by login, setup, or `/api/me`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthResult {
    pub token: String,
    pub csrf_raw: String,
    pub profile: UserProfile,
    pub organization: Option<Organization>,
}

/// Parses the `x-csrf-token` JSON header into a [`UserProfile`], falling back to the response
/// body profile if the header is absent or unparseable.
pub fn parse_csrf_profile(header: Option<&str>, fallback: UserProfile) -> (String, UserProfile) {
    if let Some(raw) = header.filter(|s| !s.trim().is_empty())
        && let Ok(profile) = UserProfile::from_header_json(raw)
    {
        return (raw.to_owned(), profile);
    }
    (fallback.to_header_json(), fallback)
}

/// Rejects unauthenticated / anonymous `/api/me` replies (no `x-csrf-token` header or no real
/// identity) so the dashboard always requires signing in at `/login`.
pub fn require_authenticated_me(
    me: &Me,
    csrf_header: Option<&str>,
) -> Result<(String, UserProfile), ApiError> {
    let is_anonymous = !me.admin && me.email.is_none();
    let Some(raw) = csrf_header.filter(|s| !s.trim().is_empty()) else {
        return Err(ApiError::Unauthorized(Some(
            "Sign in with an account or configure VALERIE_API_TOKEN on the backend.".to_owned(),
        )));
    };
    if is_anonymous {
        return Err(ApiError::Unauthorized(Some(
            "Sign in with an account or configure VALERIE_API_TOKEN on the backend.".to_owned(),
        )));
    }
    let profile = UserProfile::from_header_json(raw)
        .map_err(|_| ApiError::Decode("invalid x-csrf-token header".to_owned()))?;
    Ok((raw.to_owned(), profile))
}

pub async fn login_password(email: &str, password: &str) -> Result<AuthResult, ApiError> {
    let req = DashboardLoginRequest {
        email: email.to_owned(),
        password: password.to_owned(),
    };
    let resp =
        http::post_json_public_with_csrf::<_, DashboardLoginResponse>("/api/auth/login", &req)
            .await?;
    let (csrf_raw, profile) = parse_csrf_profile(resp.csrf_token.as_deref(), resp.body.profile);
    Ok(AuthResult {
        token: resp.body.token,
        csrf_raw,
        profile,
        organization: resp.body.organization,
    })
}

pub async fn login_token(token: &str) -> Result<AuthResult, ApiError> {
    if token.trim().is_empty() {
        return Err(ApiError::Unauthorized(None));
    }
    let resp = http::get_json_with_csrf::<Me>("/api/me", Some(token), false).await?;
    let (csrf_raw, profile) = require_authenticated_me(&resp.body, resp.csrf_token.as_deref())?;
    Ok(AuthResult {
        token: token.to_owned(),
        csrf_raw,
        profile,
        organization: resp.body.organization,
    })
}

pub async fn verify_session() -> Result<AuthResult, ApiError> {
    let token = storage::load_token();
    if token.trim().is_empty() {
        return Err(ApiError::Unauthorized(None));
    }
    let resp = http::get_json_with_csrf::<Me>("/api/me", Some(&token), false).await?;
    let (csrf_raw, profile) = require_authenticated_me(&resp.body, resp.csrf_token.as_deref())?;
    Ok(AuthResult {
        token,
        csrf_raw,
        profile,
        organization: resp.body.organization,
    })
}

pub async fn logout() -> Result<(), ApiError> {
    http::post_empty("/api/auth/logout").await
}

#[cfg(test)]
mod tests {
    use valerie_types::{Permission, Role};

    use super::*;

    #[test]
    fn parses_valid_csrf_header_and_falls_back_on_missing_or_invalid() {
        let header_profile = UserProfile::for_role(
            Some("head@example.com".into()),
            Some("Head".into()),
            Role::Head,
        );
        let raw = header_profile.to_header_json();
        let fallback = UserProfile::for_role(None, None, Role::Member);

        let (got_raw, got_profile) = parse_csrf_profile(Some(&raw), fallback.clone());
        assert_eq!(got_raw, raw);
        assert_eq!(got_profile, header_profile);
        assert!(got_profile.has_permission(Permission::UsageRead));

        let (fb_raw, fb_profile) = parse_csrf_profile(Some("not-json"), fallback.clone());
        assert_eq!(fb_profile, fallback);
        assert_eq!(UserProfile::from_header_json(&fb_raw).unwrap(), fallback);

        let (_, none_profile) = parse_csrf_profile(None, fallback.clone());
        assert_eq!(none_profile, fallback);
    }

    #[test]
    fn rejects_anonymous_or_headerless_me_responses() {
        let anon_me = Me {
            email: None,
            name: None,
            admin: false,
            role: Role::Admin,
            sdlc_role: valerie_types::SdlcRole::Developer,
            permissions: Role::Admin.permissions(),
            organization: None,
        };
        assert!(require_authenticated_me(&anon_me, None).is_err());
        let anon_csrf = UserProfile::for_role(None, None, Role::Admin).to_header_json();
        assert!(require_authenticated_me(&anon_me, Some(&anon_csrf)).is_err());

        let admin_me = Me {
            email: None,
            name: None,
            admin: true,
            role: Role::Admin,
            sdlc_role: valerie_types::SdlcRole::Developer,
            permissions: Role::Admin.permissions(),
            organization: None,
        };
        assert!(require_authenticated_me(&admin_me, None).is_err());
        let (raw, profile) = require_authenticated_me(&admin_me, Some(&anon_csrf)).unwrap();
        assert_eq!(raw, anon_csrf);
        assert_eq!(profile.role, Role::Admin);
    }
}
