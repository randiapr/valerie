// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Usage over time: cost, tokens and rtk savings.

use leptos::prelude::*;
use leptos::task::spawn_local;
use valerie_types::{UsageSummary, format_usd};

use crate::api;
use crate::ui::{error_alert, tokens};

#[component]
pub fn UsagePage() -> impl IntoView {
    let days = RwSignal::new(30u32);
    let data = RwSignal::new(None::<UsageSummary>);
    let error = RwSignal::new(None::<String>);

    Effect::new(move |_| {
        let d = days.get();
        spawn_local(async move {
            match api::usage(d).await {
                Ok(u) => {
                    data.set(Some(u));
                    error.set(None);
                }
                Err(e) => error.set(Some(e)),
            }
        });
    });

    let tab = move |n: u32| {
        view! {
            <button
                role="tab"
                class=move || if days.get() == n { "tab tab-active" } else { "tab" }
                on:click=move |_| days.set(n)
            >
                {format!("{n} days")}
            </button>
        }
    };

    view! {
        <div class="flex flex-col gap-4">
            <div class="flex flex-col gap-2 md:flex-row md:items-center md:justify-between">
                <h1 class="text-xl font-semibold">"Usage"</h1>
                <div role="tablist" class="tabs tabs-box tabs-sm">{tab(7)}{tab(30)}{tab(90)}</div>
            </div>
            {move || error.get().map(error_alert)}
            {move || data.get().map(|u| {
                let input: u64 = u.rows.iter().map(|r| r.input_tokens).sum();
                let output: u64 = u.rows.iter().map(|r| r.output_tokens).sum();
                let cached: u64 = u.rows.iter().map(|r| r.cache_read_tokens).sum();
                let cache_pct = (cached * 100).checked_div(input).unwrap_or(0);
                view! {
                    <div class="stats stats-vertical md:stats-horizontal bg-base-100 border border-base-300">
                        <div class="stat">
                            <div class="stat-title">"Estimated cost"</div>
                            <div class="stat-value">{format_usd(u.total_cost_micros)}</div>
                        </div>
                        <div class="stat">
                            <div class="stat-title">"Input tokens"</div>
                            <div class="stat-value">{tokens(input)}</div>
                            <div class="stat-desc">{format!("{cache_pct}% from prompt cache")}</div>
                        </div>
                        <div class="stat">
                            <div class="stat-title">"Output tokens"</div>
                            <div class="stat-value">{tokens(output)}</div>
                        </div>
                        <div class="stat">
                            <div class="stat-title">"Saved by rtk"</div>
                            <div class="stat-value">{tokens(u.rtk_saved_tokens)}</div>
                            <div class="stat-desc">{format!("across {} commands", u.rtk_commands)}</div>
                        </div>
                    </div>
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
                                    {u.rows.into_iter().rev().map(|r| view! {
                                        <tr>
                                            <td class="tabular-nums">{r.day}</td>
                                            <td class="font-mono text-xs">{r.model}</td>
                                            <td class="text-right tabular-nums">{r.calls}</td>
                                            <td class="text-right tabular-nums">{tokens(r.input_tokens)}</td>
                                            <td class="text-right tabular-nums">{tokens(r.output_tokens)}</td>
                                            <td class="text-right tabular-nums">{format_usd(r.cost_micros)}</td>
                                        </tr>
                                    }).collect_view()}
                                </tbody>
                            </table>
                        </div>
                    </div>
                }
            })}
        </div>
    }
}
