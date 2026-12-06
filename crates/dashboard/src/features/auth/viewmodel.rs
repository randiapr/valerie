// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Auth ViewModels: reactive [`AuthSession`] context, [`LoginViewModel`], and RBAC-filtered
//! [`SidebarViewModel`].

use leptos::prelude::*;
use leptos::task::spawn_local;
use valerie_types::{AuthSetupStatus, Organization, Permission, RunSummary, UserProfile};

use super::model::{self, AuthResult};
use crate::features::setup::model as setup_model;
use crate::model::error::ApiError;
use crate::model::storage;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthState {
    Loading,
    Unauthenticated,
    Authenticated { profile: UserProfile },
}

/// Shared reactive session state provided at the root of the app.
#[derive(Clone, Copy)]
pub struct AuthSession {
    state: RwSignal<AuthState>,
    needs_setup: RwSignal<bool>,
    organization: RwSignal<Option<Organization>>,
    revision: RwSignal<u64>,
}

impl AuthSession {
    pub fn new() -> Self {
        Self {
            state: RwSignal::new(AuthState::Loading),
            needs_setup: RwSignal::new(false),
            organization: RwSignal::new(None),
            revision: RwSignal::new(0),
        }
    }

    #[cfg(test)]
    pub fn new_with_state(state: AuthState) -> Self {
        Self::new_with_setup(state, false)
    }

    #[cfg(test)]
    pub fn new_with_setup(state: AuthState, needs_setup: bool) -> Self {
        Self {
            state: RwSignal::new(state),
            needs_setup: RwSignal::new(needs_setup),
            organization: RwSignal::new(None),
            revision: RwSignal::new(0),
        }
    }

    pub fn state(&self) -> ReadSignal<AuthState> {
        self.state.read_only()
    }

    pub fn needs_setup(&self) -> ReadSignal<bool> {
        self.needs_setup.read_only()
    }

    pub fn organization(&self) -> ReadSignal<Option<Organization>> {
        self.organization.read_only()
    }

    pub fn revision(&self) -> ReadSignal<u64> {
        self.revision.read_only()
    }

    pub fn mark_setup_complete(&self) {
        if self.needs_setup.is_disposed() {
            return;
        }
        self.needs_setup.set(false);
    }

    pub fn apply_setup_status(&self, status: AuthSetupStatus) {
        if self.state.is_disposed() {
            return;
        }
        self.needs_setup.set(status.needs_setup);
        if status.organization.is_some() {
            self.organization.set(status.organization);
        }
    }

    pub fn bootstrap(&self) {
        let session = *self;
        if storage::load_token().trim().is_empty() {
            storage::clear_session();
            spawn_local(async move {
                if let Ok(status) = setup_model::fetch_setup_status().await {
                    session.apply_setup_status(status);
                }
                if !session.state.is_disposed() {
                    session.state.set(AuthState::Unauthenticated);
                }
            });
            return;
        }
        spawn_local(async move {
            let res = model::verify_session().await;
            if res.is_err()
                && let Ok(status) = setup_model::fetch_setup_status().await
            {
                session.apply_setup_status(status);
            }
            session.apply_bootstrap_result(res);
        });
    }

    pub fn apply_bootstrap_result(&self, result: Result<AuthResult, ApiError>) {
        if self.state.is_disposed() {
            return;
        }
        match result {
            Ok(auth) => {
                storage::save_csrf_token(&auth.csrf_raw);
                self.needs_setup.set(false);
                if auth.organization.is_some() {
                    self.organization.set(auth.organization);
                }
                self.state.set(AuthState::Authenticated {
                    profile: auth.profile,
                });
                self.bump_revision();
            }
            Err(_) => {
                storage::clear_session();
                self.state.set(AuthState::Unauthenticated);
            }
        }
    }

