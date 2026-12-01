// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Setup View: dedicated `/setup` page guiding first-run organization and administrator creation.

use leptos::prelude::*;
use leptos_router::hooks::use_navigate;

use super::viewmodel::{SetupStep, SetupViewModel};
use crate::features::auth::viewmodel::{AuthSession, AuthState};
use crate::ui::components::{BrandLogo, ErrorAlert};

#[component]
pub fn SetupPage() -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = SetupViewModel::new();
    let navigate = use_navigate();

    {
        let navigate = navigate.clone();
        Effect::new(move |_| match auth.state().get() {
            AuthState::Loading => {}
            AuthState::Authenticated { .. } => {
                navigate("/", Default::default());
            }
            AuthState::Unauthenticated => {
                if !auth.needs_setup().get() {
                    navigate("/login", Default::default());
                }
            }
        });
    }

    let on_org_submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        vm.continue_to_admin();
    };

    let on_admin_submit = {
        let navigate = navigate.clone();
        move |ev: leptos::ev::SubmitEvent| {
            ev.prevent_default();
            let navigate = navigate.clone();
            vm.submit(auth, move || navigate("/", Default::default()));
        }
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
            AuthState::Unauthenticated if !auth.needs_setup().get() => ().into_any(),
            AuthState::Unauthenticated => {
                let on_admin_submit = on_admin_submit.clone();
                view! {
                    <div class="min-h-screen flex items-center justify-center p-4">
                        <div class="card bg-base-100 card-border w-full max-w-lg">
                            <div class="card-body gap-5">
                                <div class="flex flex-col items-center text-center gap-2">
                                    <BrandLogo icon_class="size-10" text_class="text-2xl" />
                                    <div class="flex flex-col gap-0.5">
                                        <h1 class="text-lg font-semibold tracking-tight">
                                            "Initial setup"
                                        </h1>
                                        <p class="text-sm text-base-content/60">
                                            "Configure your organization and create the initial administrator account."
                                        </p>
                                    </div>
                                </div>

                                <ul class="steps steps-horizontal w-full text-xs">
                                    <li class="step step-primary">"Organization"</li>
                                    <li class=move || {
                                        if vm.step().get() == SetupStep::Admin {
                                            "step step-primary"
                                        } else {
                                            "step"
                                        }
                                    }>
                                        "Administrator"
                                    </li>
                                </ul>

                                <Show
                                    when=move || vm.step().get() == SetupStep::Organization
                                    fallback=move || {
                                        let on_admin_submit = on_admin_submit.clone();
                                        view! {
                                            <form class="flex flex-col gap-3" on:submit=on_admin_submit>
                                                <div class="bg-base-200 rounded-box px-3 py-2 flex items-center justify-between gap-2 text-sm">
                                                    <div class="min-w-0">
                                                        <span class="text-base-content/60">"Organization: "</span>
                                                        <span class="font-medium">{move || vm.org_name().get().trim().to_owned()}</span>
                                                        <span class="text-xs font-mono text-base-content/60 ml-2">
                                                            {move || vm.slug_preview().get()}
                                                        </span>
                                                    </div>
                                                    <button
                                                        type="button"
                                                        class="btn btn-ghost btn-xs"
                                                        disabled=move || vm.busy().get()
                                                        on:click=move |_| vm.back_to_organization()
                                                    >
                                                        "Edit"
                                                    </button>
                                                </div>

                                                <fieldset class="fieldset">
                                                    <legend class="fieldset-legend">"Full name"</legend>
                                                    <input
                                                        type="text"
                                                        class="input w-full"
                                                        placeholder="Admin"
                                                        autocomplete="name"
                                                        prop:value=vm.admin_name()
                                                        on:input=move |ev| vm.set_admin_name(event_target_value(&ev))
                                                    />
                                                </fieldset>

                                                <fieldset class="fieldset">
                                                    <legend class="fieldset-legend">"Email"</legend>
                                                    <input
                                                        type="email"
                                                        class="input w-full"
                                                        placeholder="admin@example.com"
                                                        autocomplete="username"
                                                        prop:value=vm.admin_email()
                                                        on:input=move |ev| vm.set_admin_email(event_target_value(&ev))
                                                    />
                                                </fieldset>

                                                <fieldset class="fieldset">
                                                    <legend class="fieldset-legend">"Password"</legend>
                                                    <input
                                                        type="password"
                                                        class="input w-full"
                                                        placeholder="At least 12 characters"
                                                        autocomplete="new-password"
                                                        prop:value=vm.password()
                                                        on:input=move |ev| vm.set_password(event_target_value(&ev))
                                                    />
                                                    <p class="label">"Minimum 12 characters."</p>
                                                </fieldset>

                                                <fieldset class="fieldset">
                                                    <legend class="fieldset-legend">"Confirm password"</legend>
                                                    <input
                                                        type="password"
                                                        class="input w-full"
                                                        placeholder="Repeat password"
                                                        autocomplete="new-password"
                                                        prop:value=vm.confirm_password()
                                                        on:input=move |ev| vm.set_confirm_password(event_target_value(&ev))
                                                    />
                                                </fieldset>

                                                {move || vm.error().get().map(|msg| view! {
                                                    <ErrorAlert message=msg compact=true />
                                                })}

                                                <div class="flex flex-col-reverse gap-2 sm:flex-row sm:justify-between mt-2">
                                                    <button
                                                        type="button"
                                                        class="btn btn-ghost"
                                                        disabled=move || vm.busy().get()
                                                        on:click=move |_| vm.back_to_organization()
                                                    >
                                                        "Back"
                                                    </button>
                                                    <button
                                                        type="submit"
                                                        class="btn btn-primary"
                                                        disabled=move || vm.busy().get()
                                                    >
                                                        {move || vm.busy().get().then(|| view! {
                                                            <span class="loading loading-spinner loading-sm"></span>
                                                        })}
                                                        "Complete setup"
                                                    </button>
                                                </div>
                                            </form>
                                        }
                                    }
                                >
                                    <form class="flex flex-col gap-3" on:submit=on_org_submit>
                                        <fieldset class="fieldset">
                                            <legend class="fieldset-legend">"Organization name"</legend>
                                            <input
                                                type="text"
                                                class="input w-full"
                                                placeholder="Acme Corp"
                                                autocomplete="organization"
                                                prop:value=vm.org_name()
                                                on:input=move |ev| vm.set_org_name(event_target_value(&ev))
                                            />
                                            <p class="label">"Shown across the dashboard for your team."</p>
                                        </fieldset>

                                        <fieldset class="fieldset">
                                            <legend class="fieldset-legend">"Organization slug (optional)"</legend>
                                            <input
                                                type="text"
                                                class="input w-full font-mono"
                                                placeholder=move || {
                                                    let preview = vm.slug_preview().get();
                                                    if preview.is_empty() {
                                                        "acme-corp".to_owned()
                                                    } else {
                                                        preview
                                                    }
                                                }
                                                prop:value=vm.org_slug()
                                                on:input=move |ev| vm.set_org_slug(event_target_value(&ev))
                                            />
                                            <p class="label">
                                                "Lowercase letters, numbers, and hyphens. Leave blank to auto-generate."
                                            </p>
                                        </fieldset>

                                        {move || vm.error().get().map(|msg| view! {
                                            <ErrorAlert message=msg compact=true />
                                        })}

                                        <div class="flex justify-end mt-2">
                                            <button type="submit" class="btn btn-primary w-full sm:w-auto">
                                                "Continue"
                                            </button>
                                        </div>
                                    </form>
                                </Show>
                            </div>
                        </div>
                    </div>
                }
                .into_any()
            }
        }}
    }
}
