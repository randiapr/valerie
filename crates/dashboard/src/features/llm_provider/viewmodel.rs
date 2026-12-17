// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! LLM Provider ViewModel: loading, editing, saving, connectivity checks, and master-key
//! rotation/recovery actions with stale-response and double-submit guards.

use leptos::prelude::*;
use leptos::task::spawn_local;
use valerie_types::{
    LlmSettingsResponse, LlmStatus, LlmStoredKeyState, SdlcRole, SdlcRoleModels,
    UpdateLlmSettingsRequest,
};

use super::model;
use crate::features::auth::viewmodel::AuthSession;
use crate::model::RequestGate;
use crate::model::error::ApiError;
use crate::model::time::now_millis;
use crate::ui::format::age_from;

#[derive(Clone, Copy)]
pub struct LlmProviderViewModel {
    settings: RwSignal<Option<LlmSettingsResponse>>,
    status: RwSignal<Option<LlmStatus>>,
    loaded: RwSignal<bool>,
    saving: RwSignal<bool>,
    reencrypting: RwSignal<bool>,
    checking_status: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    notice: RwSignal<Option<String>>,
    anthropic_upstream: RwSignal<String>,
    anthropic_key_input: RwSignal<String>,
    clear_anthropic_key: RwSignal<bool>,
    google_upstream: RwSignal<String>,
    google_key_input: RwSignal<String>,
    clear_google_key: RwSignal<bool>,
    allowed_models_text: RwSignal<String>,
    role_models: RwSignal<SdlcRoleModels>,
    max_tokens_cap_text: RwSignal<String>,
    session_idle_timeout_text: RwSignal<String>,
    gate: StoredValue<RequestGate>,
    status_gate: StoredValue<RequestGate>,
    auth: AuthSession,
}

impl LlmProviderViewModel {
    pub fn new(auth: AuthSession) -> Self {
        let vm = Self::create_signals(auth);

        Effect::new(move |_| {
            let _ = auth.revision().get();
            vm.refresh();
            vm.check_connectivity();
        });

        vm
    }

    #[cfg(test)]
    pub fn new_detached(auth: AuthSession) -> Self {
        Self::create_signals(auth)
    }

    fn create_signals(auth: AuthSession) -> Self {
        Self {
            settings: RwSignal::new(None),
            status: RwSignal::new(None),
            loaded: RwSignal::new(false),
            saving: RwSignal::new(false),
            reencrypting: RwSignal::new(false),
            checking_status: RwSignal::new(false),
            error: RwSignal::new(None),
            notice: RwSignal::new(None),
            anthropic_upstream: RwSignal::new(String::new()),
            anthropic_key_input: RwSignal::new(String::new()),
            clear_anthropic_key: RwSignal::new(false),
            google_upstream: RwSignal::new(String::new()),
            google_key_input: RwSignal::new(String::new()),
            clear_google_key: RwSignal::new(false),
            allowed_models_text: RwSignal::new(String::new()),
            role_models: RwSignal::new(SdlcRoleModels::default()),
            max_tokens_cap_text: RwSignal::new(String::new()),
            session_idle_timeout_text: RwSignal::new(String::new()),
            gate: StoredValue::new(RequestGate::default()),
            status_gate: StoredValue::new(RequestGate::default()),
            auth,
        }
    }

    pub fn settings(&self) -> ReadSignal<Option<LlmSettingsResponse>> {
        self.settings.read_only()
    }

    pub fn status(&self) -> ReadSignal<Option<LlmStatus>> {
        self.status.read_only()
    }

    pub fn loaded(&self) -> ReadSignal<bool> {
        self.loaded.read_only()
    }

    pub fn saving(&self) -> ReadSignal<bool> {
        self.saving.read_only()
    }

    pub fn reencrypting(&self) -> ReadSignal<bool> {
        self.reencrypting.read_only()
    }

    pub fn checking_status(&self) -> ReadSignal<bool> {
        self.checking_status.read_only()
    }

    pub fn error(&self) -> ReadSignal<Option<String>> {
        self.error.read_only()
    }

