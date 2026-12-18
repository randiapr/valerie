// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Users Views: declarative daisyUI 5 [`UsersPage`], stats strip, table, and Add/Edit/Reset
//! Password modals.

use leptos::prelude::*;
use valerie_types::{Role, SdlcRole};

use super::viewmodel::{UserRowItem, UsersModal, UsersViewModel};
use crate::features::auth::viewmodel::AuthSession;
use crate::ui::components::{ErrorAlert, RoleBadge};

#[component]
pub fn UsersPage() -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = UsersViewModel::new(auth);

    view! {
        <div class="flex flex-col gap-4">
            <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
                <div>
                    <h1 class="text-xl font-semibold">"Users"</h1>
                    <p class="text-sm text-base-content/60">
                        "Manage built-in accounts, RBAC roles, and access."
                    </p>
                </div>
                <div class="flex flex-col gap-2 sm:flex-row sm:items-center">
                    <input
                        type="search"
                        class="input input-sm w-full sm:w-56"
                        placeholder="Filter by name, email, role..."
                        prop:value=vm.query()
                        on:input=move |ev| vm.set_query(event_target_value(&ev))
                    />
                    <button
                        type="button"
                        class="btn btn-primary btn-sm"
                        on:click=move |_| vm.open_add_modal()
                    >
                        "Add user"
                    </button>
                </div>
            </div>

            {move || {
                let s = vm.stats().get();
                view! {
                    <div class="stats stats-vertical sm:stats-horizontal bg-base-100 border border-base-300">
                        <div class="stat">
                            <div class="stat-title">"Total accounts"</div>
                            <div class="stat-value text-2xl tabular-nums">{s.total}</div>
                        </div>
                        <div class="stat">
                            <div class="stat-title">"Active"</div>
                            <div class="stat-value text-2xl tabular-nums">{s.active}</div>
                        </div>
                        <div class="stat">
                            <div class="stat-title">"Disabled"</div>
                            <div class="stat-value text-2xl tabular-nums">{s.disabled}</div>
                        </div>
                        <div class="stat">
                            <div class="stat-title">"Active admins"</div>
                            <div class="stat-value text-2xl tabular-nums">{s.admins}</div>
                        </div>
                    </div>
                }
            }}

            {move || vm.notice().get().map(|msg| view! {
                <div role="alert" class="alert alert-success alert-soft text-sm flex items-center justify-between gap-2">
                    <span>{msg}</span>
                    <button
                        type="button"
                        class="btn btn-ghost btn-xs"
                        on:click=move |_| vm.dismiss_notice()
                    >
                        "Dismiss"
                    </button>
                </div>
            })}

            {move || vm.error().get().map(|msg| view! { <ErrorAlert message=msg /> })}

            <div class="card bg-base-100 card-border">
                <div class="card-body p-0">
                    <div class="overflow-x-auto">
                        <table class="table table-sm">
                            <thead>
                                <tr>
                                    <th>"User"</th>
                                    <th>"Role"</th>
                                    <th>"SDLC Role"</th>
                                    <th>"Status"</th>
                                    <th class="hidden md:table-cell">"Created"</th>
                                    <th class="text-right">"Actions"</th>
                                </tr>
                            </thead>
                            <tbody>
                                <For
                                    each=move || vm.rows().get()
                                    key=|u| (u.email.clone(), u.name.clone(), u.role, u.sdlc_role, u.disabled, u.is_self)
                                    children=move |item| view! { <UserRow item=item vm=vm /> }
                                />
                            </tbody>
                        </table>
                    </div>
                    <Show when=move || vm.is_empty().get()>
                        <p class="p-6 text-center text-base-content/60">
                            {move || if vm.has_any_users().get() {
                                "No accounts match the current filter."
                            } else {
                                "No built-in accounts yet. Click Add user to create one."
                            }}
                        </p>
                    </Show>
                </div>
            </div>

            <UsersModalHost vm=vm />
        </div>
    }
}

