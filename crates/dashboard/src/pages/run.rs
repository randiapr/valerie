// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! One run: summary header + live event timeline over SSE.

use std::cell::Cell;
use std::rc::Rc;

use futures::StreamExt;
use futures::future::{Either, select};
use gloo_net::eventsource::futures::EventSource;
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::components::A;
use leptos_router::hooks::use_params_map;
use send_wrapper::SendWrapper;
use valerie_types::{AgentEvent, RunEvent, RunId, RunSource, RunSummary, format_usd};

use crate::api;
use crate::ui::{age, error_alert, status_badge, tokens};

#[component]
pub fn RunPage() -> impl IntoView {
    let params = use_params_map();
    let run_id = move || {
        params
            .read()
            .get("id")
            .and_then(|s| s.parse::<RunId>().ok())
    };

    view! {
        {move || match run_id() {
            Some(id) => view! { <RunView id=id /> }.into_any(),
            None => error_alert("invalid run id".to_owned()).into_any(),
        }}
    }
}

#[component]
fn RunView(id: RunId) -> impl IntoView {
    let summary = RwSignal::new(None::<RunSummary>);
    let events = RwSignal::new(Vec::<RunEvent>::new());
    let error = RwSignal::new(None::<String>);
    let live = RwSignal::new(true);

    spawn_local(async move {
        match api::get_run(id).await {
            Ok(d) => summary.set(Some(d.run)),
            Err(e) => error.set(Some(e)),
        }
    });

    // Stream events (the server replays history first). Stops on `end` or when the view
    // is torn down; the flag is checked whenever the next event arrives.
    let alive = SendWrapper::new(Rc::new(Cell::new(true)));
    {
        let alive = alive.clone();
        on_cleanup(move || alive.set(false));
    }
    spawn_local(async move {
        let mut es = match EventSource::new(&api::events_url(id)) {
            Ok(es) => es,
            Err(e) => {
                error.set(Some(format!("event stream: {e:?}")));
                live.set(false);
                return;
            }
        };
        let (Ok(mut items), Ok(mut end)) = (es.subscribe("run_event"), es.subscribe("end")) else {
            live.set(false);
            return;
        };
        loop {
            match select(items.next(), end.next()).await {
                Either::Left((Some(Ok((_, msg))), _)) => {
                    if !alive.get() {
                        break;
                    }
                    let Some(data) = msg.data().as_string() else {
                        continue;
                    };
                    let Ok(ev) = serde_json::from_str::<RunEvent>(&data) else {
                        continue;
                    };
                    apply(&ev, summary);
                    events.update(|v| {
                        // EventSource reconnects resume via Last-Event-ID; drop any repeats.
                        if v.last().is_none_or(|last| ev.seq > last.seq) {
                            v.push(ev);
                        }
                    });
                }
                Either::Left((Some(Err(_)), _)) => {
                    if matches!(es.state(), gloo_net::eventsource::State::Closed) {
                        error.set(Some("event stream closed (check the API token)".to_owned()));
                        break;
                    }
                }
                Either::Right(_) | Either::Left((None, _)) => break,
            }
        }
        es.close();
        live.set(false);
    });

    // The stream replays every usage event, so totals are derived from it (no double counting).
    let totals = Memo::new(move |_| {
        events.with(|v| {
            v.iter()
                .fold((0u64, 0u64, 0i64), |(i, o, c), e| match &e.event {
                    AgentEvent::Usage(u) => {
                        (i + u.input_tokens, o + u.output_tokens, c + u.cost_micros)
                    }
                    _ => (i, o, c),
                })
        })
    });

    let cancel = move |_| {
        spawn_local(async move {
            if let Err(e) = api::cancel_run(id).await {
                error.set(Some(e));
            }
        })
    };

    view! {
        <div class="flex flex-col gap-4">
            <div class="breadcrumbs text-sm">
                <ul>
                    <li><A href="/">"Runs"</A></li>
                    <li class="font-mono">{id.to_string()}</li>
                </ul>
            </div>
            {move || error.get().map(error_alert)}
            {move || summary.get().map(|s| view! { <Header summary=s totals=totals on_cancel=cancel /> })}
            <div class="card bg-base-100 card-border">
                <div class="card-body gap-3">
                    <div class="flex items-center justify-between">
                        <h2 class="card-title text-base">"Timeline"</h2>
                        <Show when=move || live.get()>
                            <span class="text-xs text-base-content/60 flex items-center gap-1">
                                <span class="loading loading-ring loading-xs"></span>
                                "live"
                            </span>
                        </Show>
                    </div>
                    <ul class="list">
                        <For
                            each=move || events.get()
                            key=|e| e.seq
                            children=|e| view! { <EventRow ev=e /> }
                        />
                    </ul>
                </div>
            </div>
        </div>
    }
}

/// Keeps the header status current from streamed status events.
fn apply(ev: &RunEvent, summary: RwSignal<Option<RunSummary>>) {
    if let AgentEvent::Status { status, error } = &ev.event {
        summary.update(|s| {
            if let Some(s) = s {
                s.status = *status;
                s.error.clone_from(error);
                s.updated_at = ev.ts;
            }
        });
    }
}

