// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Run Detail ViewModel: incremental SSE event ingestion, deduplication, status reconciliation,
//! RBAC cancel gating, and display-ready projections for header and timeline rows.

use std::sync::Mutex;

use jiff::Timestamp;
use leptos::prelude::*;
use leptos::task::spawn_local;
use valerie_types::{
    AgentEvent, RunDetail, RunEvent, RunId, RunSource, RunStatus, RunSummary, Usage, format_usd,
};

use super::model::{self, StreamCancel, StreamMessage};
use crate::features::auth::viewmodel::AuthSession;
use crate::model::RequestGate;
use crate::model::error::ApiError;
use crate::model::time::now_millis;
use crate::ui::format::{age_from, time_hms, tokens};

pub fn parse_run_id(raw: Option<String>) -> Option<RunId> {
    raw.and_then(|s| s.parse::<RunId>().ok())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_micros: i64,
}

impl RunTotals {
    pub fn add_usage(&mut self, usage: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.cost_micros = self.cost_micros.saturating_add(usage.cost_micros);
    }

    pub fn merged_with(self, summary: &RunSummary) -> Self {
        Self {
            input_tokens: self.input_tokens.max(summary.input_tokens),
            output_tokens: self.output_tokens.max(summary.output_tokens),
            cost_micros: self.cost_micros.max(summary.cost_micros),
        }
    }
}

/// Header metadata projection (changes only when summary or auth RBAC changes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHeaderMeta {
    pub status: RunStatus,
    pub model: String,
    pub started_label: String,
    pub is_cli_session: bool,
    pub actor: Option<String>,
    pub prompt: String,
    pub repo: Option<String>,
    pub error: Option<String>,
    pub cancellable: bool,
}

impl RunHeaderMeta {
    pub fn from_summary(summary: &RunSummary, may_cancel: bool, now_ms: i64) -> Self {
        let is_cli_session = summary.source == RunSource::Cli;
        // A CLI session is stopped from its terminal, not from the dashboard.
        let cancellable = !summary.status.is_terminal() && !is_cli_session && may_cancel;
        Self {
            status: summary.status,
            model: summary.model.clone(),
            started_label: age_from(summary.created_at, now_ms),
            is_cli_session,
            actor: summary.actor.clone(),
            prompt: summary.prompt.clone(),
            repo: summary.repo.clone(),
            error: summary.error.clone(),
            cancellable,
        }
    }
}

/// Fine-grained stat projection so streaming `Usage` events update only the 3 stat values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStatsView {
    pub input_tokens_label: String,
    pub output_tokens_label: String,
    pub cost_label: String,
}

