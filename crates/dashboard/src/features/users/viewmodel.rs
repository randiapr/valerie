// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Users ViewModel: account listing, filtering, summary counts, and add/edit/password-reset/token
//! management flows with stale-response and double-submit guards.

use leptos::prelude::*;
use leptos::task::spawn_local;
use valerie_types::{
    CreateUserRequest, ResetUserPasswordRequest, RevokeTokensResponse, Role, SdlcRole,
    UpdateUserRequest, UserSummary,
};

use super::model;
use crate::features::auth::viewmodel::AuthSession;
use crate::model::RequestGate;
use crate::model::error::ApiError;
use crate::model::time::now_millis;
use crate::ui::format::age_from;

/// Display-ready projection of one [`UserSummary`] row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRowItem {
    pub email: String,
    pub name: String,
    pub role: Role,
    pub sdlc_role: SdlcRole,
    pub disabled: bool,
    pub created_label: String,
    pub is_self: bool,
}

impl UserRowItem {
    pub fn from_summary(user: &UserSummary, current_email: Option<&str>, now_ms: i64) -> Self {
        Self {
            email: user.email.clone(),
            name: user.name.clone(),
            role: user.role,
            sdlc_role: user.sdlc_role,
            disabled: user.disabled,
            created_label: age_from(user.created_at, now_ms),
            is_self: current_email.is_some_and(|e| e.eq_ignore_ascii_case(&user.email)),
        }
    }
}

/// Summary counts displayed in the users stats header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsersStats {
    pub total: usize,
    pub active: usize,
    pub disabled: usize,
    pub admins: usize,
}

impl UsersStats {
    pub fn from_users(users: &[UserSummary]) -> Self {
        let total = users.len();
        let disabled = users.iter().filter(|u| u.disabled).count();
        let active = total.saturating_sub(disabled);
        let admins = users
            .iter()
            .filter(|u| !u.disabled && u.role == Role::Admin)
            .count();
        Self {
            total,
            active,
            disabled,
            admins,
        }
    }
}

/// Active modal dialog on the Users page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsersModal {
    Add,
    Edit { email: String, is_self: bool },
    ResetPassword { email: String, name: String },
}

#[derive(Clone, Copy)]
pub struct UsersViewModel {
    users: RwSignal<Vec<UserSummary>>,
    query: RwSignal<String>,
    loaded: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    notice: RwSignal<Option<String>>,
    busy_email: RwSignal<Option<String>>,
    modal: RwSignal<Option<UsersModal>>,
    form_email: RwSignal<String>,
    form_name: RwSignal<String>,
    form_role: RwSignal<Role>,
    form_sdlc_role: RwSignal<SdlcRole>,
    form_password: RwSignal<String>,
    form_confirm_password: RwSignal<String>,
    form_busy: RwSignal<bool>,
    form_error: RwSignal<Option<String>>,
    gate: StoredValue<RequestGate>,
    auth: AuthSession,
}

impl UsersViewModel {
    pub fn new(auth: AuthSession) -> Self {
        let vm = Self::create_signals(auth);

        Effect::new(move |_| {
            let _ = auth.revision().get();
            vm.refresh();
        });

        vm
    }

    #[cfg(test)]
    pub fn new_detached(auth: AuthSession) -> Self {
        Self::create_signals(auth)
    }

    fn create_signals(auth: AuthSession) -> Self {
        Self {
            users: RwSignal::new(Vec::new()),
            query: RwSignal::new(String::new()),
            loaded: RwSignal::new(false),
            error: RwSignal::new(None),
            notice: RwSignal::new(None),
            busy_email: RwSignal::new(None),
            modal: RwSignal::new(None),
            form_email: RwSignal::new(String::new()),
            form_name: RwSignal::new(String::new()),
            form_role: RwSignal::new(Role::Member),
            form_sdlc_role: RwSignal::new(SdlcRole::Developer),
            form_password: RwSignal::new(String::new()),
            form_confirm_password: RwSignal::new(String::new()),
            form_busy: RwSignal::new(false),
            form_error: RwSignal::new(None),
            gate: StoredValue::new(RequestGate::default()),
            auth,
        }
    }

    pub fn query(&self) -> ReadSignal<String> {
        self.query.read_only()
    }

