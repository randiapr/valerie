// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Run Detail Model: HTTP calls, SSE URL/payload helpers, and cancellable `EventSource` stream.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt;
use futures::channel::oneshot;
use futures::future::{Either, select};
use gloo_net::eventsource::futures::EventSource;
use leptos::task::spawn_local;
use valerie_types::{RunDetail, RunEvent, RunId};

use crate::model::error::ApiError;
use crate::model::{http, storage};

pub fn run_url(id: RunId) -> String {
    format!("/api/runs/{id}")
}

pub fn cancel_url(id: RunId) -> String {
    format!("/api/runs/{id}/cancel")
}

/// SSE endpoint URL. `EventSource` cannot attach custom headers, so the bearer token and
/// `x-csrf-token` go in query parameters (`?token=...&csrf=...`) alongside the browser's
/// same-origin `valerie.sid` session cookie.
pub fn events_url(id: RunId, token: &str, csrf: Option<&str>) -> String {
    let mut params = Vec::new();
    if !token.is_empty() {
        params.push(format!("token={}", storage::encode_query_value(token)));
    }
    if let Some(csrf) = csrf.filter(|s| !s.is_empty()) {
        params.push(format!("csrf={}", storage::encode_query_value(csrf)));
    }
    if params.is_empty() {
        format!("/api/runs/{id}/events")
    } else {
        format!("/api/runs/{id}/events?{}", params.join("&"))
    }
}

pub fn parse_run_event(data: &str) -> Option<RunEvent> {
    serde_json::from_str::<RunEvent>(data).ok()
}

pub async fn get_run(id: RunId) -> Result<RunDetail, ApiError> {
    http::get_json(&run_url(id)).await
}

pub async fn cancel_run(id: RunId) -> Result<(), ApiError> {
    http::post_empty(&cancel_url(id)).await
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamMessage {
    Event(RunEvent),
    ClosedWithError(String),
    Ended,
}

/// Cancels an active SSE stream immediately, waking its receive loop and closing the
/// underlying browser `EventSource`.
pub struct StreamCancel {
    cancelled: Arc<AtomicBool>,
    tx: Option<oneshot::Sender<()>>,
}

impl StreamCancel {
    pub fn cancel(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for StreamCancel {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn open_event_stream(id: RunId, on_message: impl Fn(StreamMessage) + 'static) -> StreamCancel {
    let cancelled = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = oneshot::channel::<()>();
    let url = events_url(
        id,
        &storage::load_token(),
        storage::load_csrf_token().as_deref(),
    );
    let flag = cancelled.clone();

    spawn_local(async move {
        let mut es = match EventSource::new(&url) {
            Ok(es) => es,
            Err(e) => {
                if !flag.load(Ordering::Relaxed) {
                    on_message(StreamMessage::ClosedWithError(format!(
                        "event stream: {e:?}"
                    )));
                }
                return;
            }
        };
        let (Ok(mut items), Ok(mut end)) = (es.subscribe("run_event"), es.subscribe("end")) else {
            es.close();
            if !flag.load(Ordering::Relaxed) {
                on_message(StreamMessage::Ended);
            }
            return;
        };

        loop {
            let next_event = select(items.next(), end.next());
            match select(next_event, &mut rx).await {
                Either::Right(_) => break,
                Either::Left((Either::Left((Some(Ok((_, msg))), _)), _)) => {
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(data) = msg.data().as_string()
                        && let Some(ev) = parse_run_event(&data)
                    {
                        on_message(StreamMessage::Event(ev));
                    }
                }
                Either::Left((Either::Left((Some(Err(_)), _)), _)) => {
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    if matches!(es.state(), gloo_net::eventsource::State::Closed) {
                        on_message(StreamMessage::ClosedWithError(
                            "event stream closed (check your session)".to_owned(),
                        ));
                        break;
                    }
                }
                Either::Left((Either::Right(_), _))
                | Either::Left((Either::Left((None, _)), _)) => {
                    if !flag.load(Ordering::Relaxed) {
                        on_message(StreamMessage::Ended);
                    }
                    break;
                }
            }
        }
        es.close();
    });

    StreamCancel {
        cancelled,
        tx: Some(tx),
    }
}

#[cfg(test)]
mod tests {
    use jiff::{civil::datetime, tz::Offset};
    use valerie_types::{AgentEvent, RunStatus};

    use super::*;

    fn nil_id() -> RunId {
        "00000000-0000-0000-0000-000000000000".parse().unwrap()
    }

    #[test]
    fn builds_events_url_with_optional_encoded_token_and_csrf() {
        let id = nil_id();
        assert_eq!(
            events_url(id, "", None),
            "/api/runs/00000000-0000-0000-0000-000000000000/events"
        );
        assert_eq!(
            events_url(id, "vlr_a+b/c=1", None),
            "/api/runs/00000000-0000-0000-0000-000000000000/events?token=vlr_a%2Bb%2Fc%3D1"
        );
        assert_eq!(
            events_url(id, "", Some(r#"{"role":"admin"}"#)),
            "/api/runs/00000000-0000-0000-0000-000000000000/events?csrf=%7B%22role%22%3A%22admin%22%7D"
        );
        assert_eq!(
            events_url(id, "vlr_1", Some(r#"{"role":"lead"}"#)),
            "/api/runs/00000000-0000-0000-0000-000000000000/events?token=vlr_1&csrf=%7B%22role%22%3A%22lead%22%7D"
        );
    }

    #[test]
    fn parses_valid_run_event_json_and_ignores_invalid() {
        let ev = RunEvent {
            run_id: nil_id(),
            seq: 4,
            ts: Offset::UTC
                .to_timestamp(datetime(2026, 11, 30, 12, 0, 0, 0))
                .unwrap(),
            event: AgentEvent::Status {
                status: RunStatus::Running,
                error: None,
            },
        };
        let raw = serde_json::to_string(&ev).unwrap();
        assert_eq!(parse_run_event(&raw), Some(ev));
        assert_eq!(parse_run_event("not json"), None);
    }
}
