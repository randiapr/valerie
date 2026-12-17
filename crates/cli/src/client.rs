// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Backend HTTP client, including a minimal SSE reader.

use anyhow::{Context, bail};
use futures::StreamExt;
use reqwest::{RequestBuilder, Response, StatusCode};
use valerie_types::{
    CliTokenRequest, CliTokenResponse, CreateSessionRequest, CreateSessionResponse,
    FinishSessionRequest, FinishSessionResponse, LlmStatus, Me, MemoryRecallRequest,
    MemoryRecallResponse, MemoryTurnRequest, RememberRequest, RetrieveRequest, RetrieveResponse,
    RunDetail, RunEvent, RunId, RunSummary, SessionEventsRequest, SessionEventsResponse,
    UsageSummary,
};

/// Why an event upload failed.
#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    /// The backend won't take this batch (malformed, or not this user's session).
    #[error("refused: {0}")]
    Refused(String),
    /// The session has ended (finished, or closed as abandoned).
    #[error("the session is closed: {0}")]
    Closed(String),
    /// Worth retrying.
    #[error("{0}")]
    Transient(String),
}

/// How long connecting to the backend may take.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone)]
pub struct Client {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
}

impl Client {
    pub fn new(base: &str, token: Option<String>) -> anyhow::Result<Self> {
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            token,
            http: reqwest::Client::builder()
                .user_agent(concat!("valerie-cli/", env!("CARGO_PKG_VERSION")))
                // A backend that doesn't answer fails soon, so the setup prompt can offer
                // another (only connecting is bounded; streams stay open as long as they last).
                .connect_timeout(CONNECT_TIMEOUT)
                .build()?,
        })
    }

    fn req(&self, method: reqwest::Method, path: &str) -> RequestBuilder {
        let mut r = self.http.request(method, format!("{}{path}", self.base));
        if let Some(t) = &self.token {
            r = r.bearer_auth(t);
        }
        if let Ok(user) = std::env::var("USER") {
            r = r.header("x-valerie-actor", user);
        }
        r
    }

    async fn ok(resp: Response) -> anyhow::Result<Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        match status {
            StatusCode::UNAUTHORIZED => {
                bail!("not signed in, or the sign-in expired: run `valerie login`")
            }
            StatusCode::FORBIDDEN => bail!("forbidden: that belongs to another user"),
            StatusCode::NOT_FOUND => bail!("not found"),
            _ => bail!("backend returned {status}: {body}"),
        }
    }

    pub async fn health(&self) -> anyhow::Result<()> {
        let resp = self
            .http
            .get(format!("{}/healthz", self.base))
            .send()
            .await
            .with_context(|| format!("connecting to {}", self.base))?;
        if resp.status() == StatusCode::NOT_FOUND {
            bail!(
                "{} answered but has no /healthz; another service is on that port. \
                 Point --backend at valerie-backend",
                self.base
            );
        }
        Self::ok(resp).await.map(drop)
    }

    /// The backend's base URL, without a trailing slash.
    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn with_token(&self, token: Option<String>) -> Self {
        Self {
            token,
            ..self.clone()
        }
    }

    /// Who the backend takes this client for; `None` if it refuses the credential (or its
    /// absence).
    pub async fn me(&self) -> anyhow::Result<Option<Me>> {
        let resp = self
            .req(reqwest::Method::GET, "/api/me")
            .send()
            .await
            .with_context(|| format!("connecting to {}", self.base))?;
        if resp.status() == StatusCode::UNAUTHORIZED {
            return Ok(None);
        }
        Ok(Some(Self::ok(resp).await?.json().await?))
    }

    pub async fn exchange_login_code(
        &self,
        req: &CliTokenRequest,
    ) -> anyhow::Result<CliTokenResponse> {
        let resp = self
            .http
            .post(format!("{}/auth/cli/token", self.base))
            .json(req)
            .send()
            .await
            .with_context(|| format!("connecting to {}", self.base))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("the backend refused the sign-in ({status}): {body}");
        }
        Ok(resp.json().await?)
    }

    /// Revokes this client's token on the backend.
    pub async fn revoke_token(&self) -> anyhow::Result<()> {
        let resp = self
            .req(reqwest::Method::DELETE, "/auth/cli/token")
            .send()
            .await
            .with_context(|| format!("connecting to {}", self.base))?;
        Self::ok(resp).await.map(drop)
    }

    /// The gateway root the agent's model calls go to for `session` (the model's vendor path
    /// follows it).
    pub fn gateway_url(&self, session: RunId) -> String {
        format!("{}/llm/sessions/{session}", self.base)
    }

    pub async fn create_session(
        &self,
        req: &CreateSessionRequest,
    ) -> anyhow::Result<CreateSessionResponse> {
        let resp = self
            .req(reqwest::Method::POST, "/api/sessions")
            .json(req)
            .send()
            .await
            .with_context(|| format!("connecting to {}", self.base))?;
        Ok(Self::ok(resp).await?.json().await?)
    }

    pub async fn upload_events(
        &self,
        id: RunId,
        req: &SessionEventsRequest,
    ) -> Result<SessionEventsResponse, UploadError> {
        let resp = self
            .req(reqwest::Method::POST, &format!("/api/sessions/{id}/events"))
            .json(req)
            .send()
            .await
            .map_err(|e| UploadError::Transient(e.to_string()))?;
        let status = resp.status();
        if status.is_success() {
            return resp
                .json()
                .await
                .map_err(|e| UploadError::Transient(e.to_string()));
        }
        let body = resp.text().await.unwrap_or_default();
        Err(match status {
            StatusCode::CONFLICT | StatusCode::NOT_FOUND => UploadError::Closed(body),
            s if s.is_client_error() && s != StatusCode::TOO_MANY_REQUESTS => {
                UploadError::Refused(format!("{s}: {body}"))
            }
            s => UploadError::Transient(format!("{s}: {body}")),
        })
    }

    pub async fn recall(&self, id: RunId, query: &str) -> anyhow::Result<MemoryRecallResponse> {
        let resp = self
            .req(
                reqwest::Method::POST,
                &format!("/api/sessions/{id}/memory/recall"),
            )
            .json(&MemoryRecallRequest {
                query: query.to_owned(),
                k: None,
            })
            .send()
            .await?;
        Ok(Self::ok(resp).await?.json().await?)
    }

    pub async fn store_turn(&self, id: RunId, req: &MemoryTurnRequest) -> anyhow::Result<()> {
        let resp = self
            .req(
                reqwest::Method::POST,
                &format!("/api/sessions/{id}/memory/turns"),
            )
            .json(req)
            .send()
            .await?;
        Self::ok(resp).await.map(drop)
    }

    pub async fn remember(&self, id: RunId, fact: &str) -> anyhow::Result<()> {
        let resp = self
            .req(
                reqwest::Method::POST,
                &format!("/api/sessions/{id}/memory/remember"),
            )
            .json(&RememberRequest {
                text: fact.to_owned(),
            })
            .send()
            .await?;
        Self::ok(resp).await.map(drop)
    }

    /// The full text of a tool result the gateway shortened in session `id`.
    pub async fn retrieve(
        &self,
        id: RunId,
        hash: &str,
        query: Option<&str>,
    ) -> anyhow::Result<String> {
        let resp = self
            .req(
                reqwest::Method::POST,
                &format!("/api/sessions/{id}/retrieve"),
            )
            .json(&RetrieveRequest {
                hash: hash.to_owned(),
                query: query.map(str::to_owned),
            })
            .send()
            .await?;
        if resp.status() == StatusCode::NOT_FOUND {
            bail!("no shortened output with that hash in this session");
        }
        Ok(Self::ok(resp).await?.json::<RetrieveResponse>().await?.text)
    }

    pub async fn finish_session(
        &self,
        id: RunId,
        req: &FinishSessionRequest,
    ) -> anyhow::Result<FinishSessionResponse> {
        let resp = self
            .req(reqwest::Method::POST, &format!("/api/sessions/{id}/finish"))
            .json(req)
            .send()
            .await?;
        Ok(Self::ok(resp).await?.json().await?)
    }

    /// Keeps the session from being closed as abandoned.
    pub async fn heartbeat(&self, id: RunId) -> anyhow::Result<()> {
        let resp = self
            .req(
                reqwest::Method::POST,
                &format!("/api/sessions/{id}/heartbeat"),
            )
            .send()
            .await?;
        Self::ok(resp).await.map(drop)
    }

    pub async fn llm_status(&self) -> anyhow::Result<LlmStatus> {
        let resp = self
            .req(reqwest::Method::GET, "/api/llm/status")
            .send()
            .await?;
        Ok(Self::ok(resp).await?.json().await?)
    }

    pub async fn list_runs(
        &self,
        limit: usize,
        status: Option<&str>,
    ) -> anyhow::Result<Vec<RunSummary>> {
        let mut path = format!("/api/runs?limit={limit}");
        if let Some(s) = status {
            path.push_str(&format!("&status={s}"));
        }
        let resp = self.req(reqwest::Method::GET, &path).send().await?;
        Ok(Self::ok(resp).await?.json().await?)
    }

    pub async fn get_run(&self, id: RunId) -> anyhow::Result<RunDetail> {
        let resp = self
            .req(reqwest::Method::GET, &format!("/api/runs/{id}"))
            .send()
            .await?;
        Ok(Self::ok(resp).await?.json().await?)
    }

    pub async fn cancel_run(&self, id: RunId) -> anyhow::Result<()> {
        let resp = self
            .req(reqwest::Method::POST, &format!("/api/runs/{id}/cancel"))
            .send()
            .await?;
        Self::ok(resp).await.map(drop)
    }

    pub async fn usage(&self, days: u32) -> anyhow::Result<UsageSummary> {
        let resp = self
            .req(reqwest::Method::GET, &format!("/api/usage?days={days}"))
            .send()
            .await?;
        Ok(Self::ok(resp).await?.json().await?)
    }

    /// Streams a run's events until the server sends `end`, automatically reconnecting with
    /// `Last-Event-ID` on transient drops and surfacing a one-time stall warning if silent.
    pub async fn follow(
        &self,
        id: RunId,
        mut on_event: impl FnMut(RunEvent),
    ) -> anyhow::Result<()> {
        const RECONNECT_DELAYS: [std::time::Duration; 3] = [
            std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(1_500),
            std::time::Duration::from_secs(3),
        ];
        const STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

        let mut last_id: Option<String> = None;
        let mut attempts = 0usize;
        let mut stall_warned = false;

        loop {
            let mut req = self
                .req(reqwest::Method::GET, &format!("/api/runs/{id}/events"))
                .header("accept", "text/event-stream");
            if let Some(ref lid) = last_id {
                req = req.header("last-event-id", lid);
            }
            let resp = match req.send().await {
                Ok(r) => match Self::ok(r).await {
                    Ok(ok) => ok,
                    Err(e) => return Err(e),
                },
                Err(e) => {
                    if let Some(delay) = RECONNECT_DELAYS.get(attempts) {
                        attempts += 1;
                        tokio::time::sleep(*delay).await;
                        continue;
                    }
                    return Err(e.into());
                }
            };

            let mut body = resp.bytes_stream();
            let mut parser = SseParser::default();
            let mut stream_err: Option<anyhow::Error> = None;

            loop {
                match tokio::time::timeout(STALL_TIMEOUT, body.next()).await {
                    Ok(Some(Ok(chunk))) => {
                        attempts = 0;
                        stall_warned = false;
                        for frame in parser.push(&chunk) {
                            if let Some(fid) = frame.id {
                                last_id = Some(fid);
                            }
                            match frame.event.as_deref() {
                                Some("end") => return Ok(()),
                                Some("run_event") => {
                                    match serde_json::from_str::<RunEvent>(&frame.data) {
                                        Ok(ev) => on_event(ev),
                                        Err(e) => tracing::warn!(
                                            error = %e,
                                            "skipping unparsable event"
                                        ),
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(Some(Err(e))) => {
                        stream_err = Some(e.into());
                        break;
                    }
                    Ok(None) => {
                        // Server closed connection before `end` event: reconnect if retries left.
                        break;
                    }
                    Err(_) => {
                        if !stall_warned {
                            stall_warned = true;
                            eprintln!(
                                "warning: no events received from {} for {}s; still waiting…",
                                self.base,
                                STALL_TIMEOUT.as_secs()
                            );
                        }
                    }
                }
            }

            if let Some(delay) = RECONNECT_DELAYS.get(attempts) {
                attempts += 1;
                tokio::time::sleep(*delay).await;
                continue;
            }
            if let Some(err) = stream_err {
                return Err(err);
            }
            return Ok(());
        }
    }
}

#[derive(Debug, Default, PartialEq)]
struct Frame {
    id: Option<String>,
    event: Option<String>,
    data: String,
}

/// Incremental `text/event-stream` parser (`id` + `event` + `data` fields; comments ignored).
#[derive(Default)]
struct SseParser {
    buf: String,
    current: Frame,
}

impl SseParser {
    fn push(&mut self, bytes: &[u8]) -> Vec<Frame> {
        self.buf.push_str(&String::from_utf8_lossy(bytes));
        let mut frames = Vec::new();
        while let Some(pos) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=pos).collect();
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                let frame = std::mem::take(&mut self.current);
                if frame.event.is_some() || !frame.data.is_empty() || frame.id.is_some() {
                    frames.push(frame);
                }
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "id" => self.current.id = Some(value.to_owned()),
                "event" => self.current.event = Some(value.to_owned()),
                "data" => {
                    if !self.current.data.is_empty() {
                        self.current.data.push('\n');
                    }
                    self.current.data.push_str(value);
                }
                _ => {}
            }
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frames_with_ids_across_chunks() {
        let mut p = SseParser::default();
        assert!(p.push(b"id: 0\nevent: run_ev").is_empty());
        let frames = p.push(b"ent\ndata: {\"a\":1}\n\n: keep-alive\n\nevent: end\ndata: {}\n\n");
        assert_eq!(
            frames,
            vec![
                Frame {
                    id: Some("0".into()),
                    event: Some("run_event".into()),
                    data: "{\"a\":1}".into()
                },
                Frame {
                    id: None,
                    event: Some("end".into()),
                    data: "{}".into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn follow_reconnects_with_last_event_id_after_drop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::http::HeaderMap;
        use axum::routing::get;
        use valerie_types::{AgentEvent, RunStatus};

        let calls = Arc::new(AtomicUsize::new(0));
        let seen_last_id = Arc::new(std::sync::Mutex::new(None::<String>));
        let run_id = RunId::new();

        let app = axum::Router::new().route(
            "/api/runs/{id}/events",
            get({
                let calls = calls.clone();
                let seen_last_id = seen_last_id.clone();
                move |headers: HeaderMap| {
                    let n = calls.fetch_add(1, Ordering::SeqCst);
                    let seen_last_id = seen_last_id.clone();
                    async move {
                        if let Some(lid) =
                            headers.get("last-event-id").and_then(|v| v.to_str().ok())
                        {
                            *seen_last_id.lock().unwrap() = Some(lid.to_owned());
                        }
                        if n == 0 {
                            let ev = RunEvent {
                                run_id,
                                seq: 0,
                                ts: jiff::Timestamp::UNIX_EPOCH,
                                event: AgentEvent::AssistantMessage {
                                    text: "part 1".into(),
                                },
                            };
                            format!(
                                "id: 0\nevent: run_event\ndata: {}\n\n",
                                serde_json::to_string(&ev).unwrap()
                            )
                        } else {
                            let ev = RunEvent {
                                run_id,
                                seq: 1,
                                ts: jiff::Timestamp::UNIX_EPOCH,
                                event: AgentEvent::Status {
                                    status: RunStatus::Succeeded,
                                    error: None,
                                },
                            };
                            format!(
                                "id: 1\nevent: run_event\ndata: {}\n\nevent: end\ndata: {{}}\n\n",
                                serde_json::to_string(&ev).unwrap()
                            )
                        }
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = Client::new(&base, None).unwrap();
        let mut received = Vec::new();
        client
            .follow(run_id, |ev| received.push(ev.seq))
            .await
            .unwrap();
        assert_eq!(received, vec![0, 1]);
        assert_eq!(seen_last_id.lock().unwrap().as_deref(), Some("0"));
    }
}