    pub fn set_query(&self, value: String) {
        self.query.set(value);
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

    pub fn busy_email(&self) -> ReadSignal<Option<String>> {
        self.busy_email.read_only()
    }

    pub fn modal(&self) -> ReadSignal<Option<UsersModal>> {
        self.modal.read_only()
    }

    pub fn form_email(&self) -> ReadSignal<String> {
        self.form_email.read_only()
    }

    pub fn set_form_email(&self, value: String) {
        self.form_email.set(value);
    }

    pub fn form_name(&self) -> ReadSignal<String> {
        self.form_name.read_only()
    }

    pub fn set_form_name(&self, value: String) {
        self.form_name.set(value);
    }

    pub fn form_role(&self) -> ReadSignal<Role> {
        self.form_role.read_only()
    }

    pub fn set_form_role(&self, role: Role) {
        self.form_role.set(role);
    }

    pub fn form_sdlc_role(&self) -> ReadSignal<SdlcRole> {
        self.form_sdlc_role.read_only()
    }

    pub fn set_form_sdlc_role(&self, role: SdlcRole) {
        self.form_sdlc_role.set(role);
    }

    pub fn form_password(&self) -> ReadSignal<String> {
        self.form_password.read_only()
    }

    pub fn set_form_password(&self, value: String) {
        self.form_password.set(value);
    }

    pub fn form_confirm_password(&self) -> ReadSignal<String> {
        self.form_confirm_password.read_only()
    }

    pub fn set_form_confirm_password(&self, value: String) {
        self.form_confirm_password.set(value);
    }

    pub fn form_busy(&self) -> ReadSignal<bool> {
        self.form_busy.read_only()
    }

    pub fn form_error(&self) -> ReadSignal<Option<String>> {
        self.form_error.read_only()
    }

    pub fn stats(&self) -> Signal<UsersStats> {
        let users = self.users;
        Signal::derive(move || users.with(|list| UsersStats::from_users(list)))
    }

    pub fn rows(&self) -> Signal<Vec<UserRowItem>> {
        let users = self.users;
        let query = self.query;
        let auth = self.auth;
        Signal::derive(move || {
            let now_ms = now_millis();
            let q = query.get().trim().to_ascii_lowercase();
            let current_email = auth.profile().and_then(|p| p.email);
            users.with(|list| {
                list.iter()
                    .filter(|u| {
                        q.is_empty()
                            || u.email.to_ascii_lowercase().contains(&q)
                            || u.name.to_ascii_lowercase().contains(&q)
                            || u.role.as_str().contains(&q)
                            || u.sdlc_role.as_str().contains(&q)
                    })
                    .map(|u| UserRowItem::from_summary(u, current_email.as_deref(), now_ms))
                    .collect()
            })
        })
    }

    pub fn is_empty(&self) -> Signal<bool> {
        let loaded = self.loaded;
        let rows = self.rows();
        Signal::derive(move || loaded.get() && rows.with(Vec::is_empty))
    }

    pub fn has_any_users(&self) -> Signal<bool> {
        let users = self.users;
        Signal::derive(move || users.with(|list| !list.is_empty()))
    }

    pub fn begin_request(&self) -> u64 {
        self.gate.with_value(RequestGate::next)
    }

    pub fn apply_fetch_result(&self, ticket: u64, result: Result<Vec<UserSummary>, ApiError>) {
        if self.users.is_disposed() || !self.gate.with_value(|g| g.is_latest(ticket)) {
            return;
        }
        match result {
            Ok(list) => {
                self.users.set(list);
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
            let res = model::list_users().await;
            vm.apply_fetch_result(ticket, res);
        });
    }

    fn clear_form_fields(&self) {
        self.form_email.set(String::new());
        self.form_name.set(String::new());
        self.form_role.set(Role::Member);
        self.form_sdlc_role.set(SdlcRole::Developer);
        self.form_password.set(String::new());
        self.form_confirm_password.set(String::new());
        self.form_error.set(None);
        self.form_busy.set(false);
    }

    pub fn open_add_modal(&self) {
        self.clear_form_fields();
        self.modal.set(Some(UsersModal::Add));
    }

    pub fn open_edit_modal(&self, item: &UserRowItem) {
        self.clear_form_fields();
        self.form_email.set(item.email.clone());
        self.form_name.set(item.name.clone());
        self.form_role.set(item.role);
        self.form_sdlc_role.set(item.sdlc_role);
        self.modal.set(Some(UsersModal::Edit {
            email: item.email.clone(),
            is_self: item.is_self,
        }));
    }

    pub fn open_reset_password_modal(&self, item: &UserRowItem) {
        self.clear_form_fields();
        self.modal.set(Some(UsersModal::ResetPassword {
            email: item.email.clone(),
            name: item.name.clone(),
        }));
    }

    pub fn close_modal(&self) {
        if self.form_busy.get_untracked() {
            return;
        }
        self.modal.set(None);
        self.clear_form_fields();
    }

    pub fn begin_add_user(&self) -> Option<CreateUserRequest> {
        if self.form_busy.get_untracked() {
            return None;
        }
        match model::validate_create_user(
            &self.form_email.get_untracked(),
            &self.form_name.get_untracked(),
            &self.form_password.get_untracked(),
            &self.form_confirm_password.get_untracked(),
            self.form_role.get_untracked(),
            self.form_sdlc_role.get_untracked(),
        ) {
            Ok(req) => {
                self.form_busy.set(true);
                self.form_error.set(None);
                Some(req)
            }
            Err(msg) => {
                self.form_error.set(Some(msg));
                None
            }
        }
    }

    pub fn finish_add_user(&self, result: Result<UserSummary, ApiError>) {
        if self.form_busy.is_disposed() {
            return;
        }
        self.form_busy.set(false);
        match result {
            Ok(created) => {
                let email = created.email.clone();
                self.upsert_user(created);
                self.modal.set(None);
                self.clear_form_fields();
                self.error.set(None);
                self.notice.set(Some(format!("Created account {email}.")));
            }
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                    return;
                }
                self.form_error.set(Some(err.to_string()));
            }
        }
    }

    pub fn submit_add_user(&self) {
        let Some(req) = self.begin_add_user() else {
            return;
        };
        let vm = *self;
        spawn_local(async move {
            let res = model::create_user(&req).await;
            vm.finish_add_user(res);
        });
    }

    pub fn begin_edit_user(&self) -> Option<(String, UpdateUserRequest)> {
        if self.form_busy.get_untracked() {
            return None;
        }
        let Some(UsersModal::Edit { email, is_self }) = self.modal.get_untracked() else {
            return None;
        };
        let name = self.form_name.get_untracked().trim().to_owned();
        if name.is_empty() {
            self.form_error
                .set(Some("Enter a display name.".to_owned()));
            return None;
        }
        let role = (!is_self).then(|| self.form_role.get_untracked());
        let sdlc_role = Some(self.form_sdlc_role.get_untracked());
        self.form_busy.set(true);
        self.form_error.set(None);
        Some((
            email,
            UpdateUserRequest {
                name: Some(name),
                role,
                sdlc_role,
                disabled: None,
            },
        ))
    }

    pub fn finish_edit_user(&self, result: Result<(UserSummary, Option<String>), ApiError>) {
        if self.form_busy.is_disposed() {
            return;
        }
        self.form_busy.set(false);
        match result {
            Ok((updated, csrf)) => {
                if let Some(raw) = csrf {
                    self.auth.update_profile_csrf(&raw);
                }
                let email = updated.email.clone();
                self.upsert_user(updated);
                self.modal.set(None);
                self.clear_form_fields();
                self.error.set(None);
                self.notice.set(Some(format!("Updated {email}.")));
            }
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                    return;
                }
                self.form_error.set(Some(err.to_string()));
            }
        }
    }

    pub fn submit_edit_user(&self) {
        let Some((email, req)) = self.begin_edit_user() else {
            return;
        };
        let vm = *self;
        spawn_local(async move {
            let res = model::update_user(&email, &req).await;
            vm.finish_edit_user(res);
        });
    }

    pub fn begin_reset_password(&self) -> Option<(String, ResetUserPasswordRequest)> {
        if self.form_busy.get_untracked() {
            return None;
        }
        let Some(UsersModal::ResetPassword { email, .. }) = self.modal.get_untracked() else {
            return None;
        };
        match model::validate_password_reset(
            &self.form_password.get_untracked(),
            &self.form_confirm_password.get_untracked(),
        ) {
            Ok(req) => {
                self.form_busy.set(true);
                self.form_error.set(None);
                Some((email, req))
            }
            Err(msg) => {
                self.form_error.set(Some(msg));
                None
            }
        }
    }

    pub fn finish_reset_password(&self, email: &str, result: Result<(), ApiError>) {
        if self.form_busy.is_disposed() {
            return;
        }
        self.form_busy.set(false);
        match result {
            Ok(()) => {
                self.modal.set(None);
                self.clear_form_fields();
                self.error.set(None);
                self.notice.set(Some(format!(
                    "Password reset and active tokens revoked for {email}."
                )));
            }
            Err(err) => {
                if err.is_unauthorized() {
                    self.auth.handle_unauthorized();
                    return;
                }
                self.form_error.set(Some(err.to_string()));
            }
        }
    }

    pub fn submit_reset_password(&self) {
        let Some((email, req)) = self.begin_reset_password() else {
            return;
        };
        let vm = *self;
        spawn_local(async move {
            let res = model::reset_password(&email, &req).await;
            vm.finish_reset_password(&email, res);
        });
    }

    pub fn toggle_disabled(&self, email: String, currently_disabled: bool) {
        if self.busy_email.get_untracked().is_some() {
            return;
        }
        self.busy_email.set(Some(email.clone()));
        self.error.set(None);
        let vm = *self;
        let next_disabled = !currently_disabled;
        spawn_local(async move {
            let req = UpdateUserRequest {
                disabled: Some(next_disabled),
                ..Default::default()
            };
            let res = model::update_user(&email, &req).await;
            vm.finish_toggle_disabled(res);
        });
    }

    pub fn finish_toggle_disabled(&self, result: Result<(UserSummary, Option<String>), ApiError>) {
        if self.busy_email.is_disposed() {
            return;
        }
        self.busy_email.set(None);
        match result {
            Ok((updated, csrf)) => {
                if let Some(raw) = csrf {
                    self.auth.update_profile_csrf(&raw);
                }
                let action = if updated.disabled {
                    "Disabled"
                } else {
                    "Enabled"
                };
                let email = updated.email.clone();
                self.upsert_user(updated);
                self.error.set(None);
                self.notice.set(Some(format!("{action} {email}.")));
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

    pub fn revoke_tokens(&self, email: String) {
        if self.busy_email.get_untracked().is_some() {
            return;
        }
        self.busy_email.set(Some(email.clone()));
        self.error.set(None);
        let vm = *self;
        spawn_local(async move {
            let res = model::revoke_tokens(&email).await;
            vm.finish_revoke_tokens(&email, res);
        });
    }

    pub fn finish_revoke_tokens(
        &self,
        email: &str,
        result: Result<RevokeTokensResponse, ApiError>,
    ) {
        if self.busy_email.is_disposed() {
            return;
        }
        self.busy_email.set(None);
        match result {
            Ok(resp) => {
                let noun = if resp.revoked == 1 { "token" } else { "tokens" };
                self.error.set(None);
                self.notice.set(Some(format!(
                    "Revoked {} {noun} for {email}.",
                    resp.revoked
                )));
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

    fn upsert_user(&self, user: UserSummary) {
        self.users.update(|list| {
            if let Some(slot) = list.iter_mut().find(|u| u.email == user.email) {
                *slot = user;
            } else {
                list.push(user);
                list.sort_by(|a, b| a.email.cmp(&b.email));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use jiff::{civil::datetime, tz::Offset};
    use valerie_types::UserProfile;

    use super::*;
    use crate::features::auth::viewmodel::AuthState;

    fn admin_session(email: Option<&str>) -> AuthSession {
        AuthSession::new_with_state(AuthState::Authenticated {
            profile: UserProfile::for_role(
                email.map(str::to_owned),
                Some("Admin".into()),
                Role::Admin,
            ),
        })
    }

    fn sample_user(email: &str, name: &str, role: Role, disabled: bool) -> UserSummary {
        let ts = Offset::UTC
            .to_timestamp(datetime(2026, 12, 1, 10, 0, 0, 0))
            .unwrap();
        UserSummary {
            email: email.into(),
            name: name.into(),
            role,
            sdlc_role: SdlcRole::Developer,
            disabled,
            created_at: ts,
        }
    }

    #[test]
    fn computes_stats_filters_rows_and_marks_self() {
        let owner = Owner::new();
        owner.with(|| {
            let vm = UsersViewModel::new_detached(admin_session(Some("admin@example.com")));
            let t1 = vm.begin_request();
            let t2 = vm.begin_request();

            let users = vec![
                sample_user("admin@example.com", "Admin User", Role::Admin, false),
                sample_user("bob@example.com", "Bob Lead", Role::Lead, false),
                sample_user("carol@example.com", "Carol", Role::Member, true),
            ];
            vm.apply_fetch_result(t2, Ok(users));
            // Stale error ignored.
            vm.apply_fetch_result(t1, Err(ApiError::Network("stale".into())));
            assert_eq!(vm.error().get_untracked(), None);

            let stats = vm.stats().get_untracked();
            assert_eq!(
                stats,
                UsersStats {
                    total: 3,
                    active: 2,
                    disabled: 1,
                    admins: 1,
                }
            );

            let rows = vm.rows().get_untracked();
            assert_eq!(rows.len(), 3);
            assert!(rows[0].is_self);
            assert!(!rows[1].is_self);

            vm.set_query("lead".into());
            let filtered = vm.rows().get_untracked();
            assert_eq!(filtered.len(), 1);
            assert_eq!(filtered[0].email, "bob@example.com");

            vm.set_query("nonexistent".into());
            assert!(vm.is_empty().get_untracked());
            assert!(vm.has_any_users().get_untracked());
        });
    }

    #[test]
    fn add_edit_and_reset_password_modals_validate_and_update_list() {
        let owner = Owner::new();
        owner.with(|| {
            let vm = UsersViewModel::new_detached(admin_session(Some("admin@example.com")));
            let ticket = vm.begin_request();
            vm.apply_fetch_result(
                ticket,
                Ok(vec![sample_user(
                    "admin@example.com",
                    "Admin",
                    Role::Admin,
                    false,
                )]),
            );

            // Add user modal validation + double-submit guard.
            vm.open_add_modal();
            assert_eq!(vm.modal().get_untracked(), Some(UsersModal::Add));
            assert!(vm.begin_add_user().is_none());
            assert!(vm.form_error().get_untracked().is_some());

            vm.set_form_name("Bob".into());
            vm.set_form_email("bob@example.com".into());
            vm.set_form_role(Role::Head);
            vm.set_form_sdlc_role(SdlcRole::Security);
            vm.set_form_password("very long password!".into());
            vm.set_form_confirm_password("very long password!".into());
            let req = vm.begin_add_user().unwrap();
            assert_eq!(req.role, Role::Head);
            assert_eq!(req.sdlc_role, SdlcRole::Security);
            assert!(vm.begin_add_user().is_none(), "double submit rejected");

            vm.finish_add_user(Ok(sample_user("bob@example.com", "Bob", Role::Head, false)));
            assert_eq!(vm.modal().get_untracked(), None);
            assert_eq!(vm.rows().get_untracked().len(), 2);
            assert!(
                vm.notice()
                    .get_untracked()
                    .unwrap()
                    .contains("bob@example.com")
            );

            // Edit self locks role out of payload; editing another includes role.
            let rows = vm.rows().get_untracked();
            vm.open_edit_modal(&rows[0]);
            vm.set_form_name("Primary Admin".into());
            let (email, edit_req) = vm.begin_edit_user().unwrap();
            assert_eq!(email, "admin@example.com");
            assert_eq!(edit_req.name.as_deref(), Some("Primary Admin"));
            assert_eq!(edit_req.role, None);

            let new_profile = UserProfile::for_role(
                Some("admin@example.com".into()),
                Some("Primary Admin".into()),
                Role::Admin,
            );
            vm.finish_edit_user(Ok((
                sample_user("admin@example.com", "Primary Admin", Role::Admin, false),
                Some(new_profile.to_header_json()),
            )));
            assert_eq!(vm.modal().get_untracked(), None);

            // Reset password modal.
            vm.open_reset_password_modal(&rows[1]);
            vm.set_form_password("another very long password".into());
            vm.set_form_confirm_password("another very long password".into());
            let (email, pw_req) = vm.begin_reset_password().unwrap();
            assert_eq!(email, "bob@example.com");
            assert_eq!(pw_req.password, "another very long password");
            vm.finish_reset_password(&email, Ok(()));
            assert_eq!(vm.modal().get_untracked(), None);

            // Revoke tokens notice formatting.
            vm.finish_revoke_tokens("bob@example.com", Ok(RevokeTokensResponse { revoked: 1 }));
            assert_eq!(
                vm.notice().get_untracked().as_deref(),
                Some("Revoked 1 token for bob@example.com.")
            );
        });
    }
}
