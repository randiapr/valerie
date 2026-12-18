// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! LLM Provider Views: declarative daisyUI 5 [`LlmProviderPage`] for managing built-in Anthropic
//! and Google Gemini gateway settings, encrypted API keys, rotation, and recovery.

use leptos::prelude::*;
use valerie_types::{LlmKeySource, LlmProviderSettings, LlmStoredKeyState, SdlcRole};

use super::viewmodel::LlmProviderViewModel;
use crate::features::auth::viewmodel::AuthSession;
use crate::ui::components::ErrorAlert;

#[component]
pub fn LlmProviderPage() -> impl IntoView {
    let auth = expect_context::<AuthSession>();
    let vm = LlmProviderViewModel::new(auth);

    let on_submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        vm.submit_save();
    };

    view! {
        <form class="flex flex-col gap-4" on:submit=on_submit>
            <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
                <div>
                    <h1 class="text-xl font-semibold">"LLM Provider"</h1>
                    <p class="text-sm text-base-content/60">
                        "Configure model gateway upstreams, encrypted provider API keys, and session limits."
                    </p>
                </div>
                <div class="flex flex-wrap items-center gap-2">
                    <button
                        type="button"
                        class="btn btn-sm"
                        disabled=move || vm.checking_status().get() || vm.is_busy().get()
                        on:click=move |_| vm.check_connectivity()
                    >
                        {move || vm.checking_status().get().then(|| view! {
                            <span class="loading loading-spinner loading-xs"></span>
                        })}
                        "Check connectivity"
                    </button>
                    <button
                        type="submit"
                        class="btn btn-primary btn-sm"
                        disabled=move || !vm.loaded().get() || vm.is_busy().get() || !vm.is_dirty().get()
                    >
                        {move || vm.saving().get().then(|| view! {
                            <span class="loading loading-spinner loading-xs"></span>
                        })}
                        "Save changes"
                    </button>
                </div>
            </div>

            {move || vm.settings().get().map(|s| {
                let status = vm.status().get();
                let anthropic_ok = status.as_ref().map(|st| st.upstream_ok);
                let google_ok = status.as_ref().map(|st| st.google_upstream_ok);
                view! {
                    <div class="stats stats-vertical sm:stats-horizontal bg-base-100 border border-base-300">
                        <div class="stat">
                            <div class="stat-title flex items-center gap-2">
                                <ReachabilityDot ok=anthropic_ok />
                                <span>"Anthropic (claude-*)"</span>
                            </div>
                            <div class="stat-value text-lg mt-1">
                                <KeySourceBadge
                                    source=s.anthropic.key_source
                                    stored_state=s.anthropic.stored_key_state
                                />
                            </div>
                            <div class="stat-desc font-mono truncate">{s.anthropic.upstream.clone()}</div>
                        </div>
                        <div class="stat">
                            <div class="stat-title flex items-center gap-2">
                                <ReachabilityDot ok=google_ok />
                                <span>"Google Gemini (gemini-*)"</span>
                            </div>
                            <div class="stat-value text-lg mt-1">
                                <KeySourceBadge
                                    source=s.google.key_source
                                    stored_state=s.google.stored_key_state
                                />
                            </div>
                            <div class="stat-desc font-mono truncate">{s.google.upstream.clone()}</div>
                        </div>
                        <div class="stat">
                            <div class="stat-title">"Allowed patterns"</div>
                            <div class="stat-value text-2xl tabular-nums">{s.allowed_models.len()}</div>
                            <div class="stat-desc">"Model allow-list rules"</div>
                        </div>
                        <div class="stat">
                            <div class="stat-title">"Max tokens cap"</div>
                            <div class="stat-value text-2xl tabular-nums">{format_u64(s.max_tokens_cap)}</div>
                            <div class="stat-desc">{format!("Idle timeout {}s", s.session_idle_timeout_secs)}</div>
                        </div>
                    </div>
                }
            })}

            {move || vm.has_key_decrypt_problem().get().then(|| view! {
                <div role="alert" class="alert alert-error alert-soft text-sm">
                    <div class="flex flex-col gap-1">
                        <span class="font-medium">"Stored API key decryption failed"</span>
                        <span>
                            "One or more encrypted API keys could not be decrypted because "
                            <code class="font-mono text-xs">"VALERIE_LLM_MASTER_KEY"</code>
                            " is missing or does not match the key used to encrypt them. Active requests fall back to environment variables if set. Restore the original master key and restart, overwrite with a new API key, or select "
                            <strong>"Clear stored key"</strong>
                            " (or run "
                            <code class="font-mono text-xs">"valerie-backend llm reset-keys"</code>
                            ")."
                        </span>
                    </div>
                </div>
            })}

            {move || vm.needs_rotation().get().then(|| view! {
                <div role="alert" class="alert alert-warning alert-soft text-sm flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
                    <div class="flex flex-col gap-0.5">
                        <span class="font-medium">"Master key rotation in progress"</span>
                        <span>
                            "Stored API keys were decrypted with "
                            <code class="font-mono text-xs">"VALERIE_LLM_MASTER_KEY_PREVIOUS"</code>
                            ". Re-encrypt them with the current master key, then remove the previous key env var. If the old key was compromised, also revoke and replace provider API keys in Anthropic / Google consoles."
                        </span>
                    </div>
                    <button
                        type="button"
                        class="btn btn-warning btn-sm shrink-0"
                        disabled=move || vm.is_busy().get()
                        on:click=move |_| vm.submit_reencrypt()
                    >
                        {move || vm.reencrypting().get().then(|| view! {
                            <span class="loading loading-spinner loading-xs"></span>
                        })}
                        "Re-encrypt stored keys"
                    </button>
                </div>
            })}

            {move || vm.settings().get().filter(|s| !s.encryption_configured).map(|_| view! {
                <div role="alert" class="alert alert-warning alert-soft text-sm">
                    <span>
                        <code class="font-mono text-xs">"VALERIE_LLM_MASTER_KEY"</code>
                        " is not set on the backend. Provider API keys cannot be saved from the dashboard until a 32-byte master key is configured (e.g. "
                        <code class="font-mono text-xs">"openssl rand -base64 32"</code>
                        "). Environment fallback keys and non-secret gateway settings continue to work."
                    </span>
                </div>
            })}

            {move || vm.settings().get().filter(|s| !s.persistent).map(|_| view! {
                <div role="alert" class="alert alert-info alert-soft text-sm">
                    <span>
                        "Backend storage is running in memory mode ("
                        <code class="font-mono text-xs">"[storage] catalog = \"memory\""</code>
                        "). Saved LLM provider settings apply immediately but will be lost on restart."
                    </span>
                </div>
            })}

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

            <Show
                when=move || vm.loaded().get()
                fallback=|| view! {
                    <div class="flex justify-center py-12">
                        <span class="loading loading-spinner loading-md"></span>
                    </div>
                }
            >
                {move || vm.settings().get().map(|s| {
                    let encryption_configured = s.encryption_configured;
                    let primary_kid = s.primary_key_id.clone();
                    view! {
                        <div class="grid grid-cols-1 lg:grid-cols-2 gap-4">
                            <ProviderCard
                                title="Anthropic"
                                subtitle="Serves claude-* models via the Anthropic Messages API."
                                env_var="ANTHROPIC_API_KEY"
                                upstream_placeholder="https://api.anthropic.com"
                                provider=s.anthropic
                                encryption_configured=encryption_configured
                                upstream=vm.anthropic_upstream()
                                on_upstream=Callback::new(move |v| vm.set_anthropic_upstream(v))
                                key_input=vm.anthropic_key_input()
                                on_key_input=Callback::new(move |v| vm.set_anthropic_key_input(v))
                                clear_key=vm.clear_anthropic_key()
                                on_clear_key=Callback::new(move |v| vm.set_clear_anthropic_key(v))
                                busy=vm.is_busy()
                            />
                            <ProviderCard
                                title="Google Gemini"
                                subtitle="Serves gemini-* models via the Gemini generateContent API."
                                env_var="GEMINI_API_KEY"
                                upstream_placeholder="https://generativelanguage.googleapis.com"
                                provider=s.google
                                encryption_configured=encryption_configured
                                upstream=vm.google_upstream()
                                on_upstream=Callback::new(move |v| vm.set_google_upstream(v))
                                key_input=vm.google_key_input()
                                on_key_input=Callback::new(move |v| vm.set_google_key_input(v))
                                clear_key=vm.clear_google_key()
                                on_clear_key=Callback::new(move |v| vm.set_clear_google_key(v))
                                busy=vm.is_busy()
                            />
                        </div>

                        <div class="card bg-base-100 card-border">
                            <div class="card-body gap-4">
                                <div>
                                    <h2 class="card-title text-base">"Gateway policy"</h2>
                                    <p class="text-sm text-base-content/60">
                                        "Enforced across all interactive CLI sessions proxied through the model gateway."
                                    </p>
                                </div>

                                <fieldset class="fieldset">
                                    <legend class="fieldset-legend">"Allowed models"</legend>
                                    <textarea
                                        class="textarea w-full font-mono text-sm min-h-24"
                                        placeholder="claude-*\ngemini-*"
                                        disabled=move || vm.is_busy().get()
                                        prop:value=vm.allowed_models_text()
                                        on:input=move |ev| vm.set_allowed_models_text(event_target_value(&ev))
                                    ></textarea>
                                    <p class="label">
                                        "One model id or prefix pattern per line (a trailing * matches any prefix)."
                                    </p>
                                </fieldset>

                                <div class="flex flex-col gap-3 pt-2 border-t border-base-300">
                                    <div>
                                        <h3 class="text-sm font-semibold">"Governed model contract by Core SDLC Role"</h3>
                                        <p class="text-xs text-base-content/60">
                                            "CLI sessions cannot choose a model; the gateway assigns each user the model governed for their Core SDLC Role."
                                        </p>
                                    </div>
                                    <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-3">
                                        {SdlcRole::ALL
                                            .into_iter()
                                            .map(|role| {
                                                view! {
                                                    <fieldset class="fieldset">
                                                        <legend class="fieldset-legend">{role.label()}</legend>
                                                        <input
                                                            type="text"
                                                            class="input w-full font-mono text-sm"
                                                            placeholder="claude-opus-5-5"
                                                            disabled=move || vm.is_busy().get()
                                                            prop:value=move || vm.role_models().get().model_for(role).to_owned()
                                                            on:input=move |ev| vm.set_role_model(role, event_target_value(&ev))
                                                        />
                                                    </fieldset>
                                                }
                                            })
                                            .collect_view()}
                                    </div>
                                </div>

                                <div class="grid grid-cols-1 sm:grid-cols-2 gap-4">
                                    <fieldset class="fieldset">
                                        <legend class="fieldset-legend">"Max tokens cap"</legend>
                                        <input
                                            type="number"
                                            min="1"
                                            max="1000000"
                                            class="input w-full tabular-nums"
                                            disabled=move || vm.is_busy().get()
                                            prop:value=vm.max_tokens_cap_text()
                                            on:input=move |ev| vm.set_max_tokens_cap_text(event_target_value(&ev))
                                        />
                                        <p class="label">
                                            "Largest max_tokens / maxOutputTokens a gateway call may request."
                                        </p>
                                    </fieldset>
                                    <fieldset class="fieldset">
                                        <legend class="fieldset-legend">"Session idle timeout (seconds)"</legend>
                                        <input
                                            type="number"
                                            min="60"
                                            max="86400"
                                            class="input w-full tabular-nums"
                                            disabled=move || vm.is_busy().get()
                                            prop:value=vm.session_idle_timeout_text()
                                            on:input=move |ev| vm.set_session_idle_timeout_text(event_target_value(&ev))
                                        />
                                        <p class="label">
                                            "CLI sessions unheard from for this long are closed as abandoned (heartbeats run every 60 s)."
                                        </p>
                                    </fieldset>
                                </div>

                                <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between pt-2 border-t border-base-300">
                                    <div class="flex flex-wrap items-center gap-3 text-xs text-base-content/60">
                                        {primary_kid.map(|kid| view! {
                                            <span>
                                                "Master key: "
                                                <code class="font-mono">{kid}</code>
                                            </span>
                                        })}
                                        {move || vm.updated_label().get().map(|label| view! {
                                            <span>{label}</span>
                                        })}
                                    </div>
                                    <div class="flex items-center justify-end gap-2">
                                        <button
                                            type="button"
                                            class="btn btn-ghost btn-sm"
                                            disabled=move || vm.is_busy().get() || !vm.is_dirty().get()
                                            on:click=move |_| vm.reset_form()
                                        >
                                            "Reset"
                                        </button>
                                        <button
                                            type="submit"
                                            class="btn btn-primary btn-sm"
                                            disabled=move || vm.is_busy().get() || !vm.is_dirty().get()
                                        >
                                            {move || vm.saving().get().then(|| view! {
                                                <span class="loading loading-spinner loading-xs"></span>
                                            })}
                                            "Save changes"
                                        </button>
                                    </div>
                                </div>
                            </div>
                        </div>
                    }
                })}
            </Show>
        </form>
    }
}