    pub fn notice(&self) -> ReadSignal<Option<String>> {
        self.notice.read_only()
    }

    pub fn dismiss_notice(&self) {
        self.notice.set(None);
    }

    pub fn anthropic_upstream(&self) -> ReadSignal<String> {
        self.anthropic_upstream.read_only()
    }

    pub fn set_anthropic_upstream(&self, value: String) {
        self.anthropic_upstream.set(value);
    }

    pub fn anthropic_key_input(&self) -> ReadSignal<String> {
        self.anthropic_key_input.read_only()
    }

    pub fn set_anthropic_key_input(&self, value: String) {
        if !value.trim().is_empty() {
            self.clear_anthropic_key.set(false);
        }
        self.anthropic_key_input.set(value);
    }

    pub fn clear_anthropic_key(&self) -> ReadSignal<bool> {
        self.clear_anthropic_key.read_only()
    }

    pub fn set_clear_anthropic_key(&self, clear: bool) {
        if clear {
            self.anthropic_key_input.set(String::new());
        }
        self.clear_anthropic_key.set(clear);
    }

    pub fn google_upstream(&self) -> ReadSignal<String> {
        self.google_upstream.read_only()
    }

    pub fn set_google_upstream(&self, value: String) {
        self.google_upstream.set(value);
    }

    pub fn google_key_input(&self) -> ReadSignal<String> {
        self.google_key_input.read_only()
    }

    pub fn set_google_key_input(&self, value: String) {
        if !value.trim().is_empty() {
            self.clear_google_key.set(false);
        }
        self.google_key_input.set(value);
    }

    pub fn clear_google_key(&self) -> ReadSignal<bool> {
        self.clear_google_key.read_only()
    }

    pub fn set_clear_google_key(&self, clear: bool) {
        if clear {
            self.google_key_input.set(String::new());
        }
        self.clear_google_key.set(clear);
    }

    pub fn allowed_models_text(&self) -> ReadSignal<String> {
        self.allowed_models_text.read_only()
    }

    pub fn set_allowed_models_text(&self, value: String) {
        self.allowed_models_text.set(value);
    }

    pub fn role_models(&self) -> ReadSignal<SdlcRoleModels> {
        self.role_models.read_only()
    }

    pub fn set_role_model(&self, role: SdlcRole, value: String) {
        self.role_models.update(|m| m.set_for(role, value));
    }

    pub fn max_tokens_cap_text(&self) -> ReadSignal<String> {
        self.max_tokens_cap_text.read_only()
    }

    pub fn set_max_tokens_cap_text(&self, value: String) {
        self.max_tokens_cap_text.set(value);
    }

    pub fn session_idle_timeout_text(&self) -> ReadSignal<String> {
        self.session_idle_timeout_text.read_only()
    }

    pub fn set_session_idle_timeout_text(&self, value: String) {
        self.session_idle_timeout_text.set(value);
    }

    pub fn is_busy(&self) -> Signal<bool> {
        let saving = self.saving;
        let reencrypting = self.reencrypting;
        Signal::derive(move || saving.get() || reencrypting.get())
    }

    pub fn needs_rotation(&self) -> Signal<bool> {
        let settings = self.settings;
        Signal::derive(move || {
            settings.with(|opt| {
                opt.as_ref().is_some_and(|s| {
                    s.anthropic.stored_key_state == LlmStoredKeyState::NeedsRotation
                        || s.google.stored_key_state == LlmStoredKeyState::NeedsRotation
                })
            })
        })
    }

    pub fn has_key_decrypt_problem(&self) -> Signal<bool> {
        let settings = self.settings;
        Signal::derive(move || {
            settings.with(|opt| {
                opt.as_ref().is_some_and(|s| {
                    is_key_problem(s.anthropic.stored_key_state)
                        || is_key_problem(s.google.stored_key_state)
                })
            })
        })
    }

