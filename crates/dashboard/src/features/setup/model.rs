// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Setup Model: first-run organization & administrator initialization API and pure validation.

use valerie_types::{
    AuthSetupStatus, DashboardLoginResponse, InitAdminRequest, slugify_organization,
};

use crate::features::auth::model::{AuthResult, parse_csrf_profile};
use crate::model::error::ApiError;
use crate::model::http;

pub const MIN_PASSWORD_LEN: usize = 12;
pub const MAX_ORG_NAME_LEN: usize = 100;
pub const MAX_ORG_SLUG_LEN: usize = 64;

/// Computes the effective slug shown in the UI: explicit slug if provided, otherwise derived from
/// `org_name` (falling back to `"default"` if the name has no ASCII alphanumerics).
pub fn preview_org_slug(org_name: &str, explicit_slug: &str) -> String {
    let trimmed = explicit_slug.trim();
    if !trimmed.is_empty() {
        return trimmed.to_ascii_lowercase();
    }
    let derived = slugify_organization(org_name);
    if derived.is_empty() {
        if org_name.trim().is_empty() {
            String::new()
        } else {
            "default".to_owned()
        }
    } else {
        derived
    }
}

/// Validates organization name and optional slug, returning `(normalized_name, optional_slug)`.
pub fn validate_organization(
    org_name: &str,
    org_slug: &str,
) -> Result<(String, Option<String>), String> {
    let name = org_name.trim().to_owned();
    if name.is_empty() {
        return Err("Enter an organization name.".to_owned());
    }
    if name.chars().count() > MAX_ORG_NAME_LEN {
        return Err(format!(
            "Organization name must be at most {MAX_ORG_NAME_LEN} characters."
        ));
    }
    let raw_slug = org_slug.trim().to_ascii_lowercase();
    if raw_slug.is_empty() {
        return Ok((name, None));
    }
    let valid = raw_slug.len() <= MAX_ORG_SLUG_LEN
        && !raw_slug.starts_with('-')
        && !raw_slug.ends_with('-')
        && !raw_slug.contains("--")
        && raw_slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !valid {
        return Err(
            "Organization slug must use lowercase letters, numbers, and single hyphens (1-64 chars)."
                .to_owned(),
        );
    }
    Ok((name, Some(raw_slug)))
}

/// Validates the full setup form and builds an [`InitAdminRequest`].
pub fn validate_setup_request(
    org_name: &str,
    org_slug: &str,
    admin_name: &str,
    email: &str,
    password: &str,
    confirm: &str,
) -> Result<InitAdminRequest, String> {
    let (organization_name, organization_slug) = validate_organization(org_name, org_slug)?;
    let name = admin_name.trim().to_owned();
    let email = email.trim().to_owned();
    if name.is_empty() || email.is_empty() {
        return Err("Enter both administrator name and email.".to_owned());
    }
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!(
            "Password must be at least {MIN_PASSWORD_LEN} characters."
        ));
    }
    if password != confirm {
        return Err("Passwords do not match.".to_owned());
    }
    Ok(InitAdminRequest {
        organization_name,
        organization_slug,
        email,
        name,
        password: password.to_owned(),
    })
}

pub async fn fetch_setup_status() -> Result<AuthSetupStatus, ApiError> {
    http::get_json_public("/api/auth/setup").await
}

pub async fn submit_setup(req: &InitAdminRequest) -> Result<AuthResult, ApiError> {
    let resp =
        http::post_json_public_with_csrf::<_, DashboardLoginResponse>("/api/auth/setup", req)
            .await?;
    let (csrf_raw, profile) = parse_csrf_profile(resp.csrf_token.as_deref(), resp.body.profile);
    Ok(AuthResult {
        token: resp.body.token,
        csrf_raw,
        profile,
        organization: resp.body.organization,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_and_validates_organization_fields() {
        assert_eq!(preview_org_slug("Acme Corp", ""), "acme-corp");
        assert_eq!(
            preview_org_slug("Acme Corp", " Custom-Slug "),
            "custom-slug"
        );
        assert_eq!(preview_org_slug("", ""), "");
        assert_eq!(preview_org_slug("🚀", ""), "default");

        assert!(validate_organization("   ", "").is_err());
        assert!(validate_organization("Acme", "-bad").is_err());
        assert!(validate_organization("Acme", "bad--slug").is_err());
        assert!(validate_organization("Acme", "bad_slug").is_err());

        let (name, slug) = validate_organization("  Acme Corp  ", "").unwrap();
        assert_eq!(name, "Acme Corp");
        assert_eq!(slug, None);

        let (name, slug) = validate_organization("Acme", " ACME-HQ ").unwrap();
        assert_eq!(name, "Acme");
        assert_eq!(slug.as_deref(), Some("acme-hq"));
    }

    #[test]
    fn validates_full_setup_request() {
        assert!(
            validate_setup_request(
                "Acme",
                "",
                "",
                "a@x.com",
                "very long password",
                "very long password"
            )
            .is_err()
        );
        assert!(validate_setup_request("Acme", "", "Admin", "a@x.com", "short", "short").is_err());
        assert!(
            validate_setup_request(
                "Acme",
                "",
                "Admin",
                "a@x.com",
                "very long password",
                "different password!"
            )
            .is_err()
        );
        let req = validate_setup_request(
            " Acme Corp ",
            " acme ",
            " Primary Admin ",
            " admin@acme.com ",
            "very long password",
            "very long password",
        )
        .unwrap();
        assert_eq!(req.organization_name, "Acme Corp");
        assert_eq!(req.organization_slug.as_deref(), Some("acme"));
        assert_eq!(req.name, "Primary Admin");
        assert_eq!(req.email, "admin@acme.com");
    }
}