#[component]
fn UserRow(item: UserRowItem, vm: UsersViewModel) -> impl IntoView {
    let email_for_busy = item.email.clone();
    let row_busy = move || {
        vm.busy_email()
            .get()
            .as_deref()
            .is_some_and(|e| e == email_for_busy)
    };
    let any_busy = move || vm.busy_email().get().is_some();

    let edit_item = item.clone();
    let reset_item = item.clone();
    let toggle_email = item.email.clone();
    let revoke_email = item.email.clone();
    let disabled = item.disabled;
    let is_self = item.is_self;

    view! {
        <tr class="hover:bg-base-200">
            <td>
                <div class="flex items-center gap-2">
                    <span class="font-medium">{item.name}</span>
                    {is_self.then(|| view! {
                        <span class="badge badge-xs badge-soft">"you"</span>
                    })}
                </div>
                <div class="text-xs text-base-content/60 font-mono">{item.email}</div>
            </td>
            <td>
                <RoleBadge role=item.role />
            </td>
            <td>
                <span class="badge badge-soft badge-sm">{item.sdlc_role.label()}</span>
            </td>
            <td>
                {if disabled {
                    view! { <span class="badge badge-soft badge-sm badge-error">"disabled"</span> }.into_any()
                } else {
                    view! { <span class="badge badge-soft badge-sm badge-success">"active"</span> }.into_any()
                }}
            </td>
            <td class="hidden md:table-cell text-base-content/60 whitespace-nowrap">
                {item.created_label}
            </td>
            <td class="text-right">
                <div class="flex flex-wrap items-center justify-end gap-1">
                    <button
                        type="button"
                        class="btn btn-xs btn-ghost"
                        disabled=any_busy
                        on:click=move |_| vm.open_edit_modal(&edit_item)
                    >
                        "Edit"
                    </button>
                    <button
                        type="button"
                        class="btn btn-xs btn-ghost"
                        disabled=any_busy
                        on:click=move |_| vm.open_reset_password_modal(&reset_item)
                    >
                        "Reset password"
                    </button>
                    <button
                        type="button"
                        class="btn btn-xs btn-ghost"
                        disabled=any_busy
                        on:click=move |_| vm.revoke_tokens(revoke_email.clone())
                    >
                        "Revoke tokens"
                    </button>
                    <button
                        type="button"
                        class=if disabled {
                            "btn btn-xs btn-ghost text-success"
                        } else {
                            "btn btn-xs btn-ghost text-error"
                        }
                        disabled=move || any_busy() || (is_self && !disabled)
                        on:click=move |_| vm.toggle_disabled(toggle_email.clone(), disabled)
                    >
                        {move || row_busy().then(|| view! {
                            <span class="loading loading-spinner loading-xs"></span>
                        })}
                        {if disabled { "Enable" } else { "Disable" }}
                    </button>
                </div>
            </td>
        </tr>
    }
}

#[component]
fn UsersModalHost(vm: UsersViewModel) -> impl IntoView {
    view! {
        {move || match vm.modal().get() {
            None => ().into_any(),
            Some(UsersModal::Add) => view! { <AddUserModal vm=vm /> }.into_any(),
            Some(UsersModal::Edit { email, is_self }) => {
                view! { <EditUserModal vm=vm email=email is_self=is_self /> }.into_any()
            }
            Some(UsersModal::ResetPassword { email, name }) => {
                view! { <ResetPasswordModal vm=vm email=email name=name /> }.into_any()
            }
        }}
    }
}