#[component]
#[allow(clippy::too_many_arguments)]
fn ProviderCard(
    title: &'static str,
    subtitle: &'static str,
    env_var: &'static str,
    upstream_placeholder: &'static str,
    provider: LlmProviderSettings,
    encryption_configured: bool,
    upstream: ReadSignal<String>,
    on_upstream: Callback<String>,
    key_input: ReadSignal<String>,
    on_key_input: Callback<String>,
    clear_key: ReadSignal<bool>,
    on_clear_key: Callback<bool>,
    busy: Signal<bool>,
) -> impl IntoView {
    let has_stored_blob = provider.stored_key_state != LlmStoredKeyState::None;
    let key_placeholder = match (&provider.stored_key_hint, provider.stored_key_state) {
        (Some(hint), LlmStoredKeyState::Active) => {
            format!("Stored ({hint}) — enter a new key to replace")
        }
        (Some(hint), LlmStoredKeyState::NeedsRotation) => {
            format!("Stored via previous master key ({hint}) — enter new key or re-encrypt")
        }
        (Some(hint), LlmStoredKeyState::MasterKeyMissing | LlmStoredKeyState::DecryptFailed) => {
            format!("Unreadable stored key ({hint}) — enter a new key to overwrite")
        }
        _ => format!("Enter {env_var} (write-only, encrypted at rest)"),
    };
    let env_note = if provider.env_key_configured {
        format!(
            "{env_var} is set in the environment and acts as fallback when no stored key is active."
        )
    } else {
        format!("{env_var} is not set in the environment.")
    };

    view! {
        <div class="card bg-base-100 card-border">
            <div class="card-body gap-3">
                <div class="flex items-start justify-between gap-2">
                    <div>
                        <h2 class="card-title text-base">{title}</h2>
                        <p class="text-xs text-base-content/60">{subtitle}</p>
                    </div>
                    <KeySourceBadge
                        source=provider.key_source
                        stored_state=provider.stored_key_state
                    />
                </div>

                <fieldset class="fieldset">
                    <legend class="fieldset-legend">"Upstream URL"</legend>
                    <input
                        type="url"
                        class="input w-full font-mono text-sm"
                        placeholder=upstream_placeholder
                        disabled=move || busy.get()
                        prop:value=upstream
                        on:input=move |ev| on_upstream.run(event_target_value(&ev))
                    />
                </fieldset>

                <fieldset class="fieldset">
                    <legend class="fieldset-legend">"API key (write-only)"</legend>
                    <input
                        type="password"
                        class="input w-full font-mono text-sm"
                        placeholder=key_placeholder
                        autocomplete="off"
                        disabled=move || busy.get() || !encryption_configured
                        prop:value=key_input
                        on:input=move |ev| on_key_input.run(event_target_value(&ev))
                    />
                    <p class="label">{env_note}</p>
                </fieldset>

                {has_stored_blob.then(|| {
                    let hint = provider.stored_key_hint.clone();
                    let kid = provider.stored_key_id.clone();
                    view! {
                        <div class="flex flex-wrap items-center justify-between gap-2 pt-1">
                            <div class="text-xs text-base-content/60 font-mono">
                                {hint.map(|h| format!("Stored: {h}"))}
                                {kid.map(|k| format!(" (kid {k})"))}
                            </div>
                            <label class="label cursor-pointer gap-2 p-0">
                                <input
                                    type="checkbox"
                                    class="checkbox checkbox-xs checkbox-error"
                                    disabled=move || busy.get()
                                    prop:checked=clear_key
                                    on:change=move |ev| on_clear_key.run(event_target_checked(&ev))
                                />
                                <span class="text-xs text-error">"Clear stored key on save"</span>
                            </label>
                        </div>
                    }
                })}
            </div>
        </div>
    }
}

