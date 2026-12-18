// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! User management HTTP API (`/api/users`), restricted to callers with [`Permission::UsersManage`].

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use tower_sessions::Session;
use valerie_types::{
    CreateUserRequest, Permission, ResetUserPasswordRequest, RevokeTokensResponse, Role,
    UpdateUserRequest, UserSummary,
};

use super::auth::{csrf_header, require_permission, save_session_csrf};
use crate::auth::{Principal, normalize_email};
use crate::error::AppError;
use crate::state::AppState;

/// `GET /api/users`: list all built-in accounts sorted by email.
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
) -> Result<Json<Vec<UserSummary>>, AppError> {
    require_permission(&caller, Permission::UsersManage)?;
    let users = state
        .auth
        .list_users()
        .await?
        .into_iter()
        .map(UserSummary::from)
        .collect();
    Ok(Json(users))
}

/// `POST /api/users`: create a new built-in account.
pub async fn create(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Json(req): Json<CreateUserRequest>,
) -> Result<(StatusCode, Json<UserSummary>), AppError> {
    require_permission(&caller, Permission::UsersManage)?;
    let user = state
        .auth
        .add_user_with_roles(
            &req.email,
            &req.name,
            &req.password,
            req.role,
            req.sdlc_role,
        )
        .await?;
    tracing::info!(
        email = %user.email,
        role = %user.role,
        sdlc_role = %user.sdlc_role,
        "created user account"
    );
    Ok((StatusCode::CREATED, Json(UserSummary::from(user))))
}

/// `PATCH /api/users/{email}`: update an account's name, role, and/or disabled state.
pub async fn update(
    State(state): State<AppState>,
    session: Session,
    Extension(caller): Extension<Principal>,
    Path(email): Path<String>,
    Json(req): Json<UpdateUserRequest>,
) -> Result<Response, AppError> {
    require_permission(&caller, Permission::UsersManage)?;
    let target = normalize_email(&email)?;

    if let Principal::User(ref actor) = caller
        && actor.email == target
    {
        if req.disabled == Some(true) {
            return Err(AppError::BadRequest(
                "you cannot disable your own account".into(),
            ));
        }
        if req.role.is_some_and(|role| role != actor.role) {
            return Err(AppError::BadRequest(
                "you cannot change your own role".into(),
            ));
        }
    }

    let Some(existing) = state.auth.get_user(&target).await? else {
        return Err(AppError::NotFound);
    };

    // Prevent locking out an instance without `VALERIE_API_TOKEN` by removing its last active admin.
    let demoting_active_admin = existing.role == Role::Admin
        && !existing.disabled
        && (req.disabled == Some(true) || req.role.is_some_and(|role| role != Role::Admin));
    if demoting_active_admin && state.api_token.is_none() {
        let active_admins = state
            .auth
            .list_users()
            .await?
            .into_iter()
            .filter(|u| u.role == Role::Admin && !u.disabled)
            .count();
        if active_admins <= 1 {
            return Err(AppError::BadRequest(
                "cannot disable or demote the last active admin account".into(),
            ));
        }
    }

    let updated = state
        .auth
        .update_user(
            &target,
            req.name.as_deref(),
            req.role,
            req.sdlc_role,
            req.disabled,
        )
        .await?
        .ok_or(AppError::NotFound)?;
    tracing::info!(
        email = %updated.email,
        role = %updated.role,
        sdlc_role = %updated.sdlc_role,
        disabled = updated.disabled,
        "updated user account"
    );

    // If the caller edited their own profile (e.g. display name), refresh the session's
    // `x-csrf-token` in lockstep so subsequent dashboard requests keep matching.
    if let Principal::User(ref actor) = caller
        && actor.email == updated.email
    {
        let profile = Principal::User(updated.clone()).profile();
        if let Ok(csrf_json) = save_session_csrf(&session, &profile).await {
            return Ok((
                StatusCode::OK,
                [csrf_header(&csrf_json)],
                Json(UserSummary::from(updated)),
            )
                .into_response());
        }
    }

    Ok((StatusCode::OK, Json(UserSummary::from(updated))).into_response())
}

/// `POST /api/users/{email}/reset-password`: set a new password and revoke all existing tokens.
pub async fn reset_password(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(email): Path<String>,
    Json(req): Json<ResetUserPasswordRequest>,
) -> Result<StatusCode, AppError> {
    require_permission(&caller, Permission::UsersManage)?;
    let target = normalize_email(&email)?;
    if !state.auth.set_password(&target, &req.password).await? {
        return Err(AppError::NotFound);
    }
    tracing::info!(email = %target, "reset user password and revoked tokens");
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/users/{email}/tokens/revoke`: revoke all active CLI and dashboard tokens for a user.
pub async fn revoke_tokens(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(email): Path<String>,
) -> Result<Json<RevokeTokensResponse>, AppError> {
    require_permission(&caller, Permission::UsersManage)?;
    let target = normalize_email(&email)?;
    if state.auth.get_user(&target).await?.is_none() {
        return Err(AppError::NotFound);
    }
    let revoked = state.auth.revoke_user_tokens(&target).await?;
    tracing::info!(email = %target, revoked, "revoked user tokens");
    Ok(Json(RevokeTokensResponse { revoked }))
}