impl RunStatsView {
    pub fn from_totals(totals: RunTotals) -> Self {
        Self {
            input_tokens_label: tokens(totals.input_tokens),
            output_tokens_label: tokens(totals.output_tokens),
            cost_label: format_usd(totals.cost_micros),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventItem {
    pub seq: u64,
    pub time: String,
    pub body: EventBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventBody {
    Status {
        status: RunStatus,
        error: Option<String>,
    },
    UserMessage {
        text: String,
    },
    AssistantMessage {
        text: String,
    },
    ToolCall {
        label: String,
    },
    ToolResult {
        summary_label: String,
        body: String,
        exit_code: Option<i32>,
        failed: bool,
        is_error: bool,
        rewritten: Option<String>,
    },
    Usage {
        summary: String,
    },
    RtkSavings {
        summary: String,
    },
    Error {
        message: String,
    },
}

impl EventItem {
    pub fn from_run_event(ev: &RunEvent) -> Self {
        let time = time_hms(ev.ts);
        let body = match &ev.event {
            AgentEvent::Status { status, error } => EventBody::Status {
                status: *status,
                error: error.clone(),
            },
            AgentEvent::UserMessage { text } => EventBody::UserMessage { text: text.clone() },
            AgentEvent::AssistantMessage { text } => {
                EventBody::AssistantMessage { text: text.clone() }
            }
            AgentEvent::ToolCall { name, args, .. } => {
                let label = if name == "shell" {
                    format!("$ {}", args["command"].as_str().unwrap_or("?"))
                } else {
                    let target = args["path"]
                        .as_str()
                        .or_else(|| args["hash"].as_str())
                        .unwrap_or("");
                    format!("{name} {target}")
                };
                EventBody::ToolCall { label }
            }
            AgentEvent::ToolResult {
                output,
                is_error,
                exit_code,
                rewritten,
                ..
            } => {
                let body = output
                    .split_once("\n---\n")
                    .map_or_else(|| output.clone(), |(_, b)| b.to_owned());
                let lines = body.lines().count();
                let failed = *is_error || exit_code.is_some_and(|c| c != 0);
                EventBody::ToolResult {
                    summary_label: format!("output · {lines} lines"),
                    body,
                    exit_code: *exit_code,
                    failed,
                    is_error: *is_error,
                    rewritten: rewritten.clone(),
                }
            }
            AgentEvent::Usage(u) => EventBody::Usage {
                summary: format!(
                    "model call · {} in ({} cached) · {} out · {}",
                    tokens(u.input_tokens),
                    tokens(u.cache_read_tokens),
                    tokens(u.output_tokens),
                    format_usd(u.cost_micros)
                ),
            },
            AgentEvent::RtkSavings(r) => EventBody::RtkSavings {
                summary: format!(
                    "rtk saved {} tokens across {} commands",
                    tokens(r.saved_tokens),
                    r.commands
                ),
            },
            AgentEvent::Error { message } => EventBody::Error {
                message: message.clone(),
            },
        };
        Self {
            seq: ev.seq,
            time,
            body,
        }
    }
}

#[derive(Default)]
struct RunStreamTracker {
    last_seq: Option<u64>,
    latest_status: Option<(RunStatus, Option<String>, Timestamp)>,
    active_cancel: Option<StreamCancel>,
}

#[derive(Clone, Copy)]
pub struct RunViewModel {
    id: RunId,
    summary: RwSignal<Option<RunSummary>>,
    event_items: RwSignal<Vec<EventItem>>,
    stream_totals: RwSignal<RunTotals>,
    error: RwSignal<Option<String>>,
    live: RwSignal<bool>,
    gate: StoredValue<RequestGate>,
    tracker: StoredValue<Mutex<RunStreamTracker>>,
    auth: AuthSession,
}

impl RunViewModel {
    pub fn new(id: RunId, auth: AuthSession) -> Self {
        let vm = Self {
            id,
            summary: RwSignal::new(None),
            event_items: RwSignal::new(Vec::new()),
            stream_totals: RwSignal::new(RunTotals::default()),
            error: RwSignal::new(None),
            live: RwSignal::new(true),
            gate: StoredValue::new(RequestGate::default()),
            tracker: StoredValue::new(Mutex::new(RunStreamTracker::default())),
            auth,
        };

        Effect::new(move |_| {
            let _ = auth.revision().get();
            vm.connect();
        });

        on_cleanup(move || vm.disconnect());

        vm
    }

    #[cfg(test)]
    pub fn new_detached(id: RunId, auth: AuthSession) -> Self {
        Self {
            id,
            summary: RwSignal::new(None),
            event_items: RwSignal::new(Vec::new()),
            stream_totals: RwSignal::new(RunTotals::default()),
            error: RwSignal::new(None),
            live: RwSignal::new(true),
            gate: StoredValue::new(RequestGate::default()),
            tracker: StoredValue::new(Mutex::new(RunStreamTracker::default())),
            auth,
        }
    }

    pub fn id_label(&self) -> String {
        self.id.to_string()
    }

    pub fn error(&self) -> ReadSignal<Option<String>> {
        self.error.read_only()
    }

    pub fn is_live(&self) -> ReadSignal<bool> {
        self.live.read_only()
    }

    pub fn event_items(&self) -> ReadSignal<Vec<EventItem>> {
        self.event_items.read_only()
    }

    pub fn header_meta(&self) -> Signal<Option<RunHeaderMeta>> {
        let summary = self.summary;
        let auth = self.auth;
        Signal::derive(move || {
            summary.with(|s| {
                s.as_ref().map(|run| {
                    let may_cancel = auth.can_cancel_run(run);
                    RunHeaderMeta::from_summary(run, may_cancel, now_millis())
                })
            })
        })
    }

    pub fn header_stats(&self) -> Signal<Option<RunStatsView>> {
        let summary = self.summary;
        let stream_totals = self.stream_totals;
        Signal::derive(move || {
            let totals = stream_totals.get();
            summary.with(|s| {
                s.as_ref()
                    .map(|run| RunStatsView::from_totals(totals.merged_with(run)))
            })
        })
    }

    pub fn begin_summary_request(&self) -> u64 {
        self.gate.with_value(RequestGate::next)
    }

    pub fn apply_summary_result(&self, ticket: u64, result: Result<RunDetail, ApiError>) {
        if self.summary.is_disposed() || !self.gate.with_value(|g| g.is_latest(ticket)) {
            return;
        }
        match result {
            Ok(mut detail) => {
                // Reconcile if a newer Status event arrived on SSE before `get_run` finished.
                let buffered_status = self
                    .tracker
                    .with_value(|m| m.lock().ok().and_then(|t| t.latest_status.clone()));
                if let Some((status, err, ts)) = buffered_status
                    && ts >= detail.run.updated_at
                {
                    detail.run.status = status;
                    detail.run.error = err;
                    detail.run.updated_at = ts;
                }
                self.summary.set(Some(detail.run));
            }
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                    return;
                }
                self.error.set(Some(err.to_string()));
            }
        }
    }

    pub fn apply_stream_message(&self, msg: StreamMessage) {
        if self.event_items.is_disposed() {
            return;
        }
        match msg {
            StreamMessage::Event(ev) => {
                let accepted = self.tracker.with_value(|m| {
                    let Ok(mut t) = m.lock() else {
                        return false;
                    };
                    if t.last_seq.is_some_and(|last| ev.seq <= last) {
                        return false;
                    }
                    t.last_seq = Some(ev.seq);
                    if let AgentEvent::Status { status, error } = &ev.event {
                        t.latest_status = Some((*status, error.clone(), ev.ts));
                    }
                    true
                });
                if !accepted {
                    return;
                }

                if let AgentEvent::Status { status, error } = &ev.event {
                    self.summary.update(|s| {
                        if let Some(s) = s {
                            s.status = *status;
                            s.error.clone_from(error);
                            s.updated_at = ev.ts;
                        }
                    });
                }
                if let AgentEvent::Usage(u) = &ev.event {
                    self.stream_totals.update(|totals| totals.add_usage(u));
                }
                let projected = EventItem::from_run_event(&ev);
                self.event_items.update(|items| items.push(projected));
            }
            StreamMessage::ClosedWithError(message) => {
                self.error.set(Some(message));
                self.live.set(false);
            }
            StreamMessage::Ended => {
                self.live.set(false);
            }
        }
    }

    pub fn apply_cancel_result(&self, result: Result<(), ApiError>) {
        if self.error.is_disposed() {
            return;
        }
        if let Err(err) = result {
            if err.is_unauthorized() {
                self.auth.handle_unauthorized();
                return;
            }
            self.error.set(Some(err.to_string()));
        }
    }

    pub fn cancel(&self) {
        let vm = *self;
        let id = self.id;
        spawn_local(async move {
            let res = model::cancel_run(id).await;
            vm.apply_cancel_result(res);
        });
    }

    fn connect(&self) {
        self.disconnect();
        if self.live.is_disposed() {
            return;
        }
        self.error.set(None);
        self.live.set(true);

        let vm = *self;
        let id = self.id;
        let ticket = self.begin_summary_request();
        spawn_local(async move {
            let res = model::get_run(id).await;
            vm.apply_summary_result(ticket, res);
        });

        let cancel_handle = model::open_event_stream(id, move |msg| vm.apply_stream_message(msg));
        self.tracker.with_value(|m| {
            if let Ok(mut t) = m.lock() {
                t.active_cancel = Some(cancel_handle);
            }
        });
    }

    fn disconnect(&self) {
        self.tracker.with_value(|m| {
            if let Ok(mut t) = m.lock()
                && let Some(mut cancel) = t.active_cancel.take()
            {
                cancel.cancel();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use jiff::{civil::datetime, tz::Offset};
    use valerie_types::{Role, RtkSavings, UserProfile};

    use super::*;
    use crate::features::auth::viewmodel::AuthState;

    fn authed(email: Option<&str>, role: Role) -> AuthSession {
        AuthSession::new_with_state(AuthState::Authenticated {
            profile: UserProfile::for_role(email.map(str::to_owned), None, role),
        })
    }

    fn nil_id() -> RunId {
        "00000000-0000-0000-0000-000000000000".parse().unwrap()
    }

    fn summary(status: RunStatus, source: RunSource, actor: Option<&str>, sec: i8) -> RunSummary {
        let ts = Offset::UTC
            .to_timestamp(datetime(2026, 11, 30, 12, 0, sec, 0))
            .unwrap();
        RunSummary {
            run_id: nil_id(),
            status,
            source,
            actor: actor.map(str::to_owned),
            prompt: "task".into(),
            model: "claude-opus-5-5".into(),
            repo: None,
            error: None,
            created_at: ts,
            updated_at: ts,
            input_tokens: 100,
            output_tokens: 50,
            cost_micros: 1_000,
        }
    }

    #[test]
    fn parses_run_id_param() {
        let id = nil_id();
        assert_eq!(parse_run_id(Some(id.to_string())), Some(id));
        assert_eq!(parse_run_id(Some("not-a-uuid".into())), None);
        assert_eq!(parse_run_id(None), None);
    }

    #[test]
    fn projects_all_agent_event_variants() {
        let ts = Offset::UTC
            .to_timestamp(datetime(2026, 11, 30, 8, 9, 10, 0))
            .unwrap();
        let make = |seq, event| RunEvent {
            run_id: nil_id(),
            seq,
            ts,
            event,
        };

        let shell_call = EventItem::from_run_event(&make(
            1,
            AgentEvent::ToolCall {
                call_id: "c1".into(),
                name: "shell".into(),
                args: serde_json::json!({"command": "cargo test"}),
            },
        ));
        assert_eq!(shell_call.time, "08:09:10");
        assert_eq!(
            shell_call.body,
            EventBody::ToolCall {
                label: "$ cargo test".into()
            }
        );

        let read_call = EventItem::from_run_event(&make(
            2,
            AgentEvent::ToolCall {
                call_id: "c2".into(),
                name: "Read".into(),
                args: serde_json::json!({"path": "src/main.rs"}),
            },
        ));
        assert_eq!(
            read_call.body,
            EventBody::ToolCall {
                label: "Read src/main.rs".into()
            }
        );

        let tool_result = EventItem::from_run_event(&make(
            3,
            AgentEvent::ToolResult {
                call_id: "c1".into(),
                name: "shell".into(),
                output: "exit_code: 1\n---\nline1\nline2".into(),
                is_error: false,
                exit_code: Some(1),
                rewritten: Some("rtk cargo test".into()),
            },
        ));
        assert_eq!(
            tool_result.body,
            EventBody::ToolResult {
                summary_label: "output · 2 lines".into(),
                body: "line1\nline2".into(),
                exit_code: Some(1),
                failed: true,
                is_error: false,
                rewritten: Some("rtk cargo test".into()),
            }
        );

        let usage = EventItem::from_run_event(&make(
            4,
            AgentEvent::Usage(Usage {
                input_tokens: 2_000,
                cache_read_tokens: 1_000,
                output_tokens: 500,
                cost_micros: 15_000,
                ..Default::default()
            }),
        ));
        assert_eq!(
            usage.body,
            EventBody::Usage {
                summary: "model call · 2.0k in (1.0k cached) · 500 out · $0.01".into()
            }
        );

        let rtk = EventItem::from_run_event(&make(
            5,
            AgentEvent::RtkSavings(RtkSavings {
                commands: 3,
                saved_tokens: 4_500,
                ..Default::default()
            }),
        ));
        assert_eq!(
            rtk.body,
            EventBody::RtkSavings {
                summary: "rtk saved 4.5k tokens across 3 commands".into()
            }
        );
    }

    #[test]
    fn run_viewmodel_deduplicates_events_reconciles_status_and_enforces_cancel_rbac() {
        let owner = Owner::new();
        owner.with(|| {
            let id = nil_id();
            let vm = RunViewModel::new_detached(id, authed(Some("bob@x.com"), Role::Member));

            // Newer SSE status arrives BEFORE `get_run` resolves.
            let later = Offset::UTC
                .to_timestamp(datetime(2026, 11, 30, 12, 0, 20, 0))
                .unwrap();
            let status_ev = RunEvent {
                run_id: id,
                seq: 1,
                ts: later,
                event: AgentEvent::Status {
                    status: RunStatus::Succeeded,
                    error: None,
                },
            };
            vm.apply_stream_message(StreamMessage::Event(status_ev.clone()));
            // Duplicate seq on reconnect is dropped.
            vm.apply_stream_message(StreamMessage::Event(status_ev));
            assert_eq!(vm.event_items().get_untracked().len(), 1);

            // Usage event applied once even if replayed.
            let usage_ev = RunEvent {
                run_id: id,
                seq: 2,
                ts: later,
                event: AgentEvent::Usage(Usage {
                    input_tokens: 1_200,
                    output_tokens: 300,
                    cost_micros: 50_000,
                    ..Default::default()
                }),
            };
            vm.apply_stream_message(StreamMessage::Event(usage_ev.clone()));
            vm.apply_stream_message(StreamMessage::Event(usage_ev));

            // `get_run` returns older `Running` snapshot; newer SSE `Succeeded` must win.
            let t1 = vm.begin_summary_request();
            let t2 = vm.begin_summary_request();
            vm.apply_summary_result(
                t2,
                Ok(RunDetail {
                    run: summary(
                        RunStatus::Running,
                        RunSource::Backend,
                        Some("alice@x.com"),
                        10,
                    ),
                    events: vec![],
                }),
            );
            // Stale ticket t1 ignored.
            vm.apply_summary_result(t1, Err(ApiError::Network("stale".into())));
            assert_eq!(vm.error().get_untracked(), None);

            let meta = vm.header_meta().get_untracked().unwrap();
            assert_eq!(meta.status, RunStatus::Succeeded);
            assert!(!meta.cancellable);

            let stats = vm.header_stats().get_untracked().unwrap();
            assert_eq!(stats.input_tokens_label, "1.2k");
            assert_eq!(stats.output_tokens_label, "300");
            assert_eq!(stats.cost_label, "$0.05");

            vm.apply_stream_message(StreamMessage::Ended);
            assert!(!vm.is_live().get_untracked());
        });
    }

    #[test]
    fn header_cancellable_respects_rbac_and_cli_source() {
        let owner = Owner::new();
        owner.with(|| {
            let id = nil_id();
            let active_alice = summary(
                RunStatus::Running,
                RunSource::Backend,
                Some("alice@x.com"),
                1,
            );

            // Member viewing someone else's active backend run cannot cancel.
            let bob_vm = RunViewModel::new_detached(id, authed(Some("bob@x.com"), Role::Member));
            let t = bob_vm.begin_summary_request();
            bob_vm.apply_summary_result(
                t,
                Ok(RunDetail {
                    run: active_alice.clone(),
                    events: vec![],
                }),
            );
            assert!(!bob_vm.header_meta().get_untracked().unwrap().cancellable);

            // Lead viewing someone else's active backend run CAN cancel.
            let lead_vm = RunViewModel::new_detached(id, authed(Some("lead@x.com"), Role::Lead));
            let t = lead_vm.begin_summary_request();
            lead_vm.apply_summary_result(
                t,
                Ok(RunDetail {
                    run: active_alice,
                    events: vec![],
                }),
            );
            assert!(lead_vm.header_meta().get_untracked().unwrap().cancellable);

            // Even Admin cannot cancel an interactive CLI session from the dashboard.
            let admin_vm = RunViewModel::new_detached(id, authed(None, Role::Admin));
            let t = admin_vm.begin_summary_request();
            admin_vm.apply_summary_result(
                t,
                Ok(RunDetail {
                    run: summary(RunStatus::Running, RunSource::Cli, Some("alice@x.com"), 1),
                    events: vec![],
                }),
            );
            assert!(!admin_vm.header_meta().get_untracked().unwrap().cancellable);
        });
    }
}
