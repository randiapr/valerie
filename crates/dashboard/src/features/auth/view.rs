// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Auth Views: `/login` page, responsive daisyUI 5 `drawer` sidebar shell, and
//! [`RequirePermission`] RBAC route guard.

use leptos::prelude::*;
use leptos_router::components::A;
use leptos_router::hooks::{use_location, use_navigate};
use valerie_types::Permission;

use super::viewmodel::{AuthSession, AuthState, LoginMode, LoginViewModel, SidebarViewModel};
use crate::ui::components::{AccessDenied, BrandLogo, ErrorAlert, RoleBadge};

#[component]
pub fn LoginPage() -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = LoginViewModel::new();
    let navigate = use_navigate();

    {
        let navigate = navigate.clone();
        Effect::new(move |_| match auth.state().get() {
            AuthState::Loading => {}
            AuthState::Authenticated { .. } => {
                navigate("/", Default::default());
            }
            AuthState::Unauthenticated => {
                if auth.needs_setup().get() {
                    navigate("/setup", Default::default());
                }
            }
        });
    }

    let on_submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        let navigate = navigate.clone();
        vm.submit(auth, move || navigate("/", Default::default()));
    };

    view! {
        {move || match auth.state().get() {
            AuthState::Loading => view! {
                <div class="min-h-screen flex items-center justify-center">
                    <span class="loading loading-spinner loading-md"></span>
                </div>
            }
            .into_any(),
            AuthState::Authenticated { .. } => ().into_any(),
            AuthState::Unauthenticated if auth.needs_setup().get() => ().into_any(),
            AuthState::Unauthenticated => {
                let on_submit = on_submit.clone();
                view! {
                    <div class="min-h-screen flex items-center justify-center p-4">
                        <div class="card bg-base-100 card-border w-full max-w-md">
                            <div class="card-body gap-4">
                                <div class="flex flex-col items-center text-center gap-2">
                                    <BrandLogo icon_class="size-10" text_class="text-2xl" />
                                    <p class="text-sm text-base-content/60">
                                        {move || match auth.organization().get() {
                                            Some(org) => format!("Sign in to {}.", org.name),
                                            None => "Sign in to continue to the dashboard.".to_owned(),
                                        }}
                                    </p>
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
                .into_any()
            }
        }}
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
                        <div class="flex items-center gap-2 min-w-0">
                            <A href="/" attr:class="inline-flex items-center">
                                <BrandLogo icon_class="size-7" text_class="text-lg" />
                            </A>
                            {move || auth.organization().get().map(|org| view! {
                                <span class="text-xs text-base-content/60 truncate">{org.name}</span>
                            })}
                        </div>
                    </div>
                </header>
                <main class="max-w-6xl w-full mx-auto px-4 py-6 md:px-6">
                    {children()}
                </main>
            </div>
            <div class=move || {
                if vm.collapsed().get() {
                    "drawer-side z-30 lg:overflow-visible"
                } else {
                    "drawer-side z-30"
                }
            }>
                <label for="valerie-sidebar" aria-label="close sidebar" class="drawer-overlay"></label>
                <aside class=move || {
                    if vm.collapsed().get() {
                        "bg-base-100 border-r border-base-300 w-64 lg:w-16 min-h-full flex flex-col transition-[width] duration-200"
                    } else {
                        "bg-base-100 border-r border-base-300 w-64 min-h-full flex flex-col transition-[width] duration-200"
                    }
                }>
                    <div class=move || {
                        if vm.collapsed().get() {
                            "px-4 py-4 lg:px-2 border-b border-base-300 flex items-center justify-between lg:justify-center gap-2"
                        } else {
                            "px-4 py-4 border-b border-base-300 flex items-start justify-between gap-2"
                        }
                    }>
                        <div class="flex flex-col gap-0.5 min-w-0">
                            <A
                                href="/"
                                attr:class="inline-flex items-center"
                                attr:aria-label="Valerie home"
                            >
                                <span class=move || if vm.collapsed().get() { "lg:hidden" } else { "" }>
                                    <BrandLogo icon_class="size-8" text_class="text-xl" />
                                </span>
                                <span class=move || if vm.collapsed().get() { "hidden lg:inline-flex" } else { "hidden" }>
                                    <BrandLogo show_wordmark=false icon_class="size-8" />
                                </span>
                            </A>
                            {move || auth.organization().get().map(|org| view! {
                                <span class=move || {
                                    if vm.collapsed().get() {
                                        "text-xs text-base-content/60 truncate pl-10 lg:hidden"
                                    } else {
                                        "text-xs text-base-content/60 truncate pl-10"
                                    }
                                }>
                                    {org.name}
                                </span>
                            })}
                        </div>
                        <button
                            type="button"
                            class=move || {
                                if vm.collapsed().get() {
                                    "hidden"
                                } else {
                                    "hidden lg:inline-flex btn btn-ghost btn-square btn-xs mt-1 shrink-0"
                                }
                            }
                            aria-label="Collapse sidebar"
                            title="Collapse sidebar"
                            on:click=move |_| vm.toggle_collapsed()
                        >
                            <SidebarToggleIcon collapsed=false />
                        </button>
                    </div>

                    <ul class=move || {
                        if vm.collapsed().get() {
                            "menu p-3 lg:px-2 gap-1 w-full grow"
                        } else {
                            "menu p-3 gap-1 w-full grow"
                        }
                    }>
                        {move || {
                            let path = location.pathname.get();
                            let collapsed = vm.collapsed().get();
                            vm.nav_items(&path)
                                .into_iter()
                                .map(|item| {
                                    let active_cls = if item.active { "menu-active" } else { "" };
                                    let link_cls = if collapsed {
                                        format!("{active_cls} lg:justify-center lg:px-2 lg:tooltip lg:tooltip-right")
                                    } else {
                                        active_cls.to_owned()
                                    };
                                    let label_cls = if collapsed { "lg:hidden" } else { "" };
                                    view! {
                                        <li>
                                            <A
                                                href=item.href
                                                attr:class=link_cls
                                                attr:data-tip=item.label
                                            >
                                                <NavIcon href=item.href />
                                                <span class=label_cls>{item.label}</span>
                                            </A>
                                        </li>
                                    }
                                })
                                .collect_view()
                        }}
                    </ul>

                    <div class=move || {
                        if vm.collapsed().get() {
                            "hidden lg:flex justify-center px-2 py-2 border-t border-base-300"
                        } else {
                            "hidden"
                        }
                    }>
                        <div class="tooltip tooltip-right" data-tip="Expand sidebar">
                            <button
                                type="button"
                                class="btn btn-ghost btn-square btn-sm"
                                aria-label="Expand sidebar"
                                on:click=move |_| vm.toggle_collapsed()
                            >
                                <SidebarToggleIcon collapsed=true />
                            </button>
                        </div>
                    </div>

                    {move || match auth.state().get() {
                        AuthState::Authenticated { profile } => {
                            let display_name = profile.display_name().to_owned();
                            let email = profile.email.clone();
                            let role = profile.role;
                            let on_sign_out = on_sign_out.clone();
                            let collapsed = vm.collapsed().get();
                            view! {
                                <div class=if collapsed {
                                    "p-4 lg:p-2 border-t border-base-300 flex flex-col gap-3 lg:items-center"
                                } else {
                                    "p-4 border-t border-base-300 flex flex-col gap-3"
                                }>
                                    <div class=if collapsed {
                                        "flex items-start justify-between gap-2 lg:hidden"
                                    } else {
                                        "flex items-start justify-between gap-2"
                                    }>
                                        <div class="min-w-0">
                                            <p class="text-sm font-medium truncate">{display_name}</p>
                                            {email.map(|e| view! {
                                                <p class="text-xs text-base-content/60 truncate">{e}</p>
                                            })}
                                        </div>
                                        <RoleBadge role=role />
                                    </div>
                                    <div
                                        class=if collapsed {
                                            "w-full lg:w-auto lg:tooltip lg:tooltip-right"
                                        } else {
                                            "w-full"
                                        }
                                        data-tip="Sign out"
                                    >
                                        <button
                                            type="button"
                                            class=if collapsed {
                                                "btn btn-sm btn-ghost justify-start w-full lg:btn-square lg:justify-center lg:w-8"
                                            } else {
                                                "btn btn-sm btn-ghost justify-start w-full"
                                            }
                                            aria-label="Sign out"
                                            on:click=on_sign_out
                                        >
                                            <SignOutIcon />
                                            <span class=if collapsed { "lg:hidden" } else { "" }>
                                                "Sign out"
                                            </span>
                                        </button>
                                    </div>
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
fn SidebarToggleIcon(collapsed: bool) -> impl IntoView {
    let path = if collapsed {
        "M8.25 4.5l7.5 7.5-7.5 7.5"
    } else {
        "M15.75 19.5L8.25 12l7.5-7.5"
    };
    view! {
        <svg
            xmlns="http://www.w3.org/2000/svg"
            fill="none"
            viewBox="0 0 24 24"
            stroke-width="1.75"
            stroke="currentColor"
            class="size-4"
        >
            <path stroke-linecap="round" stroke-linejoin="round" d=path />
        </svg>
    }
}

#[component]
fn SignOutIcon() -> impl IntoView {
    view! {
        <svg
            xmlns="http://www.w3.org/2000/svg"
            fill="none"
            viewBox="0 0 24 24"
            stroke-width="1.75"
            stroke="currentColor"
            class="size-4 shrink-0"
        >
            <path
                stroke-linecap="round"
                stroke-linejoin="round"
                d="M15.75 9V5.25A2.25 2.25 0 0 0 13.5 3h-6a2.25 2.25 0 0 0-2.25 2.25v13.5A2.25 2.25 0 0 0 7.5 21h6a2.25 2.25 0 0 0 2.25-2.25V15m3 0 3-3m0 0-3-3m3 3H9"
            />
        </svg>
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
        "/users" => view! {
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
                    d="M15 19.128a9.38 9.38 0 0 0 2.625.372 9.337 9.337 0 0 0 4.121-.952 4.125 4.125 0 0 0-7.533-2.493M15 19.128v-.003c0-1.113-.285-2.16-.786-3.07M15 19.128v.106A12.318 12.318 0 0 1 8.624 21c-2.331 0-4.512-.645-6.374-1.766l-.001-.109a6.375 6.375 0 0 1 11.964-3.07M12 6.375a3.375 3.375 0 1 1-6.75 0 3.375 3.375 0 0 1 6.75 0Zm8.25 2.25a2.625 2.625 0 1 1-5.25 0 2.625 2.625 0 0 1 5.25 0Z"
                />
            </svg>
        }
        .into_any(),
        "/llm-providers" => view! {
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
                    d="M8.25 3v1.5M4.5 8.25H3m18 0h-1.5M4.5 12H3m18 0h-1.5m-15 3.75H3m18 0h-1.5M8.25 19.5V21M12 3v1.5m0 15V21m3.75-18v1.5m0 15V21m-9-1.5h10.5a2.25 2.25 0 0 0 2.25-2.25V6.75a2.25 2.25 0 0 0-2.25-2.25H6.75A2.25 2.25 0 0 0 4.5 6.75v10.5a2.25 2.25 0 0 0 2.25 2.25Zm.75-12h9v9h-9v-9Z"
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

/// Guards a route inside [`AppShell`]: waits for bootstrap, redirects to `/setup` or `/login`
/// when unauthenticated, and renders [`AccessDenied`] if the user's RBAC profile lacks `permission`.
#[component]
pub fn RequirePermission(
    #[prop(optional)] permission: Option<Permission>,
    children: ChildrenFn,
) -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let navigate = use_navigate();

    Effect::new(move |_| {
        if matches!(auth.state().get(), AuthState::Unauthenticated) {
            let target = if auth.needs_setup().get() {
                "/setup"
            } else {
                "/login"
            };
            navigate(target, Default::default());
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