    pub fn complete_sign_in(&self, auth: AuthResult) {
        if self.state.is_disposed() {
            return;
        }
        storage::save_token(&auth.token);
        storage::save_csrf_token(&auth.csrf_raw);
        self.needs_setup.set(false);
        if auth.organization.is_some() {
            self.organization.set(auth.organization);
        }
        self.state.set(AuthState::Authenticated {
            profile: auth.profile,
        });
        self.bump_revision();
    }

    /// Updates the stored `x-csrf-token` and in-memory profile after a self-profile edit.
    pub fn update_profile_csrf(&self, csrf_raw: &str) {
        if self.state.is_disposed() {
            return;
        }
        if let Ok(profile) = UserProfile::from_header_json(csrf_raw) {
            storage::save_csrf_token(csrf_raw);
            self.state.set(AuthState::Authenticated { profile });
        }
    }

    pub fn handle_unauthorized(&self) {
        if self.state.is_disposed() {
            return;
        }
        storage::clear_session();
        self.state.set(AuthState::Unauthenticated);
        self.bump_revision();
    }

    pub fn sign_out(&self, on_done: impl FnOnce() + 'static) {
        let session = *self;
        spawn_local(async move {
            let _ = model::logout().await;
            session.finish_sign_out();
            on_done();
        });
    }

    pub fn finish_sign_out(&self) {
        if self.state.is_disposed() {
            return;
        }
        storage::clear_session();
        self.state.set(AuthState::Unauthenticated);
        self.bump_revision();
    }

    pub fn profile(&self) -> Option<UserProfile> {
        self.state.with(|s| match s {
            AuthState::Authenticated { profile, .. } => Some(profile.clone()),
            _ => None,
        })
    }

    pub fn has_permission(&self, perm: Permission) -> bool {
        self.state.with(|s| match s {
            AuthState::Authenticated { profile, .. } => profile.has_permission(perm),
            _ => false,
        })
    }

    pub fn can_cancel_run(&self, run: &RunSummary) -> bool {
        self.state.with(|s| match s {
            AuthState::Authenticated { profile, .. } => can_profile_cancel_run(profile, run),
            _ => false,
        })
    }

    fn bump_revision(&self) {
        self.revision.update(|n| *n = n.wrapping_add(1));
    }
}