#[component]
fn Header(
    summary: RunSummary,
    totals: Memo<(u64, u64, i64)>,
    on_cancel: impl Fn(leptos::ev::MouseEvent) + 'static,
) -> impl IntoView {
    let interactive = summary.source == RunSource::Cli;
    // A CLI session is stopped from its terminal, not from here.
    let cancellable = !summary.status.is_terminal() && !interactive;
    view! {
        <div class="card bg-base-100 card-border">
            <div class="card-body gap-3">
                <div class="flex flex-col gap-3 md:flex-row md:items-start md:justify-between">
                    <div class="flex flex-col gap-2 min-w-0">
                        <div class="flex items-center gap-2">
                            {status_badge(summary.status, true)}
                            <span class="font-mono text-xs text-base-content/60">{summary.model.clone()}</span>
                            <span class="text-xs text-base-content/60">{age(summary.created_at)}</span>
                            {interactive.then(|| view! { <span class="badge badge-sm badge-soft badge-info">"CLI session"</span> })}
                            {summary.actor.clone().map(|a| view! { <span class="text-xs text-base-content/60">{a}</span> })}
                        </div>
                        <p class="whitespace-pre-wrap break-words">{summary.prompt.clone()}</p>
                        {summary.repo.clone().map(|r| view! { <p class="text-xs font-mono text-base-content/60">{r}</p> })}
                    </div>
                    {cancellable.then(|| view! {
                        <button class="btn btn-sm btn-outline btn-error" on:click=on_cancel>"Cancel"</button>
                    })}
                </div>
                {summary.error.clone().map(|e| view! {
                    <div role="alert" class="alert alert-error alert-soft text-sm"><span>{e}</span></div>
                })}
                <div class="stats stats-vertical md:stats-horizontal bg-base-200">
                    <div class="stat py-3">
                        <div class="stat-title">"Input tokens"</div>
                        <div class="stat-value text-xl">{move || tokens(totals.get().0.max(summary.input_tokens))}</div>
                    </div>
                    <div class="stat py-3">
                        <div class="stat-title">"Output tokens"</div>
                        <div class="stat-value text-xl">{move || tokens(totals.get().1.max(summary.output_tokens))}</div>
                    </div>
                    <div class="stat py-3">
                        <div class="stat-title">"Cost"</div>
                        <div class="stat-value text-xl">{move || format_usd(totals.get().2.max(summary.cost_micros))}</div>
                        <div class="stat-desc">"estimated from list prices"</div>
                    </div>
                </div>
            </div>
        </div>
    }
}

#[component]
fn EventRow(ev: RunEvent) -> impl IntoView {
    let time = ev.ts.format("%H:%M:%S").to_string();
    let body = match ev.event {
        AgentEvent::Status { status, error } => view! {
            <div class="flex items-center gap-2 text-sm">
                {status_badge(status, false)}
                {error.map(|e| view! { <span class="text-error">{e}</span> })}
            </div>
        }
        .into_any(),
        AgentEvent::UserMessage { text } => view! {
            <div class="bg-base-200 rounded-box px-3 py-2 font-medium whitespace-pre-wrap break-words">{text}</div>
        }
        .into_any(),
        AgentEvent::AssistantMessage { text } => view! {
            <div class="whitespace-pre-wrap break-words leading-relaxed">{text}</div>
        }
        .into_any(),
        AgentEvent::ToolCall { name, args, .. } => {
            let label = if name == "shell" {
                format!("$ {}", args["command"].as_str().unwrap_or("?"))
            } else {
                let target = args["path"].as_str().or_else(|| args["hash"].as_str()).unwrap_or("");
                format!("{name} {target}")
            };
            view! { <code class="font-mono text-sm break-all">{label}</code> }.into_any()
        }
        AgentEvent::ToolResult { output, is_error, exit_code, rewritten, .. } => {
            let body = output
                .split_once("\n---\n")
                .map_or(output.clone(), |(_, b)| b.to_owned());
            let lines = body.lines().count();
            let failed = is_error || exit_code.is_some_and(|c| c != 0);
            view! {
                <details class="collapse collapse-arrow bg-base-200 rounded-box">
                    <summary class="collapse-title text-sm flex flex-wrap items-center gap-2 py-2 min-h-0">
                        <span>{format!("output · {lines} lines")}</span>
                        {exit_code.map(|c| view! {
                            <span class=if failed { "badge badge-sm badge-soft badge-error" } else { "badge badge-sm badge-soft badge-success" }>
                                {format!("exit {c}")}
                            </span>
                        })}
                        {is_error.then(|| view! { <span class="badge badge-sm badge-soft badge-error">"tool error"</span> })}
                        {rewritten.map(|r| view! {
                            <span class="badge badge-sm badge-ghost font-mono" title="rewritten by rtk">{r}</span>
                        })}
                    </summary>
                    <div class="collapse-content">
                        <pre class="text-xs font-mono whitespace-pre-wrap break-words max-h-96 overflow-auto">{body}</pre>
                    </div>
                </details>
            }
            .into_any()
        }
        AgentEvent::Usage(u) => view! {
            <span class="text-xs text-base-content/60 tabular-nums">
                {format!(
                    "model call · {} in ({} cached) · {} out · {}",
                    tokens(u.input_tokens),
                    tokens(u.cache_read_tokens),
                    tokens(u.output_tokens),
                    format_usd(u.cost_micros)
                )}
            </span>
        }
        .into_any(),
        AgentEvent::RtkSavings(r) => view! {
            <span class="text-sm">
                {format!("rtk saved {} tokens across {} commands", tokens(r.saved_tokens), r.commands)}
            </span>
        }
        .into_any(),
        AgentEvent::Error { message } => view! { <span class="text-error text-sm">{message}</span> }.into_any(),
    };
    view! {
        <li class="list-row items-start py-2">
            <span class="text-xs font-mono text-base-content/50 pt-1">{time}</span>
            <div class="min-w-0">{body}</div>
        </li>
    }
}
