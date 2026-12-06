// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! valerie dashboard: feature-first MVVM app with login, responsive RBAC sidebar, runs, live
//! run timeline, and usage analytics.

mod features;
mod model;
mod ui;

use leptos::prelude::*;
use leptos_router::components::{Route, Router, Routes};
use leptos_router::path;
use valerie_types::Permission;

use crate::features::auth::view::{LoginPage, RequirePermission};
use crate::features::auth::viewmodel::AuthSession;
use crate::features::llm_provider::view::LlmProviderPage;
use crate::features::run::view::RunPage;
use crate::features::runs::view::RunsPage;
use crate::features::setup::view::SetupPage;
use crate::features::usage::view::UsagePage;
use crate::features::users::view::UsersPage;

fn main() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(App);
}

#[component]
fn App() -> impl IntoView {
    let auth = AuthSession::new();
    provide_context(auth);
    auth.bootstrap();

    view! {
        <Router>
            <Routes fallback=|| view! {
                <RequirePermission>
                    <p class="text-base-content/60">"Page not found."</p>
                </RequirePermission>
            }>
                <Route path=path!("/setup") view=SetupPage />
                <Route path=path!("/login") view=LoginPage />
                <Route
                    path=path!("/")
                    view=|| view! {
                        <RequirePermission permission=Permission::RunsRead>
                            <RunsPage />
                        </RequirePermission>
                    }
                />
                <Route
                    path=path!("/runs/:id")
                    view=|| view! {
                        <RequirePermission permission=Permission::RunsRead>
                            <RunPage />
                        </RequirePermission>
                    }
                />
                <Route
                    path=path!("/usage")
                    view=|| view! {
                        <RequirePermission permission=Permission::UsageRead>
                            <UsagePage />
                        </RequirePermission>
                    }
                />
                <Route
                    path=path!("/users")
                    view=|| view! {
                        <RequirePermission permission=Permission::UsersManage>
                            <UsersPage />
                        </RequirePermission>
                    }
                />
                <Route
                    path=path!("/llm-providers")
                    view=|| view! {
                        <RequirePermission permission=Permission::LlmManage>
                            <LlmProviderPage />
                        </RequirePermission>
                    }
                />
            </Routes>
        </Router>
    }
}
