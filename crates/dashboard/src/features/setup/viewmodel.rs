// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Setup ViewModel: two-step wizard state for initializing the organization and initial
//! administrator account on `/setup`.

use leptos::prelude::*;
use leptos::task::spawn_local;
use valerie_types::InitAdminRequest;

use super::model;
use crate::features::auth::viewmodel::AuthSession;
use crate::model::error::ApiError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupStep {
    Organization,
    Admin,
}

#[derive(Clone, Copy)]
pub struct SetupViewModel {
    step: RwSignal<SetupStep>,
    org_name: RwSignal<String>,
    org_slug: RwSignal<String>,
    admin_name: RwSignal<String>,
    admin_email: RwSignal<String>,
    password: RwSignal<String>,
    confirm_password: RwSignal<String>,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
}

impl SetupViewModel {
    pub fn new() -> Self {
        Self {
            step: RwSignal::new(SetupStep::Organization),
            org_name: RwSignal::new(String::new()),
            org_slug: RwSignal::new(String::new()),
            admin_name: RwSignal::new(String::new()),
            admin_email: RwSignal::new(String::new()),
            password: RwSignal::new(String::new()),
            confirm_password: RwSignal::new(String::new()),
            busy: RwSignal::new(false),
            error: RwSignal::new(None),
        }
    }

    pub fn step(&self) -> ReadSignal<SetupStep> {
        self.step.read_only()
    }

    pub fn org_name(&self) -> ReadSignal<String> {
        self.org_name.read_only()
    }

    pub fn set_org_name(&self, value: String) {
        self.org_name.set(value);
    }

    pub fn org_slug(&self) -> ReadSignal<String> {
        self.org_slug.read_only()
    }

    pub fn set_org_slug(&self, value: String) {
        self.org_slug.set(value);
    }

    pub fn slug_preview(&self) -> Signal<String> {
        let name = self.org_name;
        let slug = self.org_slug;
        Signal::derive(move || model::preview_org_slug(&name.get(), &slug.get()))
    }

    pub fn admin_name(&self) -> ReadSignal<String> {
        self.admin_name.read_only()
    }

    pub fn set_admin_name(&self, value: String) {
        self.admin_name.set(value);
    }

    pub fn admin_email(&self) -> ReadSignal<String> {
        self.admin_email.read_only()
    }

    pub fn set_admin_email(&self, value: String) {
        self.admin_email.set(value);
    }

    pub fn password(&self) -> ReadSignal<String> {
        self.password.read_only()
    }

    pub fn set_password(&self, value: String) {
        self.password.set(value);
    }

    pub fn confirm_password(&self) -> ReadSignal<String> {
        self.confirm_password.read_only()
    }

    pub fn set_confirm_password(&self, value: String) {
        self.confirm_password.set(value);
    }

    pub fn busy(&self) -> ReadSignal<bool> {
        self.busy.read_only()
    }

    pub fn error(&self) -> ReadSignal<Option<String>> {
        self.error.read_only()
    }

    pub fn continue_to_admin(&self) -> bool {
        if self.busy.get_untracked() {
            return false;
        }
        match model::validate_organization(
            &self.org_name.get_untracked(),
            &self.org_slug.get_untracked(),
        ) {
            Ok(_) => {
                self.error.set(None);
                self.step.set(SetupStep::Admin);
                true
            }
            Err(msg) => {
                self.error.set(Some(msg));
                false
            }
        }
    }

    pub fn back_to_organization(&self) {
        if self.busy.get_untracked() {
            return;
        }
        self.error.set(None);
        self.step.set(SetupStep::Organization);
    }

    pub fn begin_submit(&self) -> Option<InitAdminRequest> {
        if self.busy.get_untracked() {
            return None;
        }
        match model::validate_setup_request(
            &self.org_name.get_untracked(),
            &self.org_slug.get_untracked(),
            &self.admin_name.get_untracked(),
            &self.admin_email.get_untracked(),
            &self.password.get_untracked(),
            &self.confirm_password.get_untracked(),
        ) {
            Ok(req) => {
                self.busy.set(true);
                self.error.set(None);
                Some(req)
            }
            Err(msg) => {
                self.error.set(Some(msg));
                None
            }
        }
    }

    pub fn finish_submit_ok(&self) {
        if self.busy.is_disposed() {
            return;
        }
        self.password.set(String::new());
        self.confirm_password.set(String::new());
        self.error.set(None);
        self.busy.set(false);
    }

    pub fn finish_submit_err(&self, auth: AuthSession, err: ApiError) {
        if self.busy.is_disposed() {
            return;
        }
        if matches!(err, ApiError::Http { status: 409, .. }) {
            auth.mark_setup_complete();
        }
        self.error.set(Some(err.to_string()));
        self.busy.set(false);
    }

    pub fn submit(&self, auth: AuthSession, on_success: impl FnOnce() + 'static) {
        let Some(req) = self.begin_submit() else {
            return;
        };
        let vm = *self;
        spawn_local(async move {
            match model::submit_setup(&req).await {
                Ok(result) => {
                    auth.complete_sign_in(result);
                    vm.finish_submit_ok();
                    on_success();
                }
                Err(err) => vm.finish_submit_err(auth, err),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::auth::viewmodel::AuthState;

    #[test]
    fn wizard_validates_organization_then_admin_and_handles_conflict() {
        let owner = Owner::new();
        owner.with(|| {
            let auth = AuthSession::new_with_setup(AuthState::Unauthenticated, true);
            let vm = SetupViewModel::new();
            assert_eq!(vm.step().get_untracked(), SetupStep::Organization);

            // Empty org name blocks step 1.
            assert!(!vm.continue_to_admin());
            assert!(vm.error().get_untracked().is_some());
            assert_eq!(vm.step().get_untracked(), SetupStep::Organization);

            // Valid org name advances to step 2 and derives slug preview.
            vm.set_org_name("Acme Corp".into());
            assert_eq!(vm.slug_preview().get_untracked(), "acme-corp");
            assert!(vm.continue_to_admin());
            assert_eq!(vm.step().get_untracked(), SetupStep::Admin);
            assert_eq!(vm.error().get_untracked(), None);

            // Going back preserves org inputs.
            vm.back_to_organization();
            assert_eq!(vm.step().get_untracked(), SetupStep::Organization);
            assert_eq!(vm.org_name().get_untracked(), "Acme Corp");
            assert!(vm.continue_to_admin());

            // Admin validation + double-submit guard.
            assert!(vm.begin_submit().is_none());
            vm.set_admin_name("Primary Admin".into());
            vm.set_admin_email("admin@acme.com".into());
            vm.set_password("very long admin password".into());
            vm.set_confirm_password("very long admin password".into());

            let req = vm.begin_submit().unwrap();
            assert_eq!(req.organization_name, "Acme Corp");
            assert_eq!(req.organization_slug, None);
            assert_eq!(req.email, "admin@acme.com");
            assert!(vm.busy().get_untracked());
            assert!(vm.begin_submit().is_none(), "double submit blocked");

            // 409 Conflict marks setup complete in AuthSession.
            vm.finish_submit_err(
                auth,
                ApiError::Http {
                    status: 409,
                    message: "initial admin setup is already complete".into(),
                },
            );
            assert!(!vm.busy().get_untracked());
            assert!(!auth.needs_setup().get_untracked());
        });
    }
}
