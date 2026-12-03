// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Starts, tracks and cancels server-side runs, and serves CLI sessions live.
//!
//! A CLI session runs its agent on the user's machine; the gateway owns its lifecycle and
//! attaches it here ([`RunManager::attach_session`]) so its uploaded events reach the same hub,
//! SSE stream and `run_events` table as a server run's. Its usage and rtk savings are recorded
//! by the gateway, so its persist task writes neither.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jiff::Timestamp;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use valerie_core::{AgentError, AgentSettings, EventSink, Rtk, RunOutcome};
use valerie_types::{
    AgentEvent, CreateRunRequest, RtkSavings, RunEvent, RunId, RunSource, RunStatus, RunSummary,
    SessionEventsResponse,
};

use super::hub::Hub;
use super::sink::RunSink;
use super::workspace::{prepare, validate_repo, workspace_dir};
use crate::storage::{EventRecord, RtkSavingsRecord, RunRecord, RunStore, UsageRecord};

/// What actually runs the agent. [`RigExecutor`] (local) or [`super::RemoteExecutor`] (decoupled
/// `valerie-runner` compute worker) in production; tests substitute a fake.
#[async_trait]
pub trait Executor: Send + Sync + 'static {
    /// True when this executor prepares its own ephemeral workspace on a remote compute worker.
    fn is_remote(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        settings: &AgentSettings,
        prompt: &str,
        workspace: &std::path::Path,
        sink: &dyn EventSink,
        cancel: CancellationToken,
    ) -> Result<RunOutcome, AgentError>;

    async fn execute_remote(
        &self,
        _run_id: RunId,
        _settings: &AgentSettings,
        _prompt: &str,
        _repo: Option<&str>,
        _sink: &dyn EventSink,
        _cancel: CancellationToken,
    ) -> Result<RunOutcome, AgentError> {
        Err(AgentError::Run(
            "execute_remote called on a local executor".into(),
        ))
    }
}

pub struct RigExecutor {
    pub rtk: Rtk,
}

#[async_trait]
impl Executor for RigExecutor {
    async fn execute(
        &self,
        settings: &AgentSettings,
        prompt: &str,
        workspace: &std::path::Path,
        sink: &dyn EventSink,
        cancel: CancellationToken,
    ) -> Result<RunOutcome, AgentError> {
        valerie_core::run_agent(settings, prompt, workspace, &self.rtk, sink, cancel).await
    }
}

#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub data_dir: PathBuf,
    pub model: String,
    pub max_turns: usize,
    pub max_concurrent_runs: usize,
}

/// What [`RunManager::cancel`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The run was queued or running and will stop.
    Cancelling,
    /// The run already reached this terminal status (its final flush may still be pending).
    Finished(RunStatus),
    /// Not an active run. It may be a finished run that is already in the store.
    NotActive,
    /// A CLI session: it is stopped from its terminal.
    Interactive,
}

/// Longest tool output kept in an uploaded event, in bytes; the CLI clips to the same.
pub const MAX_EVENT_OUTPUT: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error("the session is not live on this backend")]
    NotLive,
    #[error("{0} events are recorded by the backend, not uploaded")]
    Refused(&'static str),
}

