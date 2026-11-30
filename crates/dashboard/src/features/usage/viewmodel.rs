// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Usage ViewModel: reporting window selection, stale-response guarding, and pure summary
//! aggregation/projection.

use leptos::prelude::*;
use leptos::task::spawn_local;
use valerie_types::{UsageSummary, format_usd};

use super::model;
use crate::features::auth::viewmodel::AuthSession;
use crate::model::RequestGate;
use crate::model::error::ApiError;
use crate::ui::format::tokens;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRowView {
    pub day: String,
    pub model: String,
    pub calls: u64,
    pub input_tokens: String,
    pub output_tokens: String,
    pub cost: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageSummaryView {
    pub total_cost: String,
    pub input_tokens: String,
    pub cache_hit_desc: String,
    pub output_tokens: String,
    pub rtk_saved_tokens: String,
    pub rtk_commands_desc: String,
    pub rows: Vec<UsageRowView>,
}

impl UsageSummaryView {
    pub fn from_summary(summary: &UsageSummary) -> Self {
        let input: u64 = summary
            .rows
            .iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.input_tokens));
        let output: u64 = summary
            .rows
            .iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.output_tokens));
        let cached: u64 = summary
            .rows
            .iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.cache_read_tokens));
        let cache_pct = ((cached as u128) * 100)
            .checked_div(input as u128)
            .unwrap_or(0);

        let rows = summary
            .rows
            .iter()
            .rev()
            .map(|r| UsageRowView {
                day: r.day.clone(),
                model: r.model.clone(),
                calls: r.calls,
                input_tokens: tokens(r.input_tokens),
                output_tokens: tokens(r.output_tokens),
                cost: format_usd(r.cost_micros),
            })
            .collect();

        Self {
            total_cost: format_usd(summary.total_cost_micros),
            input_tokens: tokens(input),
            cache_hit_desc: format!("{cache_pct}% from prompt cache"),
            output_tokens: tokens(output),
            rtk_saved_tokens: tokens(summary.rtk_saved_tokens),
            rtk_commands_desc: format!("across {} commands", summary.rtk_commands),
            rows,
        }
    }
}

#[derive(Clone, Copy)]
pub struct UsageViewModel {
    days: RwSignal<u32>,
    summary: RwSignal<Option<UsageSummaryView>>,
    error: RwSignal<Option<String>>,
    gate: StoredValue<RequestGate>,
    auth: AuthSession,
}

impl UsageViewModel {
    pub fn new(auth: AuthSession) -> Self {
        let vm = Self {
            days: RwSignal::new(model::DEFAULT_DAYS),
            summary: RwSignal::new(None),
            error: RwSignal::new(None),
            gate: StoredValue::new(RequestGate::default()),
            auth,
        };

        Effect::new(move |_| {
            let days = vm.days.get();
            let _ = auth.revision().get();
            vm.load(days);
        });

        vm
    }

    #[cfg(test)]
    pub fn new_detached(auth: AuthSession) -> Self {
        Self {
            days: RwSignal::new(model::DEFAULT_DAYS),
            summary: RwSignal::new(None),
            error: RwSignal::new(None),
            gate: StoredValue::new(RequestGate::default()),
            auth,
        }
    }

    pub fn period_options() -> &'static [u32] {
        &model::PERIOD_OPTIONS
    }

    pub fn days(&self) -> ReadSignal<u32> {
        self.days.read_only()
    }

    pub fn summary(&self) -> ReadSignal<Option<UsageSummaryView>> {
        self.summary.read_only()
    }

    pub fn error(&self) -> ReadSignal<Option<String>> {
        self.error.read_only()
    }

    pub fn select_days(&self, days: u32) {
        self.days.set(days);
    }

    pub fn begin_request(&self) -> u64 {
        self.gate.with_value(RequestGate::next)
    }

    pub fn apply_fetch_result(&self, ticket: u64, result: Result<UsageSummary, ApiError>) {
        if self.summary.is_disposed() || !self.gate.with_value(|g| g.is_latest(ticket)) {
            return;
        }
        match result {
            Ok(data) => {
                self.summary
                    .set(Some(UsageSummaryView::from_summary(&data)));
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
    }

    fn load(&self, days: u32) {
        let vm = *self;
        let ticket = self.begin_request();
        spawn_local(async move {
            let res = model::fetch_usage(days).await;
            vm.apply_fetch_result(ticket, res);
        });
    }
}

#[cfg(test)]
mod tests {
    use valerie_types::{Role, UsageRow, UserProfile};

    use super::*;
    use crate::features::auth::viewmodel::AuthState;

    fn head_session() -> AuthSession {
        AuthSession::new_with_state(AuthState::Authenticated {
            profile: UserProfile::for_role(Some("h@x.com".into()), None, Role::Head),
        })
    }

    #[test]
    fn aggregates_usage_summary_safely_and_reverses_rows() {
        let empty = UsageSummaryView::from_summary(&UsageSummary::default());
        assert_eq!(empty.total_cost, "$0.00");
        assert_eq!(empty.input_tokens, "0");
        assert_eq!(empty.cache_hit_desc, "0% from prompt cache");
        assert!(empty.rows.is_empty());

        let summary = UsageSummary {
            rows: vec![
                UsageRow {
                    day: "2026-11-28".into(),
                    model: "claude-opus-5-5".into(),
                    calls: 2,
                    input_tokens: 1_000,
                    output_tokens: 200,
                    cache_read_tokens: 500,
                    cost_micros: 100_000,
                },
                UsageRow {
                    day: "2026-11-29".into(),
                    model: "gemini-3.5-flash".into(),
                    calls: 5,
                    input_tokens: 3_000,
                    output_tokens: 800,
                    cache_read_tokens: 1_500,
                    cost_micros: 400_000,
                },
            ],
            total_cost_micros: 500_000,
            rtk_saved_tokens: 12_500,
            rtk_commands: 9,
        };
        let view = UsageSummaryView::from_summary(&summary);
        assert_eq!(view.total_cost, "$0.50");
        assert_eq!(view.input_tokens, "4.0k");
        assert_eq!(view.output_tokens, "1.0k");
        assert_eq!(view.cache_hit_desc, "50% from prompt cache");
        assert_eq!(view.rtk_saved_tokens, "12.5k");
        assert_eq!(view.rtk_commands_desc, "across 9 commands");
        assert_eq!(view.rows.len(), 2);
        // Newest day first.
        assert_eq!(view.rows[0].day, "2026-11-29");
        assert_eq!(view.rows[1].day, "2026-11-28");
    }

    #[test]
    fn usage_viewmodel_drops_stale_tab_responses() {
        let owner = Owner::new();
        owner.with(|| {
            let vm = UsageViewModel::new_detached(head_session());
            assert_eq!(vm.days().get_untracked(), 30);

            vm.select_days(90);
            let t_90 = vm.begin_request();
            vm.select_days(7);
            let t_7 = vm.begin_request();

            // 7-day response finishes first.
            vm.apply_fetch_result(
                t_7,
                Ok(UsageSummary {
                    total_cost_micros: 700_000,
                    ..Default::default()
                }),
            );
            assert_eq!(vm.summary().get_untracked().unwrap().total_cost, "$0.70");

            // Slower 90-day response arrives late and must be ignored.
            vm.apply_fetch_result(
                t_90,
                Ok(UsageSummary {
                    total_cost_micros: 9_000_000,
                    ..Default::default()
                }),
            );
            assert_eq!(vm.summary().get_untracked().unwrap().total_cost, "$0.70");
        });
    }
}
