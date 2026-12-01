// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

use axum::extract::{Query, State};
use axum::{Extension, Json};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use valerie_types::{Permission, UsageSummary};

use super::auth::require_permission;
use crate::auth::Principal;
use crate::error::AppError;
use crate::state::AppState;
use crate::storage::UsageQuery;

#[derive(Debug, Deserialize)]
pub struct Params {
    days: Option<i64>,
}

/// Token, cost and rtk-savings totals for the last `days` (default 30). Counts committed
/// data only, so a run that is still active shows up once it finishes.
pub async fn get(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Query(p): Query<Params>,
) -> Result<Json<UsageSummary>, AppError> {
    require_permission(&caller, Permission::UsageRead)?;
    let days = p.days.unwrap_or(30).clamp(1, 366);
    let since = Timestamp::now() - SignedDuration::from_hours(24 * days);
    Ok(Json(state.store.usage(UsageQuery { since }).await?))
}