#[derive(Debug, thiserror::Error)]
pub enum CreateRunError {
    #[error("prompt is empty")]
    EmptyPrompt,
    #[error(transparent)]
    Workspace(#[from] super::workspace::WorkspaceError),
    #[error(transparent)]
    Store(#[from] crate::storage::StoreError),
}

struct ActiveRun {
    record: Mutex<RunRecord>,
    created_at: Timestamp,
    hub: Arc<Hub>,
    cancel: CancellationToken,
    totals: Arc<Mutex<(u64, u64, i64)>>,
    /// CLI sessions: where uploaded events go, until the session closes.
    session: Mutex<Option<SessionPipe>>,
}

struct SessionPipe {
    sink: RunSink,
    persister: tokio::task::JoinHandle<()>,
    /// The CLI's event count this backend has; a batch starting earlier overlaps it.
    next: u64,
}

impl ActiveRun {
    fn new(record: RunRecord, hub: Arc<Hub>) -> Self {
        Self {
            created_at: record.ts,
            record: Mutex::new(record),
            hub,
            cancel: CancellationToken::new(),
            totals: Arc::new(Mutex::new((0, 0, 0))),
            session: Mutex::new(None),
        }
    }

    fn source(&self) -> RunSource {
        self.record.lock().unwrap_or_else(|e| e.into_inner()).source
    }

    fn add_usage(&self, u: &valerie_types::Usage) {
        let mut t = self.totals.lock().unwrap_or_else(|e| e.into_inner());
        t.0 += u.input_tokens;
        t.1 += u.output_tokens;
        t.2 += u.cost_micros;
    }
}

/// `output` cut to [`MAX_EVENT_OUTPUT`] bytes at a character boundary, saying so.
fn clip_output(event: AgentEvent) -> AgentEvent {
    match event {
        AgentEvent::ToolResult {
            call_id,
            name,
            output,
            is_error,
            exit_code,
            rewritten,
        } if output.len() > MAX_EVENT_OUTPUT => {
            let mut at = MAX_EVENT_OUTPUT;
            while !output.is_char_boundary(at) {
                at -= 1;
            }
            let output = format!(
                "{}\n… [{} more bytes not recorded]",
                &output[..at],
                output.len() - at
            );
            AgentEvent::ToolResult {
                call_id,
                name,
                output,
                is_error,
                exit_code,
                rewritten,
            }
        }
        other => other,
    }
}

impl ActiveRun {
    fn summary(&self) -> RunSummary {
        let r = self
            .record
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (input_tokens, output_tokens, cost_micros) =
            *self.totals.lock().unwrap_or_else(|e| e.into_inner());
        RunSummary {
            run_id: r.run_id,
            status: r.status,
            source: r.source,
            actor: r.actor,
            prompt: r.prompt,
            model: r.model,
            repo: r.repo,
            error: r.error,
            created_at: self.created_at,
            updated_at: r.ts,
            input_tokens,
            output_tokens,
            cost_micros,
        }
    }
}

pub struct RunManager {
    store: Arc<dyn RunStore>,
    executor: Arc<dyn Executor>,
    cfg: RunnerConfig,
    permits: Arc<Semaphore>,
    active: Mutex<HashMap<RunId, Arc<ActiveRun>>>,
}

impl RunManager {
    pub fn new(store: Arc<dyn RunStore>, executor: Arc<dyn Executor>, cfg: RunnerConfig) -> Self {
        Self {
            store,
            executor,
            permits: Arc::new(Semaphore::new(cfg.max_concurrent_runs.max(1))),
            cfg,
            active: Mutex::new(HashMap::new()),
        }
    }

    fn active_map(&self) -> std::sync::MutexGuard<'_, HashMap<RunId, Arc<ActiveRun>>> {
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, id: RunId) -> Option<Arc<ActiveRun>> {
        self.active_map().get(&id).cloned()
    }

    pub async fn create(
        self: &Arc<Self>,
        req: CreateRunRequest,
        actor: Option<String>,
    ) -> Result<RunId, CreateRunError> {
        let prompt = req.prompt.trim().to_owned();
        if prompt.is_empty() {
            return Err(CreateRunError::EmptyPrompt);
        }
        if let Some(repo) = &req.repo {
            validate_repo(repo)?;
        }
        let run_id = RunId::new();
        let workspace = workspace_dir(&self.cfg.data_dir, run_id);
        let record = RunRecord {
            run_id,
            seq: 0,
            ts: Timestamp::now(),
            status: RunStatus::Queued,
            source: RunSource::Backend,
            actor,
            prompt: prompt.clone(),
            model: req.model.unwrap_or_else(|| self.cfg.model.clone()),
            workspace: Some(workspace.display().to_string()),
            repo: req.repo,
            error: None,
        };
        self.store.append_run(record.clone()).await?;

        let settings = AgentSettings {
            model: record.model.clone(),
            max_turns: req
                .max_turns
                .map_or(self.cfg.max_turns, |t| (t as usize).clamp(1, 200)),
            ..AgentSettings::default()
        };
        let run = Arc::new(ActiveRun::new(record, Arc::new(Hub::new(run_id))));
        self.active_map().insert(run_id, run.clone());

        let this = self.clone();
        tokio::spawn(async move { this.drive(run, settings, prompt, workspace).await });
        Ok(run_id)
    }

    async fn drive(
        self: Arc<Self>,
        run: Arc<ActiveRun>,
        settings: AgentSettings,
        prompt: String,
        workspace: PathBuf,
    ) {
        let run_id = run.record.lock().unwrap_or_else(|e| e.into_inner()).run_id;
        let (tx, rx) = mpsc::unbounded_channel();
        let persister = tokio::spawn(persist(self.store.clone(), rx, true));
        let sink = RunSink {
            hub: run.hub.clone(),
            totals: run.totals.clone(),
            persist: tx,
        };
        sink.emit(AgentEvent::Status {
            status: RunStatus::Queued,
            error: None,
        });

        let outcome = tokio::select! {
            permit = self.permits.clone().acquire_owned() => {
                let _permit = permit.expect("semaphore never closes");
                self.transition(&run, &sink, RunStatus::Running, None).await;
                let repo = run.record.lock().unwrap_or_else(|e| e.into_inner()).repo.clone();
                if self.executor.is_remote() {
                    self.executor
                        .execute_remote(
                            run_id,
                            &settings,
                            &prompt,
                            repo.as_deref(),
                            &sink,
                            run.cancel.clone(),
                        )
                        .await
                        .map_err(|e| match e {
                            AgentError::Cancelled => None,
                            other => Some(other.to_string()),
                        })
                } else {
                    match prepare(&workspace, repo.as_deref()).await {
                        Ok(()) => self
                            .executor
                            .execute(&settings, &prompt, &workspace, &sink, run.cancel.clone())
                            .await
                            .map_err(|e| match e {
                                AgentError::Cancelled => None,
                                other => Some(other.to_string()),
                            }),
                        Err(e) => Err(Some(e.to_string())),
                    }
                }
            }
            () = run.cancel.cancelled() => Err(None),
        };

        let (status, error) = match outcome {
            Ok(_) => (RunStatus::Succeeded, None),
            Err(None) => (RunStatus::Cancelled, None),
            Err(Some(e)) => (RunStatus::Failed, Some(e)),
        };
        self.transition(&run, &sink, status, error).await;
        drop(sink);
        let _ = persister.await;

        match self.store.flush().await {
            Ok(()) => {
                self.active_map().remove(&run_id);
            }
            Err(e) => {
                // Keep serving it from memory; the writers keep retrying the commit.
                tracing::error!(%run_id, error = %e, "flushing finished run failed");
                let this = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    this.active_map().remove(&run_id);
                });
            }
        }
        tracing::info!(%run_id, %status, "run finished");
    }

    async fn transition(
        &self,
        run: &ActiveRun,
        sink: &RunSink,
        status: RunStatus,
        error: Option<String>,
    ) {
        let next = {
            let mut rec = run.record.lock().unwrap_or_else(|e| e.into_inner());
            *rec = rec.transition(status, error.clone());
            rec.clone()
        };
        if let Err(e) = self.store.append_run(next).await {
            tracing::error!(run_id = %run.hub_id(), error = %e, "recording status failed");
        }
        sink.emit(AgentEvent::Status { status, error });
    }

    /// Makes an open CLI session live: readers see its uploaded events as they arrive, and
    /// they are stored like a run's. `history` is what the store already has for it (a
    /// session resumed after a restart); a new session starts with a `running` status event.
    pub fn attach_session(&self, record: RunRecord, history: Vec<RunEvent>) {
        let run_id = record.run_id;
        if self.get(run_id).is_some() {
            return;
        }
        let fresh = history.is_empty();
        let run = Arc::new(ActiveRun::new(
            record,
            Arc::new(Hub::resume(run_id, history)),
        ));
        for ev in run.hub.events(None) {
            if let AgentEvent::Usage(u) = &ev.event {
                run.add_usage(u);
            }
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let persister = tokio::spawn(persist(self.store.clone(), rx, false));
        let sink = RunSink {
            hub: run.hub.clone(),
            totals: run.totals.clone(),
            persist: tx,
        };
        if fresh {
            sink.emit(AgentEvent::Status {
                status: RunStatus::Running,
                error: None,
            });
        }
        *run.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(SessionPipe {
            sink,
            persister,
            next: 0,
        });
        self.active_map().insert(run_id, run);
    }

    /// Adds events a CLI session uploaded. `first` is the CLI's count of events before this
    /// batch; the part of a retried batch this backend already has is skipped.
    pub fn ingest(
        &self,
        id: RunId,
        first: u64,
        events: Vec<AgentEvent>,
    ) -> Result<SessionEventsResponse, IngestError> {
        for ev in &events {
            if matches!(ev, AgentEvent::Status { .. } | AgentEvent::RtkSavings(_)) {
                return Err(IngestError::Refused(ev.kind()));
            }
        }
        let run = self.get(id).ok_or(IngestError::NotLive)?;
        let mut guard = run.session.lock().unwrap_or_else(|e| e.into_inner());
        let pipe = guard.as_mut().ok_or(IngestError::NotLive)?;
        let end = first + events.len() as u64;
        let skip = pipe.next.saturating_sub(first) as usize;
        let mut accepted = 0;
        for ev in events.into_iter().skip(skip) {
            pipe.sink.emit(clip_output(ev));
            accepted += 1;
        }
        pipe.next = pipe.next.max(end);
        Ok(SessionEventsResponse {
            accepted,
            next: pipe.next,
        })
    }

    /// Ends a live CLI session: publishes its rtk savings and final status, and returns once
    /// its events are queued for the store. The caller records the status row and flushes,
    /// then calls [`forget_session`](Self::forget_session).
    pub async fn close_session(
        &self,
        id: RunId,
        status: RunStatus,
        error: Option<String>,
        rtk: Option<RtkSavings>,
    ) {
        let Some(run) = self.get(id) else { return };
        let pipe = run.session.lock().unwrap_or_else(|e| e.into_inner()).take();
        {
            let mut rec = run.record.lock().unwrap_or_else(|e| e.into_inner());
            *rec = rec.transition(status, error.clone());
        }
        let Some(pipe) = pipe else { return };
        if let Some(s) = rtk {
            pipe.sink.emit(AgentEvent::RtkSavings(s));
        }
        pipe.sink.emit(AgentEvent::Status { status, error });
        drop(pipe.sink);
        let _ = pipe.persister.await;
    }

    /// Stops taking events for live CLI sessions and returns once what they have is queued for
    /// the store (graceful shutdown: they stay open and resume on the next start).
    pub async fn suspend_sessions(&self) {
        let pipes: Vec<SessionPipe> = self
            .active_map()
            .values()
            .filter_map(|r| r.session.lock().unwrap_or_else(|e| e.into_inner()).take())
            .collect();
        for pipe in pipes {
            drop(pipe.sink);
            let _ = pipe.persister.await;
        }
    }

    /// Drops a closed CLI session from memory, once the store has its events.
    pub fn forget_session(&self, id: RunId) {
        let mut active = self.active_map();
        if active
            .get(&id)
            .is_some_and(|r| r.source() == RunSource::Cli)
        {
            active.remove(&id);
        }
    }

    /// Cancels an active run that has not finished yet.
    pub fn cancel(&self, id: RunId) -> CancelOutcome {
        let Some(run) = self.get(id) else {
            return CancelOutcome::NotActive;
        };
        if run.source() == RunSource::Cli {
            return CancelOutcome::Interactive;
        }
        // A finished run stays active until its final flush lands; don't report a cancel
        // for it.
        let status = run.record.lock().unwrap_or_else(|e| e.into_inner()).status;
        if status.is_terminal() {
            return CancelOutcome::Finished(status);
        }
        run.cancel.cancel();
        CancelOutcome::Cancelling
    }

    pub fn active_summaries(&self) -> Vec<RunSummary> {
        self.active_map().values().map(|r| r.summary()).collect()
    }

    pub fn summary(&self, id: RunId) -> Option<RunSummary> {
        self.get(id).map(|r| r.summary())
    }

    pub fn events(&self, id: RunId, after_seq: Option<u64>) -> Option<Vec<RunEvent>> {
        self.get(id).map(|r| r.hub.events(after_seq))
    }

    /// Replay + live receiver for an active run.
    pub fn subscribe(
        &self,
        id: RunId,
        after_seq: Option<u64>,
    ) -> Option<(Vec<RunEvent>, tokio::sync::broadcast::Receiver<RunEvent>)> {
        self.get(id).map(|r| r.hub.subscribe(after_seq))
    }

    /// Cancels every active run (graceful shutdown).
    pub fn cancel_all(&self) {
        for run in self.active_map().values() {
            run.cancel.cancel();
        }
    }

    /// Active server runs (CLI sessions end on their own terminal's schedule).
    pub fn active_count(&self) -> usize {
        self.active_map()
            .values()
            .filter(|r| r.source() != RunSource::Cli)
            .count()
    }
}

