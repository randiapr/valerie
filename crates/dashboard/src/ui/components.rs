// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Shared declarative daisyUI 5 view components.

use leptos::prelude::*;
use leptos_router::components::A;
use valerie_types::{Permission, Role, RunStatus};

/// Valerie brand mark (transparent PNG extracted from `valerie_logo_full.jpeg`), optionally
/// paired with the theme-aware `valerie` wordmark.
#[component]
pub fn BrandLogo(
    #[prop(default = true)] show_wordmark: bool,
    #[prop(default = "size-7")] icon_class: &'static str,
    #[prop(default = "text-lg")] text_class: &'static str,
) -> impl IntoView {
    view! {
        <span class="inline-flex items-center gap-2 shrink-0 select-none">
            <img
                src="/assets/logo.png"
                alt="Valerie"
                class=format!("{icon_class} object-contain shrink-0")
            />
            {show_wordmark.then(|| view! {
                <span class=format!("{text_class} font-semibold tracking-tight lowercase")>
                    "valerie"
                </span>
            })}
        </span>
    }
}

/// Status badge. `live` adds a loading indicator to `running` (for current status, not history).
#[component]
pub fn StatusBadge(status: RunStatus, #[prop(default = false)] live: bool) -> impl IntoView {
    let color = match status {
        RunStatus::Queued => "badge-ghost",
        RunStatus::Running => "badge-info",
        RunStatus::Succeeded => "badge-success",
        RunStatus::Failed => "badge-error",
        RunStatus::Cancelled => "badge-warning",
    };
    view! {
        <span class=format!("badge badge-soft badge-sm {color}")>
            {(live && status == RunStatus::Running)
                .then(|| view! { <span class="loading loading-dots loading-xs"></span> })}
            {status.as_str()}
        </span>
    }
}

/// Semantic daisyUI 5 badge for an RBAC [`Role`] (`admin -> head -> lead -> member`).
#[component]
pub fn RoleBadge(role: Role) -> impl IntoView {
    let color = match role {
        Role::Admin => "badge-primary",
        Role::Head => "badge-secondary",
        Role::Lead => "badge-info",
        Role::Member => "badge-ghost",
    };
    view! {
        <span class=format!("badge badge-soft badge-sm {color}")>
            {role.as_str()}
        </span>
    }
}

#[component]
pub fn ErrorAlert(message: String, #[prop(default = false)] compact: bool) -> impl IntoView {
    let class = if compact {
        "alert alert-error alert-soft text-sm"
    } else {
        "alert alert-error alert-soft"
    };
    view! {
        <div role="alert" class=class>
            <span>{message}</span>
        </div>
    }
}

#[component]
pub fn AccessDenied(required: Permission, current_role: Role) -> impl IntoView {
    view! {
        <div class="card bg-base-100 card-border max-w-lg mx-auto my-8">
            <div class="card-body gap-3">
                <div class="flex items-center justify-between gap-2">
                    <h1 class="card-title text-lg">"Access denied"</h1>
                    <RoleBadge role=current_role />
                </div>
                <p class="text-sm text-base-content/70">
                    "Your current role does not have the "
                    <code class="font-mono text-xs">{required.as_str()}</code>
                    " permission required to view this page."
                </p>
                <div class="card-actions justify-end">
                    <A href="/" attr:class="btn btn-sm">"Back to Runs"</A>
                </div>
            </div>
        </div>
    }
}
