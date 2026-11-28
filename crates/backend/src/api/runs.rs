// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use valerie_types::{CreateRunRequest, CreateRunResponse, RunDetail, RunId, RunStatus, RunSummary};

use crate::error::AppError;
use crate::runner::CancelOutcome;
use crate::state::AppState;
use crate::storage::RunQuery;

/// Optional, self-reported caller name recorded on the run (audit aid, not authentication).
const ACTOR_HEADER: &str = "x-valerie-actor";

pub(crate) fn actor(headers: &HeaderMap) -> Option<String> {
    headers
        .get(ACTOR_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().chars().take(64).collect::<String>())
        .filter(|s| !s.is_empty())
}

pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateRunRequest>,
) -> Result<(StatusCode, Json<CreateRunResponse>), AppError> {
    let run_id = state.runs.create(req, actor(&headers)).await?;
    Ok((StatusCode::CREATED, Json(CreateRunResponse { run_id })))
}

#[derive(Debug, Deserialize)]
pub struct ListParams {
    limit: Option<usize>,
    status: Option<String>,
}

pub async fn list(
    State(state): State<AppState>,
    Query(p): Query<ListParams>,
) -> Result<Json<Vec<RunSummary>>, AppError> {
    let status = p
        .status
        .map(|s| s.parse::<RunStatus>())
        .transpose()
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    let limit = p.limit.unwrap_or(50).clamp(1, 500);

    // Active runs come from memory (fresher), the rest from Iceberg.
    let mut runs: Vec<RunSummary> = state
        .runs
        .active_summaries()
        .into_iter()
        .filter(|r| status.is_none_or(|s| r.status == s))
        .collect();
    let seen: HashSet<RunId> = runs.iter().map(|r| r.run_id).collect();
    let stored = state.store.list_runs(RunQuery { limit, status }).await?;
    runs.extend(stored.into_iter().filter(|r| !seen.contains(&r.run_id)));
    runs.sort_by_key(|r| std::cmp::Reverse(r.created_at));
    runs.truncate(limit);
    Ok(Json(runs))
}

pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<RunId>,
) -> Result<Json<RunDetail>, AppError> {
    if let (Some(run), Some(events)) = (state.runs.summary(id), state.runs.events(id, None)) {
        return Ok(Json(RunDetail { run, events }));
    }
    let run = state.store.get_run(id).await?.ok_or(AppError::NotFound)?;
    let events = state.store.events(id, None).await?;
    Ok(Json(RunDetail { run, events }))
}

pub async fn cancel(
    State(state): State<AppState>,
    Path(id): Path<RunId>,
) -> Result<StatusCode, AppError> {
    let conflict = |status| AppError::Conflict(format!("run is already {status}"));
    match state.runs.cancel(id) {
        CancelOutcome::Cancelling => Ok(StatusCode::ACCEPTED),
        // Answer from memory: until its final flush lands, the store doesn't have it.
        CancelOutcome::Finished(status) => Err(conflict(status)),
        CancelOutcome::Interactive => Err(AppError::Conflict(
            "this is an interactive CLI session; it is stopped from its terminal".into(),
        )),
        CancelOutcome::NotActive => match state.store.get_run(id).await? {
            Some(run) => Err(conflict(run.status)),
            None => Err(AppError::NotFound),
        },
    }
}
