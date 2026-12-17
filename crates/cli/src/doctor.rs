// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Structured CLI and backend diagnostics (`valerie doctor`, `setup> /doctor`, and in-session
//! `/doctor`). Runs both local environment checks and per-phase-timed remote backend probes,
//! including both Anthropic and Google Gemini upstream health and the user's governed SDLC role
//! model contract.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde::Serialize;
use valerie_types::SdlcRole;

use crate::client::Client;
use crate::config::FileConfig;
use crate::login::Credentials;
use crate::redact;
use crate::trust::TrustStore;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const EXPIRY_WARN_DAYS: i64 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagItem {
    pub severity: Severity,
    pub category: String,
    pub message: String,
}

impl DiagItem {
    pub fn ok(category: &str, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Ok,
            category: category.to_owned(),
            message: message.into(),
        }
    }

    pub fn warn(category: &str, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warn,
            category: category.to_owned(),
            message: message.into(),
        }
    }

    pub fn error(category: &str, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            category: category.to_owned(),
            message: redact::scrub_secrets(&message.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagReport {
    pub ok: bool,
    pub items: Vec<DiagItem>,
}

impl DiagReport {
    pub fn from_items(items: Vec<DiagItem>) -> Self {
        let ok = items.iter().all(|i| i.severity != Severity::Error);
        Self { ok, items }
    }

    pub fn print_plain(&self) {
        for item in &self.items {
            let icon = match item.severity {
                Severity::Ok => "✓",
                Severity::Warn => "!",
                Severity::Error => "✗",
            };
            println!("{icon} {}: {}", item.category, item.message);
        }
    }
}

/// Runs local checks and (unless `local_only`) timed remote checks against `client`.
pub async fn run(
    client: &Client,
    config_dir: Option<&Path>,
    cwd: Option<&Path>,
    local_only: bool,
) -> DiagReport {
    let mut items = Vec::new();
    check_local(&mut items, client.base(), config_dir, cwd);
    if !local_only {
        check_remote(&mut items, client).await;
    }
    DiagReport::from_items(items)
}

fn check_local(
    items: &mut Vec<DiagItem>,
    backend_base: &str,
    config_dir: Option<&Path>,
    cwd: Option<&Path>,
) {
    match config_dir {
        None => items.push(DiagItem::warn(
            "config",
            "HOME / XDG_CONFIG_HOME is unset; settings, sign-in, and trust are not persisted",
        )),
        Some(dir) => {
            match FileConfig::check(dir) {
                Ok(Some(cfg)) => {
                    items.push(DiagItem::ok(
                        "config",
                        format!("{} is valid TOML", dir.join("config.toml").display()),
                    ));
                    if let Some(legacy_model) = cfg.model {
                        items.push(DiagItem::warn(
                            "config",
                            format!(
                                "legacy `model = {legacy_model:?}` in config.toml is ignored; \
                                 models are governed by the dashboard per Core SDLC Role"
                            ),
                        ));
                    }
                }
                Ok(None) => items.push(DiagItem::ok(
                    "config",
                    format!(
                        "using defaults ({} not present)",
                        dir.join("config.toml").display()
                    ),
                )),
                Err(e) => items.push(DiagItem::error("config", e)),
            }

            let creds = Credentials::new(dir);
            if creds.path().exists() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = std::fs::metadata(creds.path()) {
                        let mode = meta.permissions().mode() & 0o777;
                        if mode & 0o077 != 0 {
                            items.push(DiagItem::warn(
                                "credentials",
                                format!(
                                    "{} has permissions {:04o}; expected 0600",
                                    creds.path().display(),
                                    mode
                                ),
                            ));
                        }
                    }
                }
                if let Some(cred) = creds.inspect(backend_base) {
                    let now = Timestamp::now();
                    if cred.expires_at <= now {
                        items.push(DiagItem::warn(
                            "credentials",
                            format!(
                                "stored sign-in for {} expired on {}; run `valerie login`",
                                cred.email,
                                cred.expires_at.strftime("%Y-%m-%d")
                            ),
                        ));
                    } else {
                        let secs_left = cred.expires_at.as_second() - now.as_second();
                        let days_left = secs_left / 86_400;
                        if days_left <= EXPIRY_WARN_DAYS {
                            items.push(DiagItem::warn(
                                "credentials",
                                format!(
                                    "stored sign-in for {} expires in {} day(s) ({})",
                                    cred.email,
                                    days_left.max(0),
                                    cred.expires_at.strftime("%Y-%m-%d")
                                ),
                            ));
                        } else {
                            items.push(DiagItem::ok(
                                "credentials",
                                format!(
                                    "stored sign-in for {} valid until {}",
                                    cred.email,
                                    cred.expires_at.strftime("%Y-%m-%d")
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }

    let git_ok = Command::new("git")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if git_ok {
        items.push(DiagItem::ok(
            "git",
            "available (shared project memory enabled for git repos)",
        ));
    } else {
        items.push(DiagItem::warn(
            "git",
            "not found on PATH (sessions fall back to private per-folder memory)",
        ));
    }

    if let (Some(dir), Some(cfg_dir)) = (cwd, config_dir)
        && let Ok(canon) = dir.canonicalize()
    {
        let trusted = TrustStore::load(cfg_dir.join("trusted.json")).is_trusted(&canon);
        if trusted {
            items.push(DiagItem::ok(
                "workspace",
                format!("{} is trusted", canon.display()),
            ));
        } else {
            items.push(DiagItem::warn(
                "workspace",
                format!(
                    "{} is not yet trusted (will prompt on start)",
                    canon.display()
                ),
            ));
        }
    }
}

async fn check_remote(items: &mut Vec<DiagItem>, client: &Client) {
    let started = Instant::now();
    match tokio::time::timeout(PROBE_TIMEOUT, client.health()).await {
        Ok(Ok(())) => items.push(DiagItem::ok(
            "backend",
            format!(
                "{} reachable ({} ms)",
                client.base(),
                started.elapsed().as_millis()
            ),
        )),
        Ok(Err(e)) => {
            items.push(DiagItem::error("backend", format!("{e:#}")));
            return;
        }
        Err(_) => {
            items.push(DiagItem::error(
                "backend",
                format!(
                    "{} timed out after {}s",
                    client.base(),
                    PROBE_TIMEOUT.as_secs()
                ),
            ));
            return;
        }
    }

    let mut active_sdlc_role = SdlcRole::Developer;
    match tokio::time::timeout(PROBE_TIMEOUT, client.me()).await {
        Ok(Ok(Some(me))) => {
            active_sdlc_role = me.sdlc_role;
            let detail = match (me.email, me.admin) {
                (Some(email), _) => format!(
                    "signed in as {email} (rbac: {}, sdlc role: {})",
                    me.role, me.sdlc_role
                ),
                (None, true) => format!("admin token (sdlc role: {})", me.sdlc_role),
                (None, false) => {
                    format!(
                        "auth is off on this backend (dev mode, sdlc role: {})",
                        me.sdlc_role
                    )
                }
            };
            items.push(DiagItem::ok("sign-in", detail));
        }
        Ok(Ok(None)) => items.push(DiagItem::error(
            "sign-in",
            "not signed in: run `valerie login`",
        )),
        Ok(Err(e)) => items.push(DiagItem::error("sign-in", format!("{e:#}"))),
        Err(_) => items.push(DiagItem::error(
            "sign-in",
            format!("timed out after {}s", PROBE_TIMEOUT.as_secs()),
        )),
    }

    match tokio::time::timeout(PROBE_TIMEOUT, client.llm_status()).await {
        Ok(Ok(s)) => {
            let governed = s.role_models.model_for(active_sdlc_role);
            items.push(DiagItem::ok(
                "governance",
                format!(
                    "SDLC role `{active_sdlc_role}` -> governed model `{governed}` (dashboard-managed)"
                ),
            ));
            if s.configured {
                items.push(DiagItem::ok(
                    "model gateway",
                    format!(
                        "keys configured for {} (compression: {})",
                        s.providers.join(", "),
                        if s.compressed { "on" } else { "off" }
                    ),
                ));
            } else {
                items.push(DiagItem::error(
                    "model gateway",
                    "no provider key configured (configure Anthropic or Google Gemini in the dashboard LLM Provider menu)",
                ));
            }
            let has_anthropic = s.providers.iter().any(|p| p == "anthropic");
            let has_google = s.providers.iter().any(|p| p == "google");

            if !s.upstream.is_empty() {
                if s.upstream_ok {
                    items.push(DiagItem::ok(
                        "anthropic upstream",
                        format!("{} reachable", s.upstream),
                    ));
                } else if has_anthropic {
                    items.push(DiagItem::error(
                        "anthropic upstream",
                        format!("{} unreachable from the backend", s.upstream),
                    ));
                } else {
                    items.push(DiagItem::warn(
                        "anthropic upstream",
                        format!("{} unreachable (no Anthropic key configured)", s.upstream),
                    ));
                }
            }

            if !s.google_upstream.is_empty() {
                if s.google_upstream_ok {
                    items.push(DiagItem::ok(
                        "google upstream",
                        format!("{} reachable", s.google_upstream),
                    ));
                } else if has_google {
                    items.push(DiagItem::error(
                        "google upstream",
                        format!("{} unreachable from the backend", s.google_upstream),
                    ));
                } else {
                    items.push(DiagItem::warn(
                        "google upstream",
                        format!(
                            "{} unreachable (no Google key configured)",
                            s.google_upstream
                        ),
                    ));
                }
            }
        }
        Ok(Err(e)) => items.push(DiagItem::error("model gateway", format!("{e:#}"))),
        Err(_) => items.push(DiagItem::error(
            "model gateway",
            format!("timed out after {}s", PROBE_TIMEOUT.as_secs()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use axum::Json;
    use axum::routing::get;
    use valerie_types::{LlmStatus, Me, Role, SdlcRole, SdlcRoleModels};

    use super::*;

    #[tokio::test]
    async fn doctor_checks_local_governed_model_and_both_upstreams() {
        let mut role_models = SdlcRoleModels::default();
        role_models.set_for(SdlcRole::Security, "gemini-3.5-flash-lite".into());

        let app = axum::Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .route(
                "/api/me",
                get(|| async {
                    Json(Me {
                        email: Some("sec@example.com".into()),
                        name: Some("Sec".into()),
                        admin: false,
                        role: Role::Member,
                        sdlc_role: SdlcRole::Security,
                        permissions: Role::Member.permissions(),
                        organization: None,
                    })
                }),
            )
            .route(
                "/api/llm/status",
                get(move || {
                    let role_models = role_models.clone();
                    async move {
                        Json(LlmStatus {
                            configured: true,
                            providers: vec!["anthropic".into(), "google".into()],
                            upstream: "https://api.anthropic.com".into(),
                            upstream_ok: true,
                            google_upstream: "https://generativelanguage.googleapis.com".into(),
                            google_upstream_ok: false,
                            compressed: true,
                            role_models,
                        })
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "model = \"claude-opus-5-5\"\n",
        )
        .unwrap();

        let client = Client::new(&base, Some("vlr_test".into())).unwrap();
        let report = run(&client, Some(dir.path()), None, false).await;
        assert!(
            !report.ok,
            "google upstream failed while google key is configured"
        );
        assert!(report.items.iter().any(|i| {
            i.category == "governance"
                && i.message.contains("security")
                && i.message.contains("gemini-3.5-flash-lite")
        }));
        assert!(
            report
                .items
                .iter()
                .any(|i| { i.category == "google upstream" && i.severity == Severity::Error })
        );
        assert!(report.items.iter().any(|i| {
            i.category == "config"
                && i.severity == Severity::Warn
                && i.message.contains("legacy `model")
        }));

        // Local-only skips backend probes and succeeds with warnings only.
        let local = run(&client, Some(dir.path()), None, true).await;
        assert!(local.ok);
        assert!(local.items.iter().all(|i| i.category != "backend"));
    }
}
