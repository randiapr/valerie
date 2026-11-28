// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Runs list + "start a run" form.

use std::time::Duration;

use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::components::A;
use leptos_router::hooks::use_navigate;
use valerie_types::{CreateRunRequest, RunSource, RunSummary, format_usd};

use crate::api;
use crate::ui::{age, error_alert, status_badge, tokens};

#[component]
pub fn RunsPage() -> impl IntoView {
    let runs = RwSignal::new(Vec::<RunSummary>::new());
    let error = RwSignal::new(None::<String>);
    let loaded = RwSignal::new(false);

    let refresh = move || {
        spawn_local(async move {
            match api::list_runs().await {
                Ok(r) => {
                    runs.set(r);
                    error.set(None);
                }
                Err(e) => error.set(Some(e)),
            }
            loaded.set(true);
        })
    };
    refresh();
    if let Ok(handle) = set_interval_with_handle(refresh, Duration::from_secs(5)) {
        on_cleanup(move || handle.clear());
    }

    view! {
        <div class="flex flex-col gap-6">
            <NewRunForm />
            {move || error.get().map(error_alert)}
            <div class="card bg-base-100 card-border">
                <div class="card-body p-0">
                    <div class="overflow-x-auto">
                        <table class="table table-sm">
                            <thead>
                                <tr>
                                    <th>"Status"</th>
                                    <th>"Task"</th>
                                    <th class="hidden md:table-cell">"Model"</th>
                                    <th class="text-right">"Tokens"</th>
                                    <th class="text-right">"Cost"</th>
                                    <th class="text-right">"Started"</th>
                                </tr>
                            </thead>
                            <tbody>
                                <For
                                    each=move || runs.get()
                                    key=|r| (r.run_id, r.status, r.cost_micros, r.updated_at)
                                    children=move |r| view! { <RunRow run=r /> }
                                />
                            </tbody>
                        </table>
                    </div>
                    <Show when=move || loaded.get() && runs.with(Vec::is_empty)>
                        <p class="p-6 text-center text-base-content/60">
                            "No runs yet. Start one above, or run "
                            <code class="font-mono">"valerie"</code>
                            " in a project folder for an interactive session."
                        </p>
                    </Show>
                </div>
            </div>
        </div>
    }
}

#[component]
fn RunRow(run: RunSummary) -> impl IntoView {
    let href = format!("/runs/{}", run.run_id);
    let prompt: String = run.prompt.chars().take(120).collect();
    view! {
        <tr class="hover:bg-base-200">
            <td>{status_badge(run.status, true)}</td>
            <td class="max-w-md">
                <A href=href attr:class="link link-hover line-clamp-2">{prompt}</A>
                <div class="flex flex-wrap items-center gap-1 text-xs text-base-content/50">
                    {(run.source == RunSource::Cli).then(|| view! { <span class="badge badge-xs badge-soft badge-info">"CLI"</span> })}
                    {run.actor.map(|a| view! { <span class="truncate">{a}</span> })}
                    {run.repo.map(|r| view! { <span class="truncate font-mono">{r}</span> })}
                </div>
            </td>
            <td class="hidden md:table-cell font-mono text-xs">{run.model}</td>
            <td class="text-right tabular-nums">
                {tokens(run.input_tokens)}" / "{tokens(run.output_tokens)}
            </td>
            <td class="text-right tabular-nums">{format_usd(run.cost_micros)}</td>
            <td class="text-right text-base-content/60 whitespace-nowrap">{age(run.created_at)}</td>
        </tr>
    }
}

#[component]
fn NewRunForm() -> impl IntoView {
    let prompt = RwSignal::new(String::new());
    let repo = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let navigate = use_navigate();

    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let text = prompt.get_untracked();
        if text.trim().is_empty() {
            return;
        }
        let repo = repo.get_untracked();
        let navigate = navigate.clone();
        busy.set(true);
        spawn_local(async move {
            let req = CreateRunRequest {
                prompt: text,
                repo: (!repo.trim().is_empty()).then(|| repo.trim().to_owned()),
                ..CreateRunRequest::default()
            };
            match api::create_run(&req).await {
                Ok(id) => navigate(&format!("/runs/{id}"), Default::default()),
                Err(e) => error.set(Some(e)),
            }
            busy.set(false);
        });
    };

    view! {
        <form class="card bg-base-100 card-border" on:submit=submit>
            <div class="card-body gap-3">
                <h2 class="card-title text-base">"Start a run"</h2>
                <textarea
                    class="textarea w-full min-h-24"
                    placeholder="Describe the task, e.g. \"add a --json flag to the export command and test it\""
                    prop:value=prompt
                    on:input=move |ev| prompt.set(event_target_value(&ev))
                ></textarea>
                <div class="flex flex-col gap-3 md:flex-row md:items-center">
                    <input
                        type="text"
                        class="input w-full md:flex-1"
                        placeholder="Git repo to clone (optional, https:// or git@)"
                        prop:value=repo
                        on:input=move |ev| repo.set(event_target_value(&ev))
                    />
                    <button class="btn btn-primary" type="submit" disabled=move || busy.get()>
                        {move || busy.get().then(|| view! { <span class="loading loading-spinner loading-sm"></span> })}
                        "Start run"
                    </button>
                </div>
                {move || error.get().map(error_alert)}
            </div>
        </form>
    }
}