#[component]
fn AddUserModal(vm: UsersViewModel) -> impl IntoView {
    let on_submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        vm.submit_add_user();
    };

    view! {
        <dialog id="add-user-modal" class="modal modal-open">
            <div class="modal-box">
                <h3 class="text-lg font-semibold">"Add user"</h3>
                <p class="text-sm text-base-content/60 mt-1">
                    "Create a built-in account for CLI and dashboard sign-in."
                </p>

                <form class="flex flex-col gap-3 mt-4" on:submit=on_submit>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Full name"</legend>
                        <input
                            type="text"
                            class="input w-full"
                            placeholder="Alice"
                            prop:value=vm.form_name()
                            on:input=move |ev| vm.set_form_name(event_target_value(&ev))
                        />
                    </fieldset>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Email"</legend>
                        <input
                            type="email"
                            class="input w-full"
                            placeholder="alice@example.com"
                            prop:value=vm.form_email()
                            on:input=move |ev| vm.set_form_email(event_target_value(&ev))
                        />
                    </fieldset>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Role"</legend>
                        <RoleSelect vm=vm disabled=false />
                        <p class="label">"admin > head > lead > member"</p>
                    </fieldset>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Core SDLC Role"</legend>
                        <SdlcRoleSelect vm=vm />
                        <p class="label">"Determines the dashboard-governed LLM model for CLI sessions."</p>
                    </fieldset>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Password"</legend>
                        <input
                            type="password"
                            class="input w-full"
                            placeholder="At least 12 characters"
                            autocomplete="new-password"
                            prop:value=vm.form_password()
                            on:input=move |ev| vm.set_form_password(event_target_value(&ev))
                        />
                    </fieldset>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Confirm password"</legend>
                        <input
                            type="password"
                            class="input w-full"
                            placeholder="Repeat password"
                            autocomplete="new-password"
                            prop:value=vm.form_confirm_password()
                            on:input=move |ev| vm.set_form_confirm_password(event_target_value(&ev))
                        />
                    </fieldset>

                    {move || vm.form_error().get().map(|msg| view! { <ErrorAlert message=msg compact=true /> })}

                    <div class="modal-action">
                        <button
                            type="button"
                            class="btn btn-ghost"
                            disabled=move || vm.form_busy().get()
                            on:click=move |_| vm.close_modal()
                        >
                            "Cancel"
                        </button>
                        <button
                            type="submit"
                            class="btn"
                            disabled=move || vm.form_busy().get()
                        >
                            {move || vm.form_busy().get().then(|| view! {
                                <span class="loading loading-spinner loading-sm"></span>
                            })}
                            "Create account"
                        </button>
                    </div>
                </form>
            </div>
            <form
                method="dialog"
                class="modal-backdrop"
                on:submit=move |ev| {
                    ev.prevent_default();
                    vm.close_modal();
                }
            >
                <button type="submit">"close"</button>
            </form>
        </dialog>
    }
}

#[component]
fn EditUserModal(vm: UsersViewModel, email: String, is_self: bool) -> impl IntoView {
    let on_submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        vm.submit_edit_user();
    };

    view! {
        <dialog id="edit-user-modal" class="modal modal-open">
            <div class="modal-box">
                <h3 class="text-lg font-semibold">"Edit user"</h3>
                <p class="text-xs font-mono text-base-content/60 mt-1">{email}</p>

                <form class="flex flex-col gap-3 mt-4" on:submit=on_submit>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Full name"</legend>
                        <input
                            type="text"
                            class="input w-full"
                            prop:value=vm.form_name()
                            on:input=move |ev| vm.set_form_name(event_target_value(&ev))
                        />
                    </fieldset>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Role"</legend>
                        <RoleSelect vm=vm disabled=is_self />
                        {if is_self {
                            view! { <p class="label">"You cannot change your own role."</p> }.into_any()
                        } else {
                            view! { <p class="label">"admin > head > lead > member"</p> }.into_any()
                        }}
                    </fieldset>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Core SDLC Role"</legend>
                        <SdlcRoleSelect vm=vm />
                        <p class="label">"Determines the dashboard-governed LLM model for CLI sessions."</p>
                    </fieldset>

                    {move || vm.form_error().get().map(|msg| view! { <ErrorAlert message=msg compact=true /> })}

                    <div class="modal-action">
                        <button
                            type="button"
                            class="btn btn-ghost"
                            disabled=move || vm.form_busy().get()
                            on:click=move |_| vm.close_modal()
                        >
                            "Cancel"
                        </button>
                        <button
                            type="submit"
                            class="btn"
                            disabled=move || vm.form_busy().get()
                        >
                            {move || vm.form_busy().get().then(|| view! {
                                <span class="loading loading-spinner loading-sm"></span>
                            })}
                            "Save changes"
                        </button>
                    </div>
                </form>
            </div>
            <form
                method="dialog"
                class="modal-backdrop"
                on:submit=move |ev| {
                    ev.prevent_default();
                    vm.close_modal();
                }
            >
                <button type="submit">"close"</button>
            </form>
        </dialog>
    }
}