    pub fn is_dirty(&self) -> Signal<bool> {
        let vm = *self;
        Signal::derive(move || {
            vm.settings.with(|opt| {
                let Some(s) = opt.as_ref() else {
                    return false;
                };
                vm.anthropic_upstream.get().trim().trim_end_matches('/')
                    != s.anthropic.upstream.as_str()
                    || vm.google_upstream.get().trim().trim_end_matches('/')
                        != s.google.upstream.as_str()
                    || !vm.anthropic_key_input.get().trim().is_empty()
                    || vm.clear_anthropic_key.get()
                    || !vm.google_key_input.get().trim().is_empty()
                    || vm.clear_google_key.get()
                    || model::parse_allowed_models(&vm.allowed_models_text.get())
                        != s.allowed_models
                    || vm.role_models.get() != s.role_models
                    || vm.max_tokens_cap_text.get().trim() != s.max_tokens_cap.to_string()
                    || vm.session_idle_timeout_text.get().trim()
                        != s.session_idle_timeout_secs.to_string()
            })
        })
    }

    pub fn updated_label(&self) -> Signal<Option<String>> {
        let settings = self.settings;
        Signal::derive(move || {
            let now_ms = now_millis();
            settings.with(|opt| {
                let s = opt.as_ref()?;
                let ts = s.updated_at?;
                let age = age_from(ts, now_ms);
                Some(match s.updated_by.as_deref() {
                    Some(by) if !by.is_empty() => format!("Last updated {age} by {by}"),
                    _ => format!("Last updated {age}"),
                })
            })
        })
    }

    fn hydrate_form(&self, data: &LlmSettingsResponse) {
        self.anthropic_upstream.set(data.anthropic.upstream.clone());
        self.anthropic_key_input.set(String::new());
        self.clear_anthropic_key.set(false);
        self.google_upstream.set(data.google.upstream.clone());
        self.google_key_input.set(String::new());
        self.clear_google_key.set(false);
        self.allowed_models_text
            .set(model::format_allowed_models(&data.allowed_models));
        self.role_models.set(data.role_models.clone());
        self.max_tokens_cap_text
            .set(data.max_tokens_cap.to_string());
        self.session_idle_timeout_text
            .set(data.session_idle_timeout_secs.to_string());
    }

    pub fn reset_form(&self) {
        if self.saving.get_untracked() || self.reencrypting.get_untracked() {
            return;
        }
        if let Some(current) = self.settings.get_untracked() {
            self.hydrate_form(&current);
            self.error.set(None);
        }
    }

    pub fn begin_request(&self) -> u64 {
        self.gate.with_value(RequestGate::next)
    }

