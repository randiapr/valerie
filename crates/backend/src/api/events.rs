// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! `GET /api/runs/{id}/events` as Server-Sent Events: replays what happened so far, then
//! streams live events until the run reaches a terminal status. Each SSE `id` is the event's
//! `seq`, so a reconnecting `EventSource` resumes via `Last-Event-ID`.

use std::convert::Infallible;
use std::time::Duration;

use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures::Stream;
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;
use valerie_types::{AgentEvent, Permission, RunEvent, RunId};

use super::auth::require_permission;
use crate::auth::Principal;
use crate::error::AppError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct Params {
    after: Option<u64>,
}

fn to_sse(ev: &RunEvent) -> Event {
    Event::default()
        .id(ev.seq.to_string())
        .event("run_event")
        .json_data(ev)
        .unwrap_or_else(|_| Event::default().comment("unserializable event"))
}

fn is_terminal(ev: &RunEvent) -> bool {
    matches!(&ev.event, AgentEvent::Status { status, .. } if status.is_terminal())
}

pub async fn stream(
    State(state): State<AppState>,
    Extension(caller): Extension<Principal>,
    Path(id): Path<RunId>,
    Query(p): Query<Params>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, AppError> {
    require_permission(&caller, Permission::RunsRead)?;
    let resume = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let after = resume.or(p.after);

    let live = state.runs.subscribe(id, after);
    let stored = match live {
        Some(_) => None,
        None => {
            if state.store.get_run(id).await?.is_none() {
                return Err(AppError::NotFound);
            }
            Some(state.store.events(id, after).await?)
        }
    };

    let runs = state.runs.clone();
    let stream = async_stream::stream! {
        if let Some(events) = stored {
            for ev in &events {
                yield Ok(to_sse(ev));
            }
            yield Ok(Event::default().event("end").data("{}"));
            return;
        }
        let Some((replay, mut rx)) = live else { return };
        let mut last = after;
        for ev in &replay {
            last = Some(ev.seq);
            yield Ok(to_sse(ev));
            if is_terminal(ev) {
                yield Ok(Event::default().event("end").data("{}"));
                return;
            }
        }
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    if last.is_some_and(|l| ev.seq <= l) {
                        continue;
                    }
                    last = Some(ev.seq);
                    yield Ok(to_sse(&ev));
                    if is_terminal(&ev) {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    // Slow client: catch up from the hub's log.
                    for ev in runs.events(id, last).unwrap_or_default() {
                        last = Some(ev.seq);
                        let done = is_terminal(&ev);
                        yield Ok(to_sse(&ev));
                        if done {
                            yield Ok(Event::default().event("end").data("{}"));
                            return;
                        }
                    }
                }
                Err(RecvError::Closed) => break,
            }
        }
        yield Ok(Event::default().event("end").data("{}"));
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}