/// Pure RBAC rule for cancelling a run: `lead`/`head`/`admin` (`runs:cancel`) may cancel any
/// run, and a `member` may cancel runs recorded under their own email.
pub fn can_profile_cancel_run(profile: &UserProfile, run: &RunSummary) -> bool {
    profile.has_permission(Permission::RunsCancel)
        || (profile.email.is_some() && run.actor == profile.email)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMode {
    Password,
    ApiToken,
}

/// ViewModel for `/login` supporting email+password and API token sign-in.
#[derive(Clone, Copy)]
pub struct LoginViewModel {
    mode: RwSignal<LoginMode>,
    email: RwSignal<String>,
    password: RwSignal<String>,
    token: RwSignal<String>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
}

impl LoginViewModel {
    pub fn new() -> Self {
        Self {
            mode: RwSignal::new(LoginMode::Password),
            email: RwSignal::new(String::new()),
            password: RwSignal::new(String::new()),
            token: RwSignal::new(String::new()),
            busy: RwSignal::new(false),
            error: RwSignal::new(None),
        }
    }

    pub fn mode(&self) -> ReadSignal<LoginMode> {
        self.mode.read_only()
    }

    pub fn email(&self) -> ReadSignal<String> {
        self.email.read_only()
    }

    pub fn password(&self) -> ReadSignal<String> {
        self.password.read_only()
    }

    pub fn token(&self) -> ReadSignal<String> {
        self.token.read_only()
    }

    pub fn busy(&self) -> ReadSignal<bool> {
        self.busy.read_only()
    }

    pub fn error(&self) -> ReadSignal<Option<String>> {
        self.error.read_only()
    }

    pub fn switch_mode(&self, mode: LoginMode) {
        if self.busy.get_untracked() {
            return;
        }
        self.mode.set(mode);
        self.error.set(None);
    }

    pub fn set_email(&self, value: String) {
        self.email.set(value);
    }

    pub fn set_password(&self, value: String) {
        self.password.set(value);
    }

    pub fn set_token(&self, value: String) {
        self.token.set(value);
    }

    pub fn begin_password_submit(&self) -> Option<(String, String)> {
        if self.busy.get_untracked() {
            return None;
        }
        let email = self.email.get_untracked().trim().to_owned();
        let password = self.password.get_untracked();
        if email.is_empty() || password.is_empty() {
            self.error
                .set(Some("Enter both email and password.".to_owned()));
            return None;
        }
        self.busy.set(true);
        self.error.set(None);
        Some((email, password))
    }

    pub fn begin_token_submit(&self) -> Option<String> {
        if self.busy.get_untracked() {
            return None;
        }
        let token = self.token.get_untracked().trim().to_owned();
        if token.is_empty() {
            self.error.set(Some("Enter an API token.".to_owned()));
            return None;
        }
        self.busy.set(true);
        self.error.set(None);
        Some(token)
    }

    pub fn finish_submit_err(&self, err: ApiError) {
        if self.busy.is_disposed() {
            return;
        }
        self.error.set(Some(err.to_string()));
        self.busy.set(false);
    }

    pub fn finish_submit_ok(&self) {
        if self.busy.is_disposed() {
            return;
        }
        self.password.set(String::new());
        self.token.set(String::new());
        self.error.set(None);
        self.busy.set(false);
    }

    pub fn submit(&self, auth: AuthSession, on_success: impl FnOnce() + 'static) {
        let vm = *self;
        match self.mode.get_untracked() {
            LoginMode::Password => {
                let Some((email, password)) = self.begin_password_submit() else {
                    return;
                };
                spawn_local(async move {
                    match model::login_password(&email, &password).await {
                        Ok(result) => {
                            auth.complete_sign_in(result);
                            vm.finish_submit_ok();
                            on_success();
                        }
                        Err(e) => vm.finish_submit_err(e),
                    }
                });
            }
            LoginMode::ApiToken => {
                let Some(token) = self.begin_token_submit() else {
                    return;
                };
                spawn_local(async move {
                    match model::login_token(&token).await {
                        Ok(result) => {
                            auth.complete_sign_in(result);
                            vm.finish_submit_ok();
                            on_success();
                        }
                        Err(e) => vm.finish_submit_err(e),
                    }
                });
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavItem {
    pub href: &'static str,
    pub label: &'static str,
    pub active: bool,
}

/// Projects the authenticated [`UserProfile`] and active route path into RBAC-filtered sidebar
/// navigation items.
pub fn build_nav_items(profile: &UserProfile, current_path: &str) -> Vec<NavItem> {
    let mut items = Vec::new();
    if profile.has_permission(Permission::RunsRead) {
        let active = current_path == "/" || current_path.starts_with("/runs");
        items.push(NavItem {
            href: "/",
            label: "Runs",
            active,
        });
    }
    if profile.has_permission(Permission::UsageRead) {
        let active = current_path == "/usage" || current_path.starts_with("/usage/");
        items.push(NavItem {
            href: "/usage",
            label: "Usage",
            active,
        });
    }
    if profile.has_permission(Permission::UsersManage) {
        let active = current_path == "/users" || current_path.starts_with("/users/");
        items.push(NavItem {
            href: "/users",
            label: "Users",
            active,
        });
    }
    if profile.has_permission(Permission::LlmManage) {
        let active =
            current_path == "/llm-providers" || current_path.starts_with("/llm-providers/");
        items.push(NavItem {
            href: "/llm-providers",
            label: "LLM Provider",
            active,
        });
    }
    items
}

/// ViewModel for the responsive, collapsible [`super::view::AppShell`] sidebar.
#[derive(Clone, Copy)]
pub struct SidebarViewModel {
    auth: AuthSession,
    collapsed: RwSignal<bool>,
}

impl SidebarViewModel {
    pub fn new(auth: AuthSession) -> Self {
        Self {
            auth,
            collapsed: RwSignal::new(storage::load_sidebar_collapsed()),
        }
    }

    pub fn collapsed(&self) -> ReadSignal<bool> {
        self.collapsed.read_only()
    }

    pub fn toggle_collapsed(&self) {
        let next = !self.collapsed.get_untracked();
        self.collapsed.set(next);
        storage::save_sidebar_collapsed(next);
    }

    pub fn nav_items(&self, current_path: &str) -> Vec<NavItem> {
        self.auth
            .profile()
            .map(|p| build_nav_items(&p, current_path))
            .unwrap_or_default()
    }

    pub fn sign_out(&self, on_done: impl FnOnce() + 'static) {
        self.auth.sign_out(on_done);
    }
}

#[cfg(test)]
mod tests {
    use jiff::{civil::datetime, tz::Offset};
    use valerie_types::{Role, RunSource, RunStatus};

    use super::*;

    fn sample_run(actor: Option<&str>) -> RunSummary {
        let ts = Offset::UTC
            .to_timestamp(datetime(2026, 11, 30, 12, 0, 0, 0))
            .unwrap();
        RunSummary {
            run_id: "00000000-0000-0000-0000-000000000000".parse().unwrap(),
            status: RunStatus::Running,
            source: RunSource::Backend,
            actor: actor.map(str::to_owned),
            prompt: "task".into(),
            model: "claude-opus-5-5".into(),
            repo: None,
            error: None,
            created_at: ts,
            updated_at: ts,
            input_tokens: 0,
            output_tokens: 0,
            cost_micros: 0,
        }
    }

    #[test]
    fn sidebar_nav_filters_usage_by_rbac_role() {
        let member = UserProfile::for_role(Some("m@x.com".into()), Some("M".into()), Role::Member);
        let lead = UserProfile::for_role(Some("l@x.com".into()), Some("L".into()), Role::Lead);
        let head = UserProfile::for_role(Some("h@x.com".into()), Some("H".into()), Role::Head);
        let admin = UserProfile::for_role(None, None, Role::Admin);

        let m_items = build_nav_items(&member, "/runs/123");
        assert_eq!(m_items.len(), 1);
        assert_eq!(m_items[0].href, "/");
        assert!(m_items[0].active);

        assert_eq!(build_nav_items(&lead, "/").len(), 1);

        let h_items = build_nav_items(&head, "/usage");
        assert_eq!(h_items.len(), 2);
        assert!(!h_items[0].active);
        assert_eq!(h_items[1].href, "/usage");
        assert!(h_items[1].active);

        let a_items = build_nav_items(&admin, "/users");
        assert_eq!(a_items.len(), 4);
        assert_eq!(a_items[2].href, "/users");
        assert_eq!(a_items[2].label, "Users");
        assert!(a_items[2].active);
        assert_eq!(a_items[3].href, "/llm-providers");
        assert_eq!(a_items[3].label, "LLM Provider");
        assert!(!a_items[3].active);

        let llm_items = build_nav_items(&admin, "/llm-providers");
        assert!(llm_items[3].active);
    }

    #[test]
    fn cancel_rbac_allows_lead_plus_and_member_owner_only() {
        let member = UserProfile::for_role(Some("alice@x.com".into()), None, Role::Member);
        let lead = UserProfile::for_role(Some("lead@x.com".into()), None, Role::Lead);

        let alice_run = sample_run(Some("alice@x.com"));
        let bob_run = sample_run(Some("bob@x.com"));

        assert!(can_profile_cancel_run(&member, &alice_run));
        assert!(!can_profile_cancel_run(&member, &bob_run));
        assert!(can_profile_cancel_run(&lead, &bob_run));
    }

    #[test]
    fn login_viewmodel_validates_and_guards_double_submit() {
        let owner = Owner::new();
        owner.with(|| {
            let vm = LoginViewModel::new();
            assert_eq!(vm.mode().get_untracked(), LoginMode::Password);
            assert!(vm.begin_password_submit().is_none());
            assert!(vm.error().get_untracked().is_some());

            vm.set_email("  alice@example.com ".into());
            vm.set_password("secret".into());
            assert_eq!(
                vm.begin_password_submit(),
                Some(("alice@example.com".into(), "secret".into()))
            );
            assert!(vm.busy().get_untracked());
            assert!(vm.error().get_untracked().is_none());
            // Double-submit while busy is rejected.
            assert!(vm.begin_password_submit().is_none());

            vm.finish_submit_err(ApiError::Unauthorized(Some(
                "Wrong email or password.".into(),
            )));
            assert!(!vm.busy().get_untracked());
            assert_eq!(
                vm.error().get_untracked().as_deref(),
                Some("Wrong email or password.")
            );

            vm.switch_mode(LoginMode::ApiToken);
            assert_eq!(vm.mode().get_untracked(), LoginMode::ApiToken);
            assert!(vm.error().get_untracked().is_none());
            assert!(vm.begin_token_submit().is_none());

            vm.set_token("  vlr_abc  ".into());
            assert_eq!(vm.begin_token_submit(), Some("vlr_abc".into()));
            vm.finish_submit_ok();
            assert!(!vm.busy().get_untracked());
            assert_eq!(vm.token().get_untracked(), "");
        });
    }

    #[test]
    fn auth_session_updates_state_and_revision_on_sign_in_and_out() {
        let owner = Owner::new();
        owner.with(|| {
            let session = AuthSession::new();
            assert_eq!(session.state().get_untracked(), AuthState::Loading);
            assert_eq!(session.revision().get_untracked(), 0);

            let profile =
                UserProfile::for_role(Some("h@x.com".into()), Some("Head".into()), Role::Head);
            let org = Organization {
                name: "Acme Corp".into(),
                slug: "acme-corp".into(),
                created_at: jiff::Timestamp::UNIX_EPOCH,
            };
            session.apply_setup_status(AuthSetupStatus {
                needs_setup: true,
                organization: None,
            });
            assert!(session.needs_setup().get_untracked());

            session.complete_sign_in(AuthResult {
                token: "vlr_tok".into(),
                csrf_raw: profile.to_header_json(),
                profile: profile.clone(),
                organization: Some(org.clone()),
            });
            assert!(!session.needs_setup().get_untracked());
            assert_eq!(session.organization().get_untracked(), Some(org));
            assert_eq!(session.revision().get_untracked(), 1);
            assert!(session.has_permission(Permission::UsageRead));
            assert!(!session.has_permission(Permission::UsersManage));

            session.finish_sign_out();
            assert_eq!(session.state().get_untracked(), AuthState::Unauthenticated);
            assert_eq!(session.revision().get_untracked(), 2);
            assert!(!session.has_permission(Permission::RunsRead));
        });
    }

    #[test]
    fn sidebar_viewmodel_toggles_and_persists_collapsed_state() {
        let owner = Owner::new();
        owner.with(|| {
            storage::save_sidebar_collapsed(false);
            let session = AuthSession::new_with_state(AuthState::Unauthenticated);
            let vm = SidebarViewModel::new(session);
            assert!(!vm.collapsed().get_untracked());

            vm.toggle_collapsed();
            assert!(vm.collapsed().get_untracked());
            assert!(storage::load_sidebar_collapsed());

            let reopened = SidebarViewModel::new(session);
            assert!(reopened.collapsed().get_untracked());
            reopened.toggle_collapsed();
            assert!(!reopened.collapsed().get_untracked());
        });
    }
}
