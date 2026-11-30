// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Usage Views: declarative [`UsagePage`], [`UsageStats`], and [`UsageTable`].

use leptos::prelude::*;

use super::viewmodel::{UsageRowView, UsageSummaryView, UsageViewModel};
use crate::features::auth::viewmodel::AuthSession;
use crate::ui::components::ErrorAlert;

#[component]
pub fn UsagePage() -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = UsageViewModel::new(auth);

    view! {
        <div class="flex flex-col gap-4">
            <div class="flex flex-col gap-2 md:flex-row md:items-center md:justify-between">
                <h1 class="text-xl font-semibold">"Usage"</h1>
                <div role="tablist" class="tabs tabs-box tabs-sm">
                    {UsageViewModel::period_options()
                        .iter()
                        .copied()
                        .map(|n| {
                            view! {
                                <button
                                    type="button"
                                    role="tab"
                                    class=move || if vm.days().get() == n { "tab tab-active" } else { "tab" }
                                    on:click=move |_| vm.select_days(n)
                                >
                                    {format!("{n} days")}
                                </button>
                            }
                        })
                        .collect_view()}
                </div>
            </div>
            {move || vm.error().get().map(|msg| view! { <ErrorAlert message=msg /> })}
            {move || vm.summary().get().map(|data| view! {
                <UsageStats data=data.clone() />
                <UsageTable rows=data.rows />
            })}
        </div>
    }
}

#[component]
fn UsageStats(data: UsageSummaryView) -> impl IntoView {
    view! {
        <div class="stats stats-vertical md:stats-horizontal bg-base-100 border border-base-300">
            <div class="stat">
                <div class="stat-title">"Estimated cost"</div>
                <div class="stat-value">{data.total_cost}</div>
            </div>
            <div class="stat">
                <div class="stat-title">"Input tokens"</div>
                <div class="stat-value">{data.input_tokens}</div>
                <div class="stat-desc">{data.cache_hit_desc}</div>
            </div>
            <div class="stat">
                <div class="stat-title">"Output tokens"</div>
                <div class="stat-value">{data.output_tokens}</div>
            </div>
            <div class="stat">
                <div class="stat-title">"Saved by rtk"</div>
                <div class="stat-value">{data.rtk_saved_tokens}</div>
                <div class="stat-desc">{data.rtk_commands_desc}</div>
            </div>
        </div>
    }
}

#[component]
fn UsageTable(rows: Vec<UsageRowView>) -> impl IntoView {
    view! {
        <div class="card bg-base-100 card-border">
            <div class="overflow-x-auto">
                <table class="table table-sm">
                    <thead>
                        <tr>
                            <th>"Day"</th>
                            <th>"Model"</th>
                            <th class="text-right">"Calls"</th>
                            <th class="text-right">"Input"</th>
                            <th class="text-right">"Output"</th>
                            <th class="text-right">"Cost"</th>
                        </tr>
                    </thead>
                    <tbody>
                        {rows
                            .into_iter()
                            .map(|r| {
                                view! {
                                    <tr>
                                        <td class="tabular-nums">{r.day}</td>
                                        <td class="font-mono text-xs">{r.model}</td>
                                        <td class="text-right tabular-nums">{r.calls}</td>
                                        <td class="text-right tabular-nums">{r.input_tokens}</td>
                                        <td class="text-right tabular-nums">{r.output_tokens}</td>
                                        <td class="text-right tabular-nums">{r.cost}</td>
                                    </tr>
                                }
                            })
                            .collect_view()}
                    </tbody>
                </table>
            </div>
        </div>
    }
}