#[component]
fn KeySourceBadge(source: LlmKeySource, stored_state: LlmStoredKeyState) -> impl IntoView {
    let (cls, label) = match (source, stored_state) {
        (_, LlmStoredKeyState::DecryptFailed) => ("badge-error", "decrypt failed"),
        (_, LlmStoredKeyState::MasterKeyMissing) => ("badge-error", "master key missing"),
        (LlmKeySource::Stored, LlmStoredKeyState::NeedsRotation) => {
            ("badge-warning", "stored (rotate)")
        }
        (LlmKeySource::Stored, _) => ("badge-success", "stored"),
        (LlmKeySource::Env, _) => ("badge-info", "env fallback"),
        (LlmKeySource::None, _) => ("badge-ghost", "not set"),
    };
    view! {
        <span class=format!("badge badge-soft badge-sm {cls}")>{label}</span>
    }
}

#[component]
fn ReachabilityDot(ok: Option<bool>) -> impl IntoView {
    let cls = match ok {
        Some(true) => "status status-success",
        Some(false) => "status status-error",
        None => "status status-neutral",
    };
    let label = match ok {
        Some(true) => "Upstream reachable",
        Some(false) => "Upstream unreachable",
        None => "Checking upstream",
    };
    view! {
        <span class=cls aria-label=label title=label></span>
    }
}

fn format_u64(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}
