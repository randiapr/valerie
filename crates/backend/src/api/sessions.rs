// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Interactive CLI sessions: `POST /api/sessions` opens one (a `runs` row with
//! `source = cli`) and registers it with the gateway; `POST /api/sessions/{id}/finish`
//! records its final status, reports what compression saved, and closes it to further model
//! calls. `POST /api/sessions/{id}/retrieve` returns tool output the gateway shortened.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use jiff::Timestamp;
use valerie_types::{
    CreateSessionRequest, CreateSessionResponse, FinishSessionRequest, FinishSessionResponse,
    RetrieveRequest, RetrieveResponse, RunId, RunSource, RunStatus, SessionEventsRequest,
    SessionEventsResponse, is_project_key, project_key,
};

use super::runs::actor;
use crate::auth::Principal;
use crate::error::AppError;
use crate::memory::Scope;
use crate::runner::IngestError;
use crate::state::AppState;
use crate::storage::RunRecord;

const SESSION_PROMPT: &str = "interactive session";

pub async fn create(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    headers: HeaderMap,
    Json(req): Json<CreateSessionRequest>,
) -> Result<(StatusCode, Json<CreateSessionResponse>), AppError> {
    if req.model.is_some() {
        return Err(AppError::BadRequest(
            "CLI clients cannot choose a model; models are governed by the dashboard per Core SDLC Role".into(),
        ));
    }
    let sdlc_role = caller.sdlc_role();
    let model = state.llm.model_for_role(sdlc_role);
    if !state.llm.model_allowed(&model) {
        return Err(AppError::BadRequest(format!(
            "governed model `{model}` for SDLC role `{sdlc_role}` is not allowed by this backend"
        )));
    }
    match valerie_core::Vendor::of(&model) {
        None => {
            return Err(AppError::BadRequest(format!(
                "governed model `{model}` for SDLC role `{sdlc_role}` is not supported (use a `claude-*` or `gemini-*` model)"
            )));
        }
        // Say so now rather than on the session's first model call.
        Some(v) if !state.llm.serves(v) => {
            return Err(AppError::BadRequest(format!(
                "this backend has no {} key, so governed model `{model}` for SDLC role `{sdlc_role}` can't be used",
                v.name()
            )));
        }
        Some(_) => {}
    }
    // A raw remote URL from another client is normalized here, so credentials in it are never
    // stored; anything else must already be a project key or a local folder id.
    let project = match req.project.filter(|p| !p.trim().is_empty()) {
        None => None,
        Some(p) if is_project_key(&p) || Scope::of(Some(&p), None).is_some() => Some(p),
        Some(p) => Some(project_key(&p).ok_or_else(|| {
            AppError::BadRequest(
                "`project` must be a git remote, a project key or a `local:` folder id".into(),
            )
        })?),
    };
    let record = RunRecord {
        run_id: RunId::new(),
        seq: 0,
        ts: Timestamp::now(),
        status: RunStatus::Running,
        source: RunSource::Cli,
        // A logged-in user is the actor; the self-reported header only fills in for the admin
        // token or when auth is off.
        actor: caller.actor().or_else(|| actor(&headers)),
        prompt: SESSION_PROMPT.to_owned(),
        model: model.clone(),
        workspace: req.workspace,
        repo: project,
        error: None,
    };
    state.store.append_run(record.clone()).await?;
    let run_id = record.run_id;
    let memory = Scope::of(record.repo.as_deref(), record.actor.as_deref())
        .filter(|_| state.memory.enabled())
        .map(|s| s.info());
    state.llm.register(record);
    Ok((
        StatusCode::CREATED,
        Json(CreateSessionResponse {
            run_id,
            model,
            sdlc_role,
            memory,
        }),
    ))
}