#[component]
fn ResetPasswordModal(vm: UsersViewModel, email: String, name: String) -> impl IntoView {
    let on_submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        vm.submit_reset_password();
    };

    view! {
        <dialog id="reset-password-modal" class="modal modal-open">
            <div class="modal-box">
                <h3 class="text-lg font-semibold">"Reset password"</h3>
                <p class="text-sm text-base-content/60 mt-1">
                    {format!("Set a new password for {name} ({email}). All active CLI and dashboard tokens will be revoked.")}
                </p>

                <form class="flex flex-col gap-3 mt-4" on:submit=on_submit>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"New password"</legend>
                        <input
                            type="password"
                            class="input w-full"
                            placeholder="At least 12 characters"
                            autocomplete="new-password"
                            prop:value=vm.form_password()
                            on:input=move |ev| vm.set_form_password(event_target_value(&ev))
                        />
                    </fieldset>
                    <fieldset class="fieldset">
                        <legend class="fieldset-legend">"Confirm password"</legend>
                        <input
                            type="password"
                            class="input w-full"
                            placeholder="Repeat password"
                            autocomplete="new-password"
                            prop:value=vm.form_confirm_password()
                            on:input=move |ev| vm.set_form_confirm_password(event_target_value(&ev))
                        />
                    </fieldset>

                    {move || vm.form_error().get().map(|msg| view! { <ErrorAlert message=msg compact=true /> })}

                    <div class="modal-action">
                        <button
                            type="button"
                            class="btn btn-ghost"
                            disabled=move || vm.form_busy().get()
                            on:click=move |_| vm.close_modal()
                        >
                            "Cancel"
                        </button>
                        <button
                            type="submit"
                            class="btn btn-warning"
                            disabled=move || vm.form_busy().get()
                        >
                            {move || vm.form_busy().get().then(|| view! {
                                <span class="loading loading-spinner loading-sm"></span>
                            })}
                            "Reset password"
                        </button>
                    </div>
                </form>
            </div>
            <form
                method="dialog"
                class="modal-backdrop"
                on:submit=move |ev| {
                    ev.prevent_default();
                    vm.close_modal();
                }
            >
                <button type="submit">"close"</button>
            </form>
        </dialog>
    }
}

#[component]
fn SdlcRoleSelect(vm: UsersViewModel) -> impl IntoView {
    view! {
        <select
            class="select w-full"
            prop:value=move || vm.form_sdlc_role().get().as_str()
            on:change=move |ev| {
                if let Ok(role) = event_target_value(&ev).parse::<SdlcRole>() {
                    vm.set_form_sdlc_role(role);
                }
            }
        >
            {SdlcRole::ALL
                .into_iter()
                .map(|r| {
                    view! {
                        <option value=r.as_str() selected=move || vm.form_sdlc_role().get() == r>
                            {r.label()}
                        </option>
                    }
                })
                .collect_view()}
        </select>
    }
}

#[component]
fn RoleSelect(vm: UsersViewModel, disabled: bool) -> impl IntoView {
    view! {
        <select
            class="select w-full"
            disabled=disabled
            prop:value=move || vm.form_role().get().as_str()
            on:change=move |ev| {
                if let Ok(role) = event_target_value(&ev).parse::<Role>() {
                    vm.set_form_role(role);
                }
            }
        >
            {Role::ALL
                .into_iter()
                .map(|r| {
                    view! {
                        <option value=r.as_str() selected=move || vm.form_role().get() == r>
                            {r.as_str()}
                        </option>
                    }
                })
                .collect_view()}
        </select>
    }
}
