// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Runs ViewModels: [`RunsViewModel`] (list + polling + RBAC) and [`NewRunFormViewModel`].

use std::time::Duration;

use jiff::Timestamp;
use leptos::prelude::*;
use leptos::task::spawn_local;
use valerie_types::{
    CreateRunRequest, Permission, RunId, RunSource, RunStatus, RunSummary, format_usd,
};

use super::model;
use crate::features::auth::viewmodel::AuthSession;
use crate::model::RequestGate;
use crate::model::error::ApiError;
use crate::model::time::now_millis;
use crate::ui::format::{age_from, tokens, truncate_chars};

const PROMPT_PREVIEW_CHARS: usize = 120;
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Display-ready projection of one [`RunSummary`] row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRowItem {
    pub run_id: RunId,
    pub status: RunStatus,
    pub updated_at: Timestamp,
    pub cost_micros: i64,
    pub href: String,
    pub prompt_preview: String,
    pub is_cli: bool,
    pub actor: Option<String>,
    pub repo: Option<String>,
    pub model: String,
    pub tokens_label: String,
    pub cost_label: String,
    pub started_label: String,
}

impl RunRowItem {
    pub fn from_summary(run: RunSummary, now_ms: i64) -> Self {
        Self {
            run_id: run.run_id,
            status: run.status,
            updated_at: run.updated_at,
            cost_micros: run.cost_micros,
            href: model::run_detail_path(run.run_id),
            prompt_preview: truncate_chars(&run.prompt, PROMPT_PREVIEW_CHARS),
            is_cli: run.source == RunSource::Cli,
            actor: run.actor,
            repo: run.repo,
            model: run.model,
            tokens_label: format!(
                "{} / {}",
                tokens(run.input_tokens),
                tokens(run.output_tokens)
            ),
            cost_label: format_usd(run.cost_micros),
            started_label: age_from(run.created_at, now_ms),
        }
    }
}

#[derive(Clone, Copy)]
pub struct RunsViewModel {
    runs: RwSignal<Vec<RunSummary>>,
    error: RwSignal<Option<String>>,
    loaded: RwSignal<bool>,
    gate: StoredValue<RequestGate>,
    auth: AuthSession,
}

impl RunsViewModel {
    pub fn new(auth: AuthSession) -> Self {
        let vm = Self {
            runs: RwSignal::new(Vec::new()),
            error: RwSignal::new(None),
            loaded: RwSignal::new(false),
            gate: StoredValue::new(RequestGate::default()),
            auth,
        };

        Effect::new(move |_| {
            let _ = auth.revision().get();
            vm.refresh();
        });

        if let Ok(handle) = set_interval_with_handle(move || vm.refresh(), POLL_INTERVAL) {
            on_cleanup(move || handle.clear());
        }

        vm
    }

    #[cfg(test)]
    pub fn new_detached(auth: AuthSession) -> Self {
        Self {
            runs: RwSignal::new(Vec::new()),
            error: RwSignal::new(None),
            loaded: RwSignal::new(false),
            gate: StoredValue::new(RequestGate::default()),
            auth,
        }
    }

    pub fn rows(&self) -> Signal<Vec<RunRowItem>> {
        let runs = self.runs;
        Signal::derive(move || {
            let now_ms = now_millis();
            runs.with(|list| {
                list.iter()
                    .cloned()
                    .map(|r| RunRowItem::from_summary(r, now_ms))
                    .collect()
            })
        })
    }

    pub fn error(&self) -> ReadSignal<Option<String>> {
        self.error.read_only()
    }

    pub fn is_empty(&self) -> Signal<bool> {
        let loaded = self.loaded;
        let runs = self.runs;
        Signal::derive(move || loaded.get() && runs.with(Vec::is_empty))
    }

    pub fn can_create_run(&self) -> Signal<bool> {
        let auth = self.auth;
        Signal::derive(move || auth.has_permission(Permission::RunsCreate))
    }

    pub fn begin_request(&self) -> u64 {
        self.gate.with_value(RequestGate::next)
    }

    pub fn apply_fetch_result(&self, ticket: u64, result: Result<Vec<RunSummary>, ApiError>) {
        if self.runs.is_disposed() || !self.gate.with_value(|g| g.is_latest(ticket)) {
            return;
        }
        match result {
            Ok(list) => {
                self.runs.set(list);
                self.error.set(None);
            }
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                    return;
                }
                self.error.set(Some(err.to_string()));
            }
        }
        self.loaded.set(true);
    }

    pub fn refresh(&self) {
        let vm = *self;
        let ticket = self.begin_request();
        spawn_local(async move {
            let res = model::list_runs().await;
            vm.apply_fetch_result(ticket, res);
        });
    }
}

#[derive(Clone, Copy)]
pub struct NewRunFormViewModel {
    prompt: RwSignal<String>,
    repo: RwSignal<String>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    auth: AuthSession,
}

impl NewRunFormViewModel {
    pub fn new(auth: AuthSession) -> Self {
        Self {
            prompt: RwSignal::new(String::new()),
            repo: RwSignal::new(String::new()),
            busy: RwSignal::new(false),
            error: RwSignal::new(None),
            auth,
        }
    }

    pub fn prompt(&self) -> ReadSignal<String> {
        self.prompt.read_only()
    }

    pub fn repo(&self) -> ReadSignal<String> {
        self.repo.read_only()
    }

    pub fn busy(&self) -> ReadSignal<bool> {
        self.busy.read_only()
    }

    pub fn error(&self) -> ReadSignal<Option<String>> {
        self.error.read_only()
    }

