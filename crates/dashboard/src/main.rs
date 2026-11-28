// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! valerie dashboard: runs, live run detail, usage.

mod api;
mod pages;
mod ui;

use leptos::prelude::*;
use leptos_router::components::{A, Route, Router, Routes};
use leptos_router::path;

fn main() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(App);
}

#[component]
fn App() -> impl IntoView {
    view! {
        <Router>
            <NavBar />
            <main class="max-w-6xl mx-auto px-4 py-6 md:px-6">
                <Routes fallback=|| view! { <p class="text-base-content/60">"Page not found."</p> }>
                    <Route path=path!("/") view=pages::runs::RunsPage />
                    <Route path=path!("/runs/:id") view=pages::run::RunPage />
                    <Route path=path!("/usage") view=pages::usage::UsagePage />
                </Routes>
            </main>
        </Router>
    }
}

#[component]
fn NavBar() -> impl IntoView {
    let (token, set_token) = signal(api::token());
    let (saved, set_saved) = signal(false);
    view! {
        <div class="navbar bg-base-100 border-b border-base-300 px-4 md:px-6">
            <div class="navbar-start gap-2">
                <A href="/" attr:class="text-lg font-semibold tracking-tight">"Valerie"</A>
                <div role="tablist" class="tabs tabs-sm ml-4">
                    <A href="/" attr:class="tab" attr:role="tab">"Runs"</A>
                    <A href="/usage" attr:class="tab" attr:role="tab">"Usage"</A>
                </div>
            </div>
            <div class="navbar-end gap-2">
                <input
                    type="password"
                    placeholder="API token"
                    class="input input-sm w-36 md:w-56"
                    prop:value=token
                    on:input=move |ev| {
                        set_token.set(event_target_value(&ev));
                        set_saved.set(false);
                    }
                />
                <button
                    class="btn btn-sm"
                    on:click=move |_| {
                        api::set_token(&token.get_untracked());
                        set_saved.set(true);
                    }
                >
                    {move || if saved.get() { "Saved" } else { "Save" }}
                </button>
            </div>
        </div>
    }
}
