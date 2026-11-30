// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Runs Views: declarative [`RunsPage`], [`RunRow`], and [`NewRunForm`].

use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::use_navigate;

use super::viewmodel::{NewRunFormViewModel, RunRowItem, RunsViewModel};
use crate::features::auth::viewmodel::AuthSession;
use crate::ui::components::{ErrorAlert, StatusBadge};

#[component]
pub fn RunsPage() -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = RunsViewModel::new(auth);

    view! {
        <div class="flex flex-col gap-6">
            <Show when=move || vm.can_create_run().get()>
                <NewRunForm />
            </Show>
            {move || vm.error().get().map(|msg| view! { <ErrorAlert message=msg /> })}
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
                                    each=move || vm.rows().get()
                                    key=|r| (r.run_id, r.status, r.cost_micros, r.updated_at)
                                    children=move |r| view! { <RunRow item=r /> }
                                />
                            </tbody>
                        </table>
                    </div>
                    <Show when=move || vm.is_empty().get()>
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
fn RunRow(item: RunRowItem) -> impl IntoView {
    view! {
        <tr class="hover:bg-base-200">
            <td><StatusBadge status=item.status live=true /></td>
            <td class="max-w-md">
                <A href=item.href attr:class="link link-hover line-clamp-2">{item.prompt_preview}</A>
                <div class="flex flex-wrap items-center gap-1 text-xs text-base-content/50">
                    {item.is_cli.then(|| view! {
                        <span class="badge badge-xs badge-soft badge-info">"CLI"</span>
                    })}
                    {item.actor.map(|a| view! { <span class="truncate">{a}</span> })}
                    {item.repo.map(|r| view! { <span class="truncate font-mono">{r}</span> })}
                </div>
            </td>
            <td class="hidden md:table-cell font-mono text-xs">{item.model}</td>
            <td class="text-right tabular-nums">{item.tokens_label}</td>
            <td class="text-right tabular-nums">{item.cost_label}</td>
            <td class="text-right text-base-content/60 whitespace-nowrap">{item.started_label}</td>
        </tr>
    }
}

#[component]
fn NewRunForm() -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = NewRunFormViewModel::new(auth);
    let navigate = use_navigate();

    let on_submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let navigate = navigate.clone();
        vm.submit(move |path| navigate(&path, Default::default()));
    };

    view! {
        <form class="card bg-base-100 card-border" on:submit=on_submit>
            <div class="card-body gap-3">
                <h2 class="card-title text-base">"Start a run"</h2>
                <textarea
                    class="textarea w-full min-h-24"
                    placeholder="Describe the task, e.g. \"add a --json flag to the export command and test it\""
                    prop:value=vm.prompt()
                    on:input=move |ev| vm.set_prompt(event_target_value(&ev))
                ></textarea>
                <div class="flex flex-col gap-3 md:flex-row md:items-center">
                    <input
                        type="text"
                        class="input w-full md:flex-1"
                        placeholder="Git repo to clone (optional, https:// or git@)"
                        prop:value=vm.repo()
                        on:input=move |ev| vm.set_repo(event_target_value(&ev))
                    />
                    <button class="btn btn-primary" type="submit" disabled=move || vm.busy().get()>
                        {move || vm.busy().get().then(|| view! {
                            <span class="loading loading-spinner loading-sm"></span>
                        })}
                        "Start run"
                    </button>
                </div>
                {move || vm.error().get().map(|msg| view! { <ErrorAlert message=msg /> })}
            </div>
        </form>
    }
}