    pub fn apply_fetch_result(&self, ticket: u64, result: Result<LlmSettingsResponse, ApiError>) {
        if self.settings.is_disposed() || !self.gate.with_value(|g| g.is_latest(ticket)) {
            return;
        }
        match result {
            Ok(data) => {
                self.hydrate_form(&data);
                self.settings.set(Some(data));
                self.error.set(None);
            }
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                    return;
                }
                self.error.set(Some(err.to_string()));
            }
        }
        self.loaded.set(true);
    }

    pub fn refresh(&self) {
        let vm = *self;
        let ticket = self.begin_request();
        spawn_local(async move {
            let res = model::get_settings().await;
            vm.apply_fetch_result(ticket, res);
        });
    }

    pub fn begin_status_request(&self) -> u64 {
        self.checking_status.set(true);
        self.status_gate.with_value(RequestGate::next)
    }

    pub fn apply_status_result(&self, ticket: u64, result: Result<LlmStatus, ApiError>) {
        if self.status.is_disposed() || !self.status_gate.with_value(|g| g.is_latest(ticket)) {
            return;
        }
        self.checking_status.set(false);
        match result {
            Ok(status) => self.status.set(Some(status)),
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                }
            }
        }
    }

    pub fn check_connectivity(&self) {
        let vm = *self;
        let ticket = self.begin_status_request();
        spawn_local(async move {
            let res = model::get_status().await;
            vm.apply_status_result(ticket, res);
        });
    }

    pub fn begin_save(&self) -> Option<UpdateLlmSettingsRequest> {
        if self.saving.get_untracked() || self.reencrypting.get_untracked() {
            return None;
        }
        let encryption_configured = self
            .settings
            .get_untracked()
            .is_some_and(|s| s.encryption_configured);
        match model::validate_settings_form(
            &self.anthropic_upstream.get_untracked(),
            &self.anthropic_key_input.get_untracked(),
            self.clear_anthropic_key.get_untracked(),
            &self.google_upstream.get_untracked(),
            &self.google_key_input.get_untracked(),
            self.clear_google_key.get_untracked(),
            &self.allowed_models_text.get_untracked(),
            &self.role_models.get_untracked(),
            &self.max_tokens_cap_text.get_untracked(),
            &self.session_idle_timeout_text.get_untracked(),
            encryption_configured,
        ) {
            Ok(req) => {
                self.saving.set(true);
                self.error.set(None);
                Some(req)
            }
            Err(msg) => {
                self.error.set(Some(msg));
                None
            }
        }
    }

    pub fn finish_save(&self, result: Result<LlmSettingsResponse, ApiError>) {
        if self.saving.is_disposed() {
            return;
        }
        self.saving.set(false);
        match result {
            Ok(updated) => {
                self.hydrate_form(&updated);
                self.settings.set(Some(updated));
                self.error.set(None);
                self.notice.set(Some(
                    "LLM provider settings saved and applied to the model gateway.".to_owned(),
                ));
            }
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                    return;
                }
                self.error.set(Some(err.to_string()));
            }
        }
    }

    pub fn submit_save(&self) {
        let Some(req) = self.begin_save() else {
            return;
        };
        let vm = *self;
        spawn_local(async move {
            let res = model::update_settings(&req).await;
            let ok = res.is_ok();
            vm.finish_save(res);
            if ok {
                vm.check_connectivity();
            }
        });
    }

    pub fn begin_reencrypt(&self) -> bool {
        if self.saving.get_untracked() || self.reencrypting.get_untracked() {
            return false;
        }
        self.reencrypting.set(true);
        self.error.set(None);
        true
    }

    pub fn finish_reencrypt(&self, result: Result<LlmSettingsResponse, ApiError>) {
        if self.reencrypting.is_disposed() {
            return;
        }
        self.reencrypting.set(false);
        match result {
            Ok(updated) => {
                self.hydrate_form(&updated);
                self.settings.set(Some(updated));
                self.error.set(None);
                self.notice.set(Some(
                    "Re-encrypted stored provider API keys under the current VALERIE_LLM_MASTER_KEY."
                        .to_owned(),
                ));
            }
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                    return;
                }
                self.error.set(Some(err.to_string()));
            }
        }
    }

    pub fn submit_reencrypt(&self) {
        if !self.begin_reencrypt() {
            return;
        }
        let vm = *self;
        spawn_local(async move {
            let res = model::reencrypt_settings().await;
            vm.finish_reencrypt(res);
        });
    }
}

fn is_key_problem(state: LlmStoredKeyState) -> bool {
    matches!(
        state,
        LlmStoredKeyState::MasterKeyMissing | LlmStoredKeyState::DecryptFailed
    )
}

#[cfg(test)]
mod tests {
    use valerie_types::{ApiKeyUpdate, LlmKeySource, LlmProviderSettings, Role, UserProfile};

    use super::*;
    use crate::features::auth::viewmodel::AuthState;

    fn admin_session() -> AuthSession {
        AuthSession::new_with_state(AuthState::Authenticated {
            profile: UserProfile::for_role(
                Some("admin@example.com".into()),
                Some("Admin".into()),
                Role::Admin,
            ),
        })
    }

