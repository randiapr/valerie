// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Sends a session's agent events to the backend, so the dashboard and `valerie runs follow`
//! show it live and the run history keeps it (sequence step 5 seen from elsewhere).
//!
//! Events are batched (up to [`MAX_BATCH`], or what arrives within [`LINGER`]) and posted
//! with the count sent before them, so a retried batch never duplicates events. Transient
//! failures are retried; a batch the backend refuses is dropped. One warning at most, and
//! the session itself never waits on this, except [`Uploader::flush`] before it finishes.

use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use valerie_core::EventSink;
use valerie_types::{AgentEvent, RunId, SessionEventsRequest};

use crate::client::{Client, UploadError};
use crate::redact;

const MAX_BATCH: usize = 64;
const LINGER: Duration = Duration::from_millis(200);
/// Tool output kept per event, in bytes; the backend clips to the same.
const MAX_OUTPUT: usize = 64 * 1024;
const RETRIES: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(3),
];

enum Msg {
    Event(AgentEvent),
    Flush(oneshot::Sender<()>),
}

#[derive(Clone)]
pub struct UploadSender {
    tx: mpsc::UnboundedSender<Msg>,
}

impl UploadSender {
    pub fn send(&self, event: AgentEvent) {
        let _ = self.tx.send(Msg::Event(clip(event)));
    }
}

pub struct Uploader {
    tx: mpsc::UnboundedSender<Msg>,
    _task: JoinHandle<()>,
}

impl Uploader {
    pub fn start(client: Client, run_id: RunId) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            _task: tokio::spawn(run(client, run_id, rx)),
        }
    }

    pub fn sender(&self) -> UploadSender {
        UploadSender {
            tx: self.tx.clone(),
        }
    }

    pub fn send(&self, event: AgentEvent) {
        let _ = self.tx.send(Msg::Event(clip(event)));
    }

    /// Waits up to `wait` for everything sent so far to be uploaded (or given up on).
    pub async fn flush(&self, wait: Duration) {
        let (ack, done) = oneshot::channel();
        if self.tx.send(Msg::Flush(ack)).is_ok() {
            let _ = tokio::time::timeout(wait, done).await;
        }
    }
}

fn clip(event: AgentEvent) -> AgentEvent {
    match event {
        AgentEvent::ToolResult {
            call_id,
            name,
            output,
            is_error,
            exit_code,
            rewritten,
        } if output.len() > MAX_OUTPUT => {
            let mut at = MAX_OUTPUT;
            while !output.is_char_boundary(at) {
                at -= 1;
            }
            let rest = output.len() - at;
            AgentEvent::ToolResult {
                call_id,
                name,
                output: format!("{}\n… [{rest} more bytes not recorded]", &output[..at]),
                is_error,
                exit_code,
                rewritten,
            }
        }
        other => other,
    }
}

async fn run(client: Client, run_id: RunId, mut rx: mpsc::UnboundedReceiver<Msg>) {
    let mut first = 0u64;
    let mut warned = false;
    let mut closed = false;
    while let Some(msg) = rx.recv().await {
        let (mut batch, mut acks) = (Vec::new(), Vec::new());
        let take =
            |m: Msg, batch: &mut Vec<AgentEvent>, acks: &mut Vec<oneshot::Sender<()>>| match m {
                Msg::Event(e) => batch.push(e),
                Msg::Flush(a) => acks.push(a),
            };
        take(msg, &mut batch, &mut acks);
        let deadline = tokio::time::Instant::now() + LINGER;
        while acks.is_empty() && batch.len() < MAX_BATCH {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(m)) => take(m, &mut batch, &mut acks),
                _ => break,
            }
        }
        // A flush also takes whatever was queued behind it.
        while !acks.is_empty() && batch.len() < MAX_BATCH {
            match rx.try_recv() {
                Ok(m) => take(m, &mut batch, &mut acks),
                Err(_) => break,
            }
        }
        if !batch.is_empty() && !closed {
            let n = batch.len() as u64;
            match upload(&client, run_id, first, batch).await {
                Ok(next) => first = next,
                Err(e) => {
                    first += n;
                    closed = matches!(e, UploadError::Closed(_));
                    if !warned {
                        warned = true;
                        tracing::warn!(
                            "sending session events to the backend failed: {}",
                            redact::scrub_secrets(&e.to_string())
                        );
                    }
                }
            }
        }
        for ack in acks {
            let _ = ack.send(());
        }
    }
}

async fn upload(
    client: &Client,
    run_id: RunId,
    first: u64,
    events: Vec<AgentEvent>,
) -> Result<u64, UploadError> {
    let req = SessionEventsRequest { first, events };
    let mut last = None;
    for delay in RETRIES.iter().copied().chain([Duration::ZERO]) {
        match client.upload_events(run_id, &req).await {
            Ok(r) => return Ok(r.next),
            Err(e @ (UploadError::Refused(_) | UploadError::Closed(_))) => return Err(e),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(delay).await;
    }
    Err(last.expect("at least one attempt"))
}

/// Forwards every emitted [`AgentEvent`] both to the live TUI channel and to the backend
/// [`Uploader`].
pub struct TuiSink {
    pub tx: mpsc::UnboundedSender<AgentEvent>,
    pub uploader: UploadSender,
}

impl EventSink for TuiSink {
    fn emit(&self, event: AgentEvent) {
        let _ = self.tx.send(event.clone());
        self.uploader.send(event);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use valerie_types::{SessionEventsRequest, SessionEventsResponse};

    use super::*;

    type Got = Arc<Mutex<Vec<SessionEventsRequest>>>;

    /// Fails the first upload with a 503, then accepts.
    async fn events(
        State(got): State<Got>,
        Json(req): Json<SessionEventsRequest>,
    ) -> Result<Json<SessionEventsResponse>, StatusCode> {
        let mut got = got.lock().unwrap();
        got.push(req.clone());
        if got.len() == 1 {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(Json(SessionEventsResponse {
            accepted: req.events.len(),
            next: req.first + req.events.len() as u64,
        }))
    }

    #[tokio::test]
    async fn batches_retries_and_flushes_in_order() {
        let got: Got = Arc::default();
        let app = axum::Router::new()
            .route("/api/sessions/{id}/events", post(events))
            .with_state(got.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let up = Uploader::start(Client::new(&base, None).unwrap(), RunId::new());
        up.send(AgentEvent::UserMessage { text: "hi".into() });
        up.send(AgentEvent::ToolResult {
            call_id: "c".into(),
            name: "Read".into(),
            output: "é".repeat(MAX_OUTPUT),
            is_error: false,
            exit_code: None,
            rewritten: None,
        });
        up.flush(Duration::from_secs(10)).await;
        up.send(AgentEvent::AssistantMessage {
            text: "done".into(),
        });
        up.flush(Duration::from_secs(10)).await;

        let got = got.lock().unwrap();
        // 503, the retry of the same batch, then the next batch numbered after it.
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(got[0], got[1]);
        assert_eq!((got[1].first, got[1].events.len()), (0, 2));
        assert_eq!((got[2].first, got[2].events.len()), (2, 1));
        let AgentEvent::ToolResult { output, .. } = &got[1].events[1] else {
            panic!()
        };
        assert!(output.len() <= MAX_OUTPUT + 64 && output.ends_with("bytes not recorded]"));
    }
}
