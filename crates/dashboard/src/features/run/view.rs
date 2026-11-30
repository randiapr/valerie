// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Run Detail Views: declarative [`RunPage`], [`RunView`], [`RunHeader`], and [`EventRow`].

use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::use_params_map;
use valerie_types::RunId;

use super::viewmodel::{EventBody, EventItem, RunHeaderMeta, RunViewModel, parse_run_id};
use crate::features::auth::viewmodel::AuthSession;
use crate::ui::components::{ErrorAlert, StatusBadge};

#[component]
pub fn RunPage() -> impl IntoView {
    let params = use_params_map();
    let run_id = move || parse_run_id(params.read().get("id"));

    view! {
        {move || match run_id() {
            Some(id) => view! { <RunView id=id /> }.into_any(),
            None => view! { <ErrorAlert message="invalid run id".to_owned() /> }.into_any(),
        }}
    }
}

#[component]
fn RunView(id: RunId) -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = RunViewModel::new(id, auth);

    view! {
        <div class="flex flex-col gap-4">
            <div class="breadcrumbs text-sm">
                <ul>
                    <li><A href="/">"Runs"</A></li>
                    <li class="font-mono">{vm.id_label()}</li>
                </ul>
            </div>
            {move || vm.error().get().map(|msg| view! { <ErrorAlert message=msg /> })}
            {move || vm.header_meta().get().map(|meta| view! { <RunHeader meta=meta vm=vm /> })}
            <div class="card bg-base-100 card-border">
                <div class="card-body gap-3">
                    <div class="flex items-center justify-between">
                        <h2 class="card-title text-base">"Timeline"</h2>
                        <Show when=move || vm.is_live().get()>
                            <span class="text-xs text-base-content/60 flex items-center gap-1">
                                <span class="loading loading-ring loading-xs"></span>
                                "live"
                            </span>
                        </Show>
                    </div>
                    <ul class="list">
                        <For
                            each=move || vm.event_items().get()
                            key=|e| e.seq
                            children=|item| view! { <EventRow item=item /> }
                        />
                    </ul>
                </div>
            </div>
        </div>
    }
}

#[component]
fn RunHeader(meta: RunHeaderMeta, vm: RunViewModel) -> impl IntoView {
    let stats = vm.header_stats();
    view! {
        <div class="card bg-base-100 card-border">
            <div class="card-body gap-3">
                <div class="flex flex-col gap-3 md:flex-row md:items-start md:justify-between">
                    <div class="flex flex-col gap-2 min-w-0">
                        <div class="flex flex-wrap items-center gap-2">
                            <StatusBadge status=meta.status live=true />
                            <span class="font-mono text-xs text-base-content/60">{meta.model}</span>
                            <span class="text-xs text-base-content/60">{meta.started_label}</span>
                            {meta.is_cli_session.then(|| view! {
                                <span class="badge badge-sm badge-soft badge-info">"CLI session"</span>
                            })}
                            {meta.actor.map(|a| view! {
                                <span class="text-xs text-base-content/60">{a}</span>
                            })}
                        </div>
                        <p class="whitespace-pre-wrap break-words">{meta.prompt}</p>
                        {meta.repo.map(|r| view! {
                            <p class="text-xs font-mono text-base-content/60">{r}</p>
                        })}
                    </div>
                    {meta.cancellable.then(|| view! {
                        <button
                            type="button"
                            class="btn btn-sm btn-outline btn-error"
                            on:click=move |_| vm.cancel()
                        >
                            "Cancel"
                        </button>
                    })}
                </div>
                {meta.error.map(|msg| view! { <ErrorAlert message=msg compact=true /> })}
                <div class="stats stats-vertical md:stats-horizontal bg-base-200">
                    <div class="stat py-3">
                        <div class="stat-title">"Input tokens"</div>
                        <div class="stat-value text-xl">
                            {move || stats.get().map(|s| s.input_tokens_label).unwrap_or_default()}
                        </div>
                    </div>
                    <div class="stat py-3">
                        <div class="stat-title">"Output tokens"</div>
                        <div class="stat-value text-xl">
                            {move || stats.get().map(|s| s.output_tokens_label).unwrap_or_default()}
                        </div>
                    </div>
                    <div class="stat py-3">
                        <div class="stat-title">"Cost"</div>
                        <div class="stat-value text-xl">
                            {move || stats.get().map(|s| s.cost_label).unwrap_or_default()}
                        </div>
                        <div class="stat-desc">"estimated from list prices"</div>
                    </div>
                </div>
            </div>
        </div>
    }
}

#[component]
fn EventRow(item: EventItem) -> impl IntoView {
    let body = match item.body {
        EventBody::Status { status, error } => view! {
            <div class="flex items-center gap-2 text-sm">
                <StatusBadge status=status />
                {error.map(|e| view! { <span class="text-error">{e}</span> })}
            </div>
        }
        .into_any(),
        EventBody::UserMessage { text } => view! {
            <div class="bg-base-200 rounded-box px-3 py-2 font-medium whitespace-pre-wrap break-words">
                {text}
            </div>
        }
        .into_any(),
        EventBody::AssistantMessage { text } => view! {
            <div class="whitespace-pre-wrap break-words leading-relaxed">{text}</div>
        }
        .into_any(),
        EventBody::ToolCall { label } => {
            view! { <code class="font-mono text-sm break-all">{label}</code> }.into_any()
        }
        EventBody::ToolResult {
            summary_label,
            body,
            exit_code,
            failed,
            is_error,
            rewritten,
        } => view! {
            <details class="collapse collapse-arrow bg-base-200 rounded-box">
                <summary class="collapse-title text-sm flex flex-wrap items-center gap-2 py-2 min-h-0">
                    <span>{summary_label}</span>
                    {exit_code.map(|c| view! {
                        <span class=if failed { "badge badge-sm badge-soft badge-error" } else { "badge badge-sm badge-soft badge-success" }>
                            {format!("exit {c}")}
                        </span>
                    })}
                    {is_error.then(|| view! {
                        <span class="badge badge-sm badge-soft badge-error">"tool error"</span>
                    })}
                    {rewritten.map(|r| view! {
                        <span class="badge badge-sm badge-ghost font-mono" title="rewritten by rtk">{r}</span>
                    })}
                </summary>
                <div class="collapse-content">
                    <pre class="text-xs font-mono whitespace-pre-wrap break-words max-h-96 overflow-auto">
                        {body}
                    </pre>
                </div>
            </details>
        }
        .into_any(),
        EventBody::Usage { summary } => {
            view! { <span class="text-xs text-base-content/60 tabular-nums">{summary}</span> }
                .into_any()
        }
        EventBody::RtkSavings { summary } => view! { <span class="text-sm">{summary}</span> }.into_any(),
        EventBody::Error { message } => {
            view! { <span class="text-error text-sm">{message}</span> }.into_any()
        }
    };
    view! {
        <li class="list-row items-start py-2">
            <span class="text-xs font-mono text-base-content/50 pt-1">{item.time}</span>
            <div class="min-w-0">{body}</div>
        </li>
    }
}
