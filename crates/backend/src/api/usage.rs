// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

use axum::Json;
use axum::extract::{Query, State};
use chrono::{Duration, Utc};
use serde::Deserialize;
use valerie_types::UsageSummary;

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
    Query(p): Query<Params>,
) -> Result<Json<UsageSummary>, AppError> {
    let days = p.days.unwrap_or(30).clamp(1, 366);
    let since = Utc::now() - Duration::days(days);
    Ok(Json(state.store.usage(UsageQuery { since }).await?))
}
