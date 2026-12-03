// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! [`RemoteExecutor`]: delegates server-side runs to a decoupled `valerie-runner` compute worker
//! over NDJSON streaming HTTP so `valerie-backend` stays stateless and workspace-free.

use std::path::Path;

use async_trait::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use valerie_core::{AgentError, AgentSettings, EventSink, RunOutcome};
use valerie_types::{AgentEvent, RunId};

use super::manager::Executor;

#[derive(Debug, Serialize)]
struct ExecuteRunRequest<'a> {
    prompt: &'a str,
    model: &'a str,
    max_turns: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
enum RunnerFrame {
    Event { event: AgentEvent },
    Completed { text: String },
    Cancelled,
    Failed { message: String },
}

pub struct RemoteExecutor {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
}

impl RemoteExecutor {
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .user_agent("valerie-backend-runner")
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            token: token.filter(|t| !t.is_empty()),
        })
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    async fn send_cancel(&self, run_id: RunId) {
        let url = format!("{}/v1/runs/{run_id}/cancel", self.base_url);
        let _ = self.auth(self.http.post(url)).send().await;
    }
}

#[async_trait]
impl Executor for RemoteExecutor {
    fn is_remote(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _settings: &AgentSettings,
        _prompt: &str,
        _workspace: &Path,
        _sink: &dyn EventSink,
        _cancel: CancellationToken,
    ) -> Result<RunOutcome, AgentError> {
        Err(AgentError::Run(
            "RemoteExecutor must be invoked via execute_remote".into(),
        ))
    }

    async fn execute_remote(
        &self,
        run_id: RunId,
        settings: &AgentSettings,
        prompt: &str,
        repo: Option<&str>,
        sink: &dyn EventSink,
        cancel: CancellationToken,
    ) -> Result<RunOutcome, AgentError> {
        let url = format!("{}/v1/runs/{run_id}/execute", self.base_url);
        let body = ExecuteRunRequest {
            prompt,
            model: &settings.model,
            max_turns: settings.max_turns,
            repo,
        };
        let resp = self
            .auth(self.http.post(url))
            .json(&body)
            .send()
            .await
            .map_err(|e| AgentError::Run(format!("dispatching to valerie-runner: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AgentError::Run(format!(
                "valerie-runner returned HTTP {status}: {}",
                text.trim()
            )));
        }

        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        let mut cancel_sent = false;
        let mut final_outcome: Option<Result<RunOutcome, AgentError>> = None;

        loop {
            let next_chunk = tokio::select! {
                chunk = stream.next() => chunk,
                () = cancel.cancelled(), if !cancel_sent => {
                    cancel_sent = true;
                    self.send_cancel(run_id).await;
                    continue;
                }
            };
            let Some(chunk) = next_chunk else {
                break;
            };
            let bytes = chunk
                .map_err(|e| AgentError::Run(format!("reading valerie-runner stream: {e}")))?;
            buf.extend_from_slice(&bytes);

            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let frame: RunnerFrame = serde_json::from_str(trimmed).map_err(|e| {
                    AgentError::Run(format!("invalid frame from valerie-runner: {e}"))
                })?;
                match frame {
                    RunnerFrame::Event { event } => sink.emit(event),
                    RunnerFrame::Completed { text } => {
                        final_outcome = Some(Ok(RunOutcome {
                            final_text: text,
                            usage: Default::default(),
                            rtk: None,
                        }));
                    }
                    RunnerFrame::Cancelled => {
                        final_outcome = Some(Err(AgentError::Cancelled));
                    }
                    RunnerFrame::Failed { message } => {
                        final_outcome = Some(Err(AgentError::Run(message)));
                    }
                }
            }
        }

        if let Some(outcome) = final_outcome {
            outcome
        } else if cancel.is_cancelled() {
            Err(AgentError::Cancelled)
        } else {
            Err(AgentError::Run(
                "valerie-runner stream ended without a terminal frame".into(),
            ))
        }
    }
}