impl ActiveRun {
    fn hub_id(&self) -> RunId {
        self.record.lock().unwrap_or_else(|e| e.into_inner()).run_id
    }
}

/// Drains a run's events into the store, batching whatever is already queued. With
/// `owns_usage` false (CLI sessions, whose usage and savings the gateway records), usage and
/// rtk savings are kept as events only.
async fn persist(
    store: Arc<dyn RunStore>,
    mut rx: mpsc::UnboundedReceiver<RunEvent>,
    owns_usage: bool,
) {
    let mut batch = Vec::new();
    while rx.recv_many(&mut batch, 256).await > 0 {
        let mut usage = Vec::new();
        for ev in &batch {
            match &ev.event {
                AgentEvent::Usage(u) if owns_usage => {
                    usage.push(UsageRecord {
                        run_id: ev.run_id,
                        ts: ev.ts,
                        usage: u.clone(),
                    });
                }
                AgentEvent::RtkSavings(s) if owns_usage => {
                    let rec = RtkSavingsRecord {
                        run_id: ev.run_id,
                        ts: ev.ts,
                        savings: *s,
                    };
                    if let Err(e) = store.append_rtk_savings(rec).await {
                        tracing::error!(error = %e, "persisting rtk savings failed");
                    }
                }
                _ => {}
            }
        }
        let events = batch.iter().map(EventRecord::from).collect();
        if let Err(e) = store.append_events(events).await {
            tracing::error!(error = %e, "persisting events failed");
        }
        if let Err(e) = store.append_usage(usage).await {
            tracing::error!(error = %e, "persisting usage failed");
        }
        batch.clear();
    }
}