    fn sample_settings(
        anthropic_state: LlmStoredKeyState,
        encryption_configured: bool,
    ) -> LlmSettingsResponse {
        LlmSettingsResponse {
            anthropic: LlmProviderSettings {
                upstream: "https://api.anthropic.com".into(),
                key_source: if matches!(
                    anthropic_state,
                    LlmStoredKeyState::Active | LlmStoredKeyState::NeedsRotation
                ) {
                    LlmKeySource::Stored
                } else {
                    LlmKeySource::None
                },
                stored_key_state: anthropic_state,
                stored_key_hint: (anthropic_state != LlmStoredKeyState::None)
                    .then(|| "sk-a…9999".into()),
                stored_key_id: (anthropic_state != LlmStoredKeyState::None)
                    .then(|| "0123456789abcdef".into()),
                env_key_configured: false,
            },
            google: LlmProviderSettings {
                upstream: "https://generativelanguage.googleapis.com".into(),
                key_source: LlmKeySource::Env,
                stored_key_state: LlmStoredKeyState::None,
                stored_key_hint: None,
                stored_key_id: None,
                env_key_configured: true,
            },
            allowed_models: vec!["claude-*".into(), "gemini-*".into()],
            role_models: SdlcRoleModels::default(),
            max_tokens_cap: 64_000,
            session_idle_timeout_secs: 600,
            encryption_configured,
            rotation_key_configured: anthropic_state == LlmStoredKeyState::NeedsRotation,
            primary_key_id: encryption_configured.then(|| "fedcba9876543210".into()),
            persistent: true,
            updated_at: None,
            updated_by: None,
        }
    }

    #[test]
    fn hydrates_tracks_dirty_and_clears_secret_inputs_after_save() {
        let owner = Owner::new();
        owner.with(|| {
            let vm = LlmProviderViewModel::new_detached(admin_session());
            let t1 = vm.begin_request();
            let t2 = vm.begin_request();

            vm.apply_fetch_result(t2, Ok(sample_settings(LlmStoredKeyState::None, true)));
            // Stale error is ignored.
            vm.apply_fetch_result(t1, Err(ApiError::Network("stale".into())));
            assert_eq!(vm.error().get_untracked(), None);
            assert!(!vm.is_dirty().get_untracked());

            vm.set_anthropic_key_input("sk-ant-new-secret-key".into());
            vm.set_max_tokens_cap_text("32000".into());
            assert!(vm.is_dirty().get_untracked());

            let req = vm.begin_save().unwrap();
            assert_eq!(
                req.anthropic_api_key,
                ApiKeyUpdate::Set {
                    value: "sk-ant-new-secret-key".into()
                }
            );
            assert_eq!(req.google_api_key, ApiKeyUpdate::Keep);
            assert_eq!(req.max_tokens_cap, 32_000);
            // Double submit rejected while saving.
            assert!(vm.begin_save().is_none());

            let mut saved = sample_settings(LlmStoredKeyState::Active, true);
            saved.max_tokens_cap = 32_000;
            vm.finish_save(Ok(saved));
            assert_eq!(vm.anthropic_key_input().get_untracked(), "");
            assert!(!vm.is_dirty().get_untracked());
            assert!(vm.notice().get_untracked().is_some());
        });
    }

    #[test]
    fn tracks_rotation_and_decrypt_problem_flags_and_clear_recovery() {
        let owner = Owner::new();
        owner.with(|| {
            let vm = LlmProviderViewModel::new_detached(admin_session());
            let t = vm.begin_request();
            vm.apply_fetch_result(
                t,
                Ok(sample_settings(LlmStoredKeyState::NeedsRotation, true)),
            );
            assert!(vm.needs_rotation().get_untracked());
            assert!(!vm.has_key_decrypt_problem().get_untracked());

            assert!(vm.begin_reencrypt());
            assert!(!vm.begin_reencrypt(), "double reencrypt rejected");
            vm.finish_reencrypt(Ok(sample_settings(LlmStoredKeyState::Active, true)));
            assert!(!vm.needs_rotation().get_untracked());

            // Missing master key state allows Clear recovery without encryption configured.
            let t2 = vm.begin_request();
            vm.apply_fetch_result(
                t2,
                Ok(sample_settings(LlmStoredKeyState::MasterKeyMissing, false)),
            );
            assert!(vm.has_key_decrypt_problem().get_untracked());

            vm.set_clear_anthropic_key(true);
            let req = vm.begin_save().unwrap();
            assert_eq!(req.anthropic_api_key, ApiKeyUpdate::Clear);
        });
    }
}
