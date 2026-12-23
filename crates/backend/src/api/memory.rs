// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! A CLI session's long-term memory: `/api/sessions/{id}/memory/{recall,turns,remember}`.
//! The memory is always the session's project's ([`Scope::of`] its `repo` and actor), and
//! only the session's user (or the admin token) may use it.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use jiff::Timestamp;
use serde::Deserialize;
use valerie_memory::context::{
    ContextRecallRequest, ContextRecallResponse, DEFAULT_LINEAGE_DEPTH, DEFAULT_LINEAGE_LIMIT,
    LineageOptions, LineageResponse, ShortestPathRequest, ShortestPathResponse,
    UpsertContextNodesRequest,
};
use valerie_types::{
    MemoryRecallRequest, MemoryRecallResponse, MemoryTurnRequest, RememberRequest, RunId,
};

use crate::auth::Principal;
use crate::error::AppError;
use crate::memory::{MAX_FACT_CHARS, Origin, Scope, fact_record, turn_records};
use crate::state::AppState;

/// The open session `id`'s memory scope, the name its user's words are attributed to, and the
/// origin stored records are kept with.
async fn scope(
    state: &AppState,
    caller: &Principal,
    id: RunId,
) -> Result<(Scope, String, Origin), AppError> {
    let Some(record) = state.llm.session(id, state.store.as_ref()).await? else {
        return Err(match state.store.get_run(id).await? {
            Some(run) => AppError::Conflict(format!("session is already {}", run.status)),
            None => AppError::NotFound,
        });
    };
    if !caller.may_use(record.actor.as_deref()) {
        return Err(AppError::Forbidden);
    }
    let scope = Scope::of(record.repo.as_deref(), record.actor.as_deref())
        .ok_or_else(|| AppError::BadRequest("this session has no project, so no memory".into()))?;
    let who = match caller {
        Principal::User(u) => u.name.clone(),
        _ => record.actor.clone().unwrap_or_else(|| "Someone".to_owned()),
    };
    let origin = Origin {
        run_id: id,
        actor: record.actor,
    };
    Ok((scope, who, origin))
}

pub async fn recall(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Json(req): Json<MemoryRecallRequest>,
) -> Result<Json<MemoryRecallResponse>, AppError> {
    let (scope, _, _) = scope(&state, &caller, id).await?;
    let own = format!("{id}/");
    Ok(Json(
        state.memory.recall(&scope, &req.query, req.k, &own).await?,
    ))
}

pub async fn turn(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Json(req): Json<MemoryTurnRequest>,
) -> Result<StatusCode, AppError> {
    if req.turn == 0 {
        return Err(AppError::BadRequest("turns are numbered from 1".into()));
    }
    if req.user.trim().is_empty() {
        return Ok(StatusCode::NO_CONTENT);
    }
    let (scope, who, origin) = scope(&state, &caller, id).await?;
    let records = turn_records(
        &id.to_string(),
        req.turn,
        &who,
        &req.user,
        req.assistant.as_deref(),
        Timestamp::now(),
    );
    state.memory.put(&scope, &origin, records).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remember(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Json(req): Json<RememberRequest>,
) -> Result<StatusCode, AppError> {
    let fact = req.text.trim();
    if fact.is_empty() {
        return Err(AppError::BadRequest("nothing to remember".into()));
    }
    if fact.chars().count() > MAX_FACT_CHARS {
        return Err(AppError::BadRequest(format!(
            "a fact is at most {MAX_FACT_CHARS} characters; keep one fact short"
        )));
    }
    let (scope, who, origin) = scope(&state, &caller, id).await?;
    let record = fact_record(
        &id.to_string(),
        &RunId::new().to_string(),
        &who,
        fact,
        Timestamp::now(),
    );
    state.memory.put(&scope, &origin, vec![record]).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub struct LineageParams {
    pub id: String,
    #[serde(default)]
    pub depth: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
}

pub async fn upsert_context_nodes(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Json(req): Json<UpsertContextNodesRequest>,
) -> Result<StatusCode, AppError> {
    let (scope, _, _) = scope(&state, &caller, id).await?;
    state.memory.upsert_context_nodes(&scope, req.nodes).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn recall_context(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Json(req): Json<ContextRecallRequest>,
) -> Result<Json<ContextRecallResponse>, AppError> {
    let (scope, _, _) = scope(&state, &caller, id).await?;
    Ok(Json(state.memory.recall_context(&scope, req).await?))
}

pub async fn context_lineage(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Query(q): Query<LineageParams>,
) -> Result<Json<LineageResponse>, AppError> {
    let (scope, _, _) = scope(&state, &caller, id).await?;
    let options = LineageOptions {
        max_depth: q.depth.unwrap_or(DEFAULT_LINEAGE_DEPTH),
        limit: q.limit.unwrap_or(DEFAULT_LINEAGE_LIMIT),
    };
    state
        .memory
        .context_lineage(&scope, &q.id, options)
        .await?
        .map(Json)
        .ok_or(AppError::NotFound)
}

pub async fn context_shortest_path(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Json(req): Json<ShortestPathRequest>,
) -> Result<Json<ShortestPathResponse>, AppError> {
    let (scope, _, _) = scope(&state, &caller, id).await?;
    Ok(Json(state.memory.context_shortest_path(&scope, req).await?))
}
