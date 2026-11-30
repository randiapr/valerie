// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Auth Views: `/login` page, responsive daisyUI 5 `drawer` sidebar shell, and
//! [`RequirePermission`] RBAC route guard.

use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::{use_location, use_navigate};
use valerie_types::Permission;

use super::viewmodel::{AuthSession, AuthState, LoginMode, LoginViewModel, SidebarViewModel};
use crate::ui::components::{AccessDenied, ErrorAlert, RoleBadge};

#[component]
pub fn LoginPage() -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = LoginViewModel::new();
    let navigate = use_navigate();

    {
        let navigate = navigate.clone();
        Effect::new(move |_| {
            if matches!(auth.state().get(), AuthState::Authenticated { .. }) {
                navigate("/", Default::default());
            }
        });
    }

    let on_submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let navigate = navigate.clone();
        vm.submit(auth, move || navigate("/", Default::default()));
    };

    view! {
        <div class="min-h-screen flex items-center justify-center p-4">
            <div class="card bg-base-100 card-border w-full max-w-md">
                <div class="card-body gap-4">
                    <div class="flex flex-col gap-1">
                        <h1 class="text-xl font-semibold tracking-tight">"Valerie"</h1>
                        <p class="text-sm text-base-content/60">"Sign in to continue to the dashboard."</p>
                    </div>

                    <div role="tablist" class="tabs tabs-box tabs-sm grid grid-cols-2">
                        <button
                            type="button"
                            role="tab"
                            class=move || if vm.mode().get() == LoginMode::Password { "tab tab-active" } else { "tab" }
                            on:click=move |_| vm.switch_mode(LoginMode::Password)
                        >
                            "Account"
                        </button>
                        <button
                            type="button"
                            role="tab"
                            class=move || if vm.mode().get() == LoginMode::ApiToken { "tab tab-active" } else { "tab" }
                            on:click=move |_| vm.switch_mode(LoginMode::ApiToken)
                        >
                            "API token"
                        </button>
                    </div>

                    <form class="flex flex-col gap-3" on:submit=on_submit>
                        <Show
                            when=move || vm.mode().get() == LoginMode::Password
                            fallback=move || {
                                view! {
                                    <fieldset class="fieldset">
                                        <legend class="fieldset-legend">"API token"</legend>
                                        <input
                                            type="password"
                                            class="input w-full"
                                            placeholder="VALERIE_API_TOKEN or vlr_..."
                                            autocomplete="off"
                                            prop:value=vm.token()
                                            on:input=move |ev| vm.set_token(event_target_value(&ev))
                                        />
                                        <p class="label">"Use the shared admin token or a user token from valerie login."</p>
                                    </fieldset>
                                }
                            }
                        >
                            <fieldset class="fieldset">
                                <legend class="fieldset-legend">"Email"</legend>
                                <input
                                    type="email"
                                    class="input w-full"
                                    placeholder="you@example.com"
                                    autocomplete="username"
                                    prop:value=vm.email()
                                    on:input=move |ev| vm.set_email(event_target_value(&ev))
                                />
                            </fieldset>
                            <fieldset class="fieldset">
                                <legend class="fieldset-legend">"Password"</legend>
                                <input
                                    type="password"
                                    class="input w-full"
                                    placeholder="Password"
                                    autocomplete="current-password"
                                    prop:value=vm.password()
                                    on:input=move |ev| vm.set_password(event_target_value(&ev))
                                />
                            </fieldset>
                        </Show>

                        {move || vm.error().get().map(|msg| view! { <ErrorAlert message=msg compact=true /> })}

                        <button
                            type="submit"
                            class="btn btn-primary w-full mt-1"
                            disabled=move || vm.busy().get()
                        >
                            {move || vm.busy().get().then(|| view! {
                                <span class="loading loading-spinner loading-sm"></span>
                            })}
                            "Sign in"
                        </button>
                    </form>
                </div>
            </div>
        </div>
    }
}