    pub fn set_prompt(&self, value: String) {
        self.prompt.set(value);
    }

    pub fn set_repo(&self, value: String) {
        self.repo.set(value);
    }

    pub fn begin_submit(&self) -> Option<CreateRunRequest> {
        if self.busy.get_untracked() {
            return None;
        }
        let req = model::build_create_run_request(
            &self.prompt.get_untracked(),
            &self.repo.get_untracked(),
        )?;
        self.busy.set(true);
        self.error.set(None);
        Some(req)
    }

    pub fn finish_submit(&self, result: Result<RunId, ApiError>) -> Option<RunId> {
        if self.busy.is_disposed() {
            return None;
        }
        self.busy.set(false);
        match result {
            Ok(id) => Some(id),
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                    return None;
                }
                self.error.set(Some(err.to_string()));
                None
            }
        }
    }

    pub fn submit(&self, on_created: impl FnOnce(String) + 'static) {
        let Some(req) = self.begin_submit() else {
            return;
        };
        let vm = *self;
        spawn_local(async move {
            let res = model::create_run(&req).await;
            if let Some(id) = vm.finish_submit(res) {
                on_created(model::run_detail_path(id));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use jiff::{civil::datetime, tz::Offset};
    use valerie_types::{Role, UserProfile};

    use super::*;
    use crate::features::auth::viewmodel::AuthState;

    fn authed_session(role: Role) -> AuthSession {
        AuthSession::new_with_state(AuthState::Authenticated {
            profile: UserProfile::for_role(Some("u@x.com".into()), Some("User".into()), role),
        })
    }

    fn sample_summary(prompt: &str, source: RunSource) -> RunSummary {
        let ts = Offset::UTC
            .to_timestamp(datetime(2026, 11, 30, 12, 0, 0, 0))
            .unwrap();
        RunSummary {
            run_id: "00000000-0000-0000-0000-000000000000".parse().unwrap(),
            status: RunStatus::Running,
            source,
            actor: Some("alice@example.com".into()),
            prompt: prompt.into(),
            model: "claude-opus-5-5".into(),
            repo: Some("github.com/org/repo".into()),
            error: None,
            created_at: ts,
            updated_at: ts,
            input_tokens: 1_500,
            output_tokens: 420,
            cost_micros: 12_500,
        }
    }

    #[test]
    fn projects_run_summary_row_item() {
        let long_prompt = "a".repeat(150);
        let summary = sample_summary(&long_prompt, RunSource::Cli);
        let now_ms = summary.created_at.as_millisecond() + 180_000;
        let row = RunRowItem::from_summary(summary, now_ms);

        assert_eq!(row.prompt_preview.chars().count(), 120);
        assert!(row.is_cli);
        assert_eq!(row.tokens_label, "1.5k / 420");
        assert_eq!(row.cost_label, "$0.01");
        assert_eq!(row.started_label, "3m ago");
        assert_eq!(row.href, "/runs/00000000-0000-0000-0000-000000000000");
    }

    #[test]
    fn runs_viewmodel_handles_empty_error_and_stale_responses() {
        let owner = Owner::new();
        owner.with(|| {
            let vm = RunsViewModel::new_detached(authed_session(Role::Member));
            assert!(!vm.is_empty().get_untracked());
            assert!(vm.can_create_run().get_untracked());

            let t1 = vm.begin_request();
            let t2 = vm.begin_request();

            // Latest response arrives first with one run.
            vm.apply_fetch_result(t2, Ok(vec![sample_summary("newest", RunSource::Backend)]));
            assert_eq!(vm.rows().get_untracked().len(), 1);
            assert!(!vm.is_empty().get_untracked());

            // Stale error from t1 must be ignored.
            vm.apply_fetch_result(t1, Err(ApiError::Network("stale error".into())));
            assert_eq!(vm.error().get_untracked(), None);
            assert_eq!(vm.rows().get_untracked().len(), 1);

            // Empty list sets is_empty = true.
            let t3 = vm.begin_request();
            vm.apply_fetch_result(t3, Ok(vec![]));
            assert!(vm.is_empty().get_untracked());
        });
    }

    #[test]
    fn new_run_form_viewmodel_guards_double_submit_and_tracks_errors() {
        let owner = Owner::new();
        owner.with(|| {
            let vm = NewRunFormViewModel::new(authed_session(Role::Member));
            assert!(vm.begin_submit().is_none());

            vm.set_prompt("add json export".into());
            vm.set_repo("  https://github.com/org/repo ".into());
            let req = vm.begin_submit().unwrap();
            assert_eq!(req.prompt, "add json export");
            assert_eq!(req.repo.as_deref(), Some("https://github.com/org/repo"));
            assert!(vm.busy().get_untracked());

            // Double submit rejected while busy.
            assert!(vm.begin_submit().is_none());

            let failed = vm.finish_submit(Err(ApiError::Http {
                status: 400,
                message: "bad repo".into(),
            }));
            assert_eq!(failed, None);
            assert!(!vm.busy().get_untracked());
            assert_eq!(vm.error().get_untracked().as_deref(), Some("400: bad repo"));

            // Retry clears prior error and succeeds.
            assert!(vm.begin_submit().is_some());
            assert_eq!(vm.error().get_untracked(), None);
            let id: RunId = "00000000-0000-0000-0000-000000000000".parse().unwrap();
            assert_eq!(vm.finish_submit(Ok(id)), Some(id));
            assert!(!vm.busy().get_untracked());
        });
    }
}
