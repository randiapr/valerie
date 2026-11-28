// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Small shared view helpers.

use chrono::{DateTime, Utc};
use leptos::prelude::*;
use valerie_types::RunStatus;

/// `live` adds a loading indicator to `running` (for current status, not history).
pub fn status_badge(status: RunStatus, live: bool) -> impl IntoView {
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

pub fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

/// "3m ago", "2h ago", or a date for older timestamps.
pub fn age(ts: DateTime<Utc>) -> String {
    let now_ms = js_sys::Date::now() as i64;
    let secs = (now_ms - ts.timestamp_millis()).max(0) / 1000;
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3_600 => format!("{}m ago", secs / 60),
        3_600..86_400 => format!("{}h ago", secs / 3_600),
        _ => ts.format("%Y-%m-%d").to_string(),
    }
}

pub fn error_alert(msg: String) -> impl IntoView {
    view! {
        <div role="alert" class="alert alert-error alert-soft">
            <span>{msg}</span>
        </div>
    }
}