pub async fn finish(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Json(req): Json<FinishSessionRequest>,
) -> Result<Json<FinishSessionResponse>, AppError> {
    if !req.status.is_terminal() {
        return Err(AppError::BadRequest(format!(
            "`{}` is not a terminal status",
            req.status
        )));
    }
    // Resume first, so a session opened before a backend restart can still be finished.
    let store = state.store.as_ref();
    let scope = match state.llm.session(id, store).await? {
        Some(s) if !caller.may_use(s.actor.as_deref()) => return Err(AppError::Forbidden),
        Some(s) => Scope::of(s.repo.as_deref(), s.actor.as_deref()),
        None => return Err(not_open(&state, id).await),
    };
    match state.llm.close(id, req.status, req.error, store).await? {
        Some(rtk) => {
            // Make the session's turns searchable for the next one. In the background: a
            // commit rebuilds indexes and the CLI shouldn't wait for it.
            if let Some(scope) = scope {
                let memory = state.memory.clone();
                tokio::spawn(async move { memory.commit(&scope.namespace).await });
            }
            Ok(Json(FinishSessionResponse { rtk }))
        }
        // Closed concurrently (the reaper, or a second finish).
        None => Err(not_open(&state, id).await),
    }
}

/// `POST /api/sessions/{id}/heartbeat`: the CLI is still there. Keeps the session from being
/// closed as abandoned.
pub async fn heartbeat(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
) -> Result<StatusCode, AppError> {
    match state.llm.session(id, state.store.as_ref()).await? {
        Some(s) if !caller.may_use(s.actor.as_deref()) => Err(AppError::Forbidden),
        Some(_) => Ok(StatusCode::NO_CONTENT),
        None => Err(not_open(&state, id).await),
    }
}

/// `POST /api/sessions/{id}/retrieve`: the full text of a tool result the gateway shortened in
/// this session, by the hash its marker names. Counts as a heartbeat.
pub async fn retrieve(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Json(req): Json<RetrieveRequest>,
) -> Result<Json<RetrieveResponse>, AppError> {
    match state.llm.session(id, state.store.as_ref()).await? {
        Some(s) if !caller.may_use(s.actor.as_deref()) => return Err(AppError::Forbidden),
        Some(_) => {}
        None => return Err(not_open(&state, id).await),
    }
    let text = state
        .llm
        .compressor()
        .retrieve(id, &req.hash, req.query.as_deref())
        .await?
        .ok_or(AppError::NotFound)?;
    Ok(Json(RetrieveResponse { text }))
}

/// Most events one upload may carry.
pub const MAX_EVENTS_PER_UPLOAD: usize = 256;

/// `POST /api/sessions/{id}/events`: the CLI's agent events, for live readers and the store.
/// Counts as a heartbeat.
pub async fn events(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Json(req): Json<SessionEventsRequest>,
) -> Result<Json<SessionEventsResponse>, AppError> {
    if req.events.len() > MAX_EVENTS_PER_UPLOAD {
        return Err(AppError::BadRequest(format!(
            "at most {MAX_EVENTS_PER_UPLOAD} events per upload"
        )));
    }
    match state.llm.session(id, state.store.as_ref()).await? {
        Some(s) if !caller.may_use(s.actor.as_deref()) => return Err(AppError::Forbidden),
        Some(_) => {}
        None => return Err(not_open(&state, id).await),
    }
    state
        .runs
        .ingest(id, req.first, req.events)
        .map(Json)
        .map_err(|e| match e {
            IngestError::Refused(_) => AppError::BadRequest(e.to_string()),
            // Closed between the check above and now.
            IngestError::NotLive => AppError::Conflict(e.to_string()),
        })
}

/// 409 for a session that has ended (e.g. closed as abandoned), 404 for an unknown id.
async fn not_open(state: &AppState, id: RunId) -> AppError {
    match state.store.get_run(id).await {
        Ok(Some(run)) => AppError::Conflict(format!("session is already {}", run.status)),
        Ok(None) => AppError::NotFound,
        Err(e) => e.into(),
    }
}
