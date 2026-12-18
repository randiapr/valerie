// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Users Model: HTTP API calls and pure validation/URL helpers for `/api/users`.

use valerie_types::{
    CreateUserRequest, ResetUserPasswordRequest, RevokeTokensResponse, Role, SdlcRole,
    UpdateUserRequest, UserSummary,
};

use crate::model::error::ApiError;
use crate::model::http;

pub const MIN_PASSWORD_LEN: usize = 12;

/// Percent-encodes an email address for safe inclusion in a URL path segment.
pub fn encode_path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 8);
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

pub fn user_path(email: &str) -> String {
    format!("/api/users/{}", encode_path_segment(email))
}

pub fn validate_create_user(
    email: &str,
    name: &str,
    password: &str,
    confirm: &str,
    role: Role,
    sdlc_role: SdlcRole,
) -> Result<CreateUserRequest, String> {
    let email = email.trim().to_owned();
    let name = name.trim().to_owned();
    if name.is_empty() || email.is_empty() {
        return Err("Enter both name and email.".to_owned());
    }
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!(
            "Password must be at least {MIN_PASSWORD_LEN} characters."
        ));
    }
    if password != confirm {
        return Err("Passwords do not match.".to_owned());
    }
    Ok(CreateUserRequest {
        email,
        name,
        password: password.to_owned(),
        role,
        sdlc_role,
    })
}

pub fn validate_password_reset(
    password: &str,
    confirm: &str,
) -> Result<ResetUserPasswordRequest, String> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!(
            "Password must be at least {MIN_PASSWORD_LEN} characters."
        ));
    }
    if password != confirm {
        return Err("Passwords do not match.".to_owned());
    }
    Ok(ResetUserPasswordRequest {
        password: password.to_owned(),
    })
}

pub async fn list_users() -> Result<Vec<UserSummary>, ApiError> {
    http::get_json("/api/users").await
}

pub async fn create_user(req: &CreateUserRequest) -> Result<UserSummary, ApiError> {
    http::post_json("/api/users", req).await
}

pub async fn update_user(
    email: &str,
    req: &UpdateUserRequest,
) -> Result<(UserSummary, Option<String>), ApiError> {
    let resp = http::patch_json_with_csrf(&user_path(email), req).await?;
    Ok((resp.body, resp.csrf_token))
}

pub async fn reset_password(email: &str, req: &ResetUserPasswordRequest) -> Result<(), ApiError> {
    let path = format!("{}/reset-password", user_path(email));
    http::post_json_empty(&path, req).await
}

pub async fn revoke_tokens(email: &str) -> Result<RevokeTokensResponse, ApiError> {
    let path = format!("{}/tokens/revoke", user_path(email));
    http::post_empty_json(&path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_email_path_segments() {
        assert_eq!(
            user_path("alice+dev@example.com"),
            "/api/users/alice%2Bdev%40example.com"
        );
    }

    #[test]
    fn validates_create_and_password_reset_forms() {
        assert!(
            validate_create_user(
                "",
                "Alice",
                "long enough password",
                "long enough password",
                Role::Member,
                SdlcRole::Developer,
            )
            .is_err()
        );
        assert!(
            validate_create_user(
                "a@x.com",
                " ",
                "long enough password",
                "long enough password",
                Role::Member,
                SdlcRole::Developer,
            )
            .is_err()
        );
        assert!(
            validate_create_user(
                "a@x.com",
                "Alice",
                "short",
                "short",
                Role::Member,
                SdlcRole::Developer,
            )
            .is_err()
        );
        assert!(
            validate_create_user(
                "a@x.com",
                "Alice",
                "long enough password",
                "mismatch long pass!",
                Role::Member,
                SdlcRole::Developer,
            )
            .is_err()
        );

        let req = validate_create_user(
            " alice@example.com ",
            " Alice ",
            "long enough password",
            "long enough password",
            Role::Lead,
            SdlcRole::Architect,
        )
        .unwrap();
        assert_eq!(req.email, "alice@example.com");
        assert_eq!(req.name, "Alice");
        assert_eq!(req.role, Role::Lead);
        assert_eq!(req.sdlc_role, SdlcRole::Architect);

        assert!(validate_password_reset("short", "short").is_err());
        assert!(validate_password_reset("long enough password", "other long password").is_err());
        assert_eq!(
            validate_password_reset("long enough password", "long enough password")
                .unwrap()
                .password,
            "long enough password"
        );
    }
}