/// Authenticated layout with a responsive daisyUI 5 `drawer lg:drawer-open` sidebar.
#[component]
pub fn AppShell(children: Children) -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = SidebarViewModel::new(auth);
    let location = use_location();
    let navigate = use_navigate();

    let on_sign_out = move |_| {
        let navigate = navigate.clone();
        vm.sign_out(move || navigate("/login", Default::default()));
    };

    view! {
        <div class="drawer lg:drawer-open min-h-screen">
            <input id="valerie-sidebar" type="checkbox" class="drawer-toggle" />
            <div class="drawer-content flex flex-col min-w-0">
                <header class="navbar bg-base-100 border-b border-base-300 px-4 lg:hidden">
                    <div class="navbar-start gap-2">
                        <label
                            for="valerie-sidebar"
                            aria-label="open sidebar"
                            class="btn btn-ghost btn-square btn-sm drawer-button"
                        >
                            <svg
                                xmlns="http://www.w3.org/2000/svg"
                                fill="none"
                                viewBox="0 0 24 24"
                                stroke-width="1.75"
                                stroke="currentColor"
                                class="size-5"
                            >
                                <path
                                    stroke-linecap="round"
                                    stroke-linejoin="round"
                                    d="M3.75 6.75h16.5M3.75 12h16.5m-16.5 5.25h16.5"
                                />
                            </svg>
                        </label>
                        <A href="/" attr:class="text-lg font-semibold tracking-tight">"Valerie"</A>
                    </div>
                </header>
                <main class="max-w-6xl w-full mx-auto px-4 py-6 md:px-6">
                    {children()}
                </main>
            </div>
            <div class="drawer-side z-30">
                <label for="valerie-sidebar" aria-label="close sidebar" class="drawer-overlay"></label>
                <aside class="bg-base-100 border-r border-base-300 w-64 min-h-full flex flex-col">
                    <div class="px-5 py-4 border-b border-base-300 flex items-center justify-between">
                        <A href="/" attr:class="text-lg font-semibold tracking-tight">"Valerie"</A>
                    </div>

                    <ul class="menu p-3 gap-1 w-full grow">
                        {move || {
                            let path = location.pathname.get();
                            vm.nav_items(&path)
                                .into_iter()
                                .map(|item| {
                                    let class = if item.active { "menu-active" } else { "" };
                                    view! {
                                        <li>
                                            <A href=item.href attr:class=class>
                                                <NavIcon href=item.href />
                                                {item.label}
                                            </A>
                                        </li>
                                    }
                                })
                                .collect_view()
                        }}
                    </ul>

                    {move || match auth.state().get() {
                        AuthState::Authenticated { profile } => {
                            let display_name = profile.display_name().to_owned();
                            let email = profile.email.clone();
                            let role = profile.role;
                            let on_sign_out = on_sign_out.clone();
                            view! {
                                <div class="p-4 border-t border-base-300 flex flex-col gap-3">
                                    <div class="flex items-start justify-between gap-2">
                                        <div class="min-w-0">
                                            <p class="text-sm font-medium truncate">{display_name}</p>
                                            {email.map(|e| view! {
                                                <p class="text-xs text-base-content/60 truncate">{e}</p>
                                            })}
                                        </div>
                                        <RoleBadge role=role />
                                    </div>
                                    <button
                                        type="button"
                                        class="btn btn-sm btn-ghost justify-start w-full"
                                        on:click=on_sign_out
                                    >
                                        "Sign out"
                                    </button>
                                </div>
                            }.into_any()
                        }
                        _ => ().into_any(),
                    }}
                </aside>
            </div>
        </div>
    }
}

#[component]
fn NavIcon(href: &'static str) -> impl IntoView {
    match href {
        "/usage" => view! {
            <svg
                xmlns="http://www.w3.org/2000/svg"
                fill="none"
                viewBox="0 0 24 24"
                stroke-width="1.75"
                stroke="currentColor"
                class="size-4"
            >
                <path
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    d="M3 13.125C3 12.504 3.504 12 4.125 12h2.25c.621 0 1.125.504 1.125 1.125v6.75C7.5 20.496 6.996 21 6.375 21h-2.25A1.125 1.125 0 0 1 3 19.875v-6.75ZM9.75 8.625c0-.621.504-1.125 1.125-1.125h2.25c.621 0 1.125.504 1.125 1.125v11.25c0 .621-.504 1.125-1.125 1.125h-2.25a1.125 1.125 0 0 1-1.125-1.125V8.625ZM16.5 4.125c0-.621.504-1.125 1.125-1.125h2.25C20.496 3 21 3.504 21 4.125v15.75c0 .621-.504 1.125-1.125 1.125h-2.25a1.125 1.125 0 0 1-1.125-1.125V4.125Z"
                />
            </svg>
        }
        .into_any(),
        _ => view! {
            <svg
                xmlns="http://www.w3.org/2000/svg"
                fill="none"
                viewBox="0 0 24 24"
                stroke-width="1.75"
                stroke="currentColor"
                class="size-4"
            >
                <path
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    d="M3.75 12h16.5m-16.5 3.75h16.5M3.75 19.5h16.5M5.625 4.5h12.75a1.875 1.875 0 0 1 0 3.75H5.625a1.875 1.875 0 0 1 0-3.75Z"
                />
            </svg>
        }
        .into_any(),
    }
}

/// Guards a route inside [`AppShell`]: waits for bootstrap, redirects to `/login` when
/// unauthenticated, and renders [`AccessDenied`] if the user's RBAC profile lacks `permission`.
#[component]
pub fn RequirePermission(
    #[prop(optional)] permission: Option<Permission>,
    children: ChildrenFn,
) -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let navigate = use_navigate();

    Effect::new(move |_| {
        if matches!(auth.state().get(), AuthState::Unauthenticated) {
            navigate("/login", Default::default());
        }
    });

    view! {
        {move || match auth.state().get() {
            AuthState::Loading => view! {
                <div class="min-h-screen flex items-center justify-center">
                    <span class="loading loading-spinner loading-md"></span>
                </div>
            }
            .into_any(),
            AuthState::Unauthenticated => ().into_any(),
            AuthState::Authenticated { profile, .. } => {
                if let Some(required) = permission
                    && !profile.has_permission(required)
                {
                    let role = profile.role;
                    view! {
                        <AppShell>
                            <AccessDenied required=required current_role=role />
                        </AppShell>
                    }
                    .into_any()
                } else {
                    let content = children();
                    view! {
                        <AppShell>{content}</AppShell>
                    }
                    .into_any()
                }
            }
        }}
    }
}
