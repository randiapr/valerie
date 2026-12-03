// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Backend configuration: a TOML file (all fields optional) plus env vars for secrets.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;
use serde::de::IgnoredAny;
use valerie_compression::Policy as CompressionConfig;

use crate::storage::StorageConfig;

/// Env var with the bearer token API clients must send. Unset = auth disabled (dev only).
pub const ENV_API_TOKEN: &str = "VALERIE_API_TOKEN";
/// Env vars for bootstrapping an initial administrator account on startup (idempotent).
pub const ENV_ADMIN_EMAIL: &str = "VALERIE_ADMIN_EMAIL";
pub const ENV_ADMIN_PASSWORD: &str = "VALERIE_ADMIN_PASSWORD";
pub const ENV_ADMIN_NAME: &str = "VALERIE_ADMIN_NAME";
pub const DEFAULT_ADMIN_NAME: &str = "Admin";
/// Env vars for bootstrapping organization metadata on startup (idempotent).
pub const ENV_ORG_NAME: &str = "VALERIE_ORG_NAME";
pub const ENV_ORG_SLUG: &str = "VALERIE_ORG_SLUG";
/// Env vars for connecting `valerie-backend` to the dedicated `valerie-context` service.
pub const ENV_CONTEXT_URL: &str = "VALERIE_CONTEXT_URL";
pub const ENV_CONTEXT_READ_URL: &str = "VALERIE_CONTEXT_READ_URL";
pub const ENV_CONTEXT_TOKEN: &str = "VALERIE_CONTEXT_TOKEN";
/// Env vars for dispatching server-side runs to a decoupled `valerie-runner` compute worker.
pub const ENV_RUNNER_URL: &str = "VALERIE_RUNNER_URL";
pub const ENV_RUNNER_TOKEN: &str = "VALERIE_RUNNER_TOKEN";

/// Optional startup bootstrap for organization metadata, read from environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOrgEnv {
    pub name: String,
    pub slug: Option<String>,
}

impl InitOrgEnv {
    pub fn from_env() -> Option<Self> {
        Self::from_values(
            std::env::var(ENV_ORG_NAME).ok(),
            std::env::var(ENV_ORG_SLUG).ok(),
        )
    }

    pub fn from_values(name: Option<String>, slug: Option<String>) -> Option<Self> {
        let name = name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())?;
        let slug = slug.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        Some(Self { name, slug })
    }
}

/// Optional startup bootstrap for an initial admin account, read from environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitAdminEnv {
    pub email: String,
    pub name: String,
    pub password: String,
}

impl InitAdminEnv {
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        Self::from_values(
            std::env::var(ENV_ADMIN_EMAIL).ok(),
            std::env::var(ENV_ADMIN_NAME).ok(),
            std::env::var(ENV_ADMIN_PASSWORD).ok(),
        )
    }

    pub fn from_values(
        email: Option<String>,
        name: Option<String>,
        password: Option<String>,
    ) -> anyhow::Result<Option<Self>> {
        let email = email.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let password = password.filter(|s| !s.is_empty());
        match (email, password) {
            (None, None) => Ok(None),
            (Some(_), None) | (None, Some(_)) => anyhow::bail!(
                "both {ENV_ADMIN_EMAIL} and {ENV_ADMIN_PASSWORD} must be set to initialize the admin account"
            ),
            (Some(email), Some(password)) => {
                let name = name
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| DEFAULT_ADMIN_NAME.to_owned());
                Ok(Some(Self {
                    email,
                    name,
                    password,
                }))
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    /// Built dashboard (`trunk build --release`); served at `/` when set and present.
    pub dashboard_dir: Option<PathBuf>,
    /// Explicit rtk binary; defaults to `rtk` on PATH.
    pub rtk_path: Option<PathBuf>,
    pub agent: AgentConfig,
    pub storage: StorageConfig,
    pub llm: LlmConfig,
    /// The compression engine the gateway runs on tool output in model calls.
    pub compression: CompressionConfig,
    pub auth: AuthConfig,
    pub memory: MemoryConfig,
}

/// Which memory backend `valerie-backend` uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryBackendKind {
    /// Dedicated `valerie-context` service (embedded HelixDB v3.9.0 + local Qwen3-Embedding-0.6B).
    Context,
    /// In-memory word-overlap backend (dev/testing, no embeddings or persistence).
    Keyword,
}

/// Long-term project memory for CLI sessions.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    pub enabled: bool,
    /// Backend selection. When omitted, uses `context` if `context_url` (or `VALERIE_CONTEXT_URL`)
    /// is set, otherwise `keyword` (in-memory dev fallback).
    pub backend: Option<MemoryBackendKind>,
    /// Base URL of the dedicated `valerie-context` writer service (e.g. `http://context:8789`).
    pub context_url: Option<String>,
    /// Optional base URL of a read-only `valerie-context` replica for horizontal read scaling.
    pub context_read_url: Option<String>,
    /// HTTP timeout in seconds when calling `valerie-context`.
    pub context_timeout_secs: u64,
    /// Deprecated and ignored: the legacy local memory index directory. See [`Config::warnings`].
    pub dir: Option<IgnoredAny>,
    /// Hits recalled before each turn.
    pub recall_k: usize,
    /// Deprecated and ignored: the legacy periodic commit interval. See [`Config::warnings`].
    pub commit_interval_secs: Option<IgnoredAny>,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            backend: None,
            context_url: None,
            context_read_url: None,
            context_timeout_secs: 60,
            dir: None,
            recall_k: 5,
            commit_interval_secs: None,
        }
    }
}

impl MemoryConfig {
    pub fn resolved_context_url(&self) -> Option<String> {
        std::env::var(ENV_CONTEXT_URL)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.context_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
    }

    pub fn resolved_context_read_url(&self) -> Option<String> {
        std::env::var(ENV_CONTEXT_READ_URL)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.context_read_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
    }

    pub fn resolved_context_token() -> Option<String> {
        std::env::var(ENV_CONTEXT_TOKEN)
            .ok()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn resolved_backend(&self) -> MemoryBackendKind {
        if let Some(kind) = self.backend {
            return kind;
        }
        if self.resolved_context_url().is_some() {
            MemoryBackendKind::Context
        } else {
            MemoryBackendKind::Keyword
        }
    }
}

/// Built-in accounts (stored on RustFS under `<warehouse>/auth/`, or in memory with
/// `catalog = "memory"`). Kept so older configs with `[auth] db = ...` still load.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthConfig {
    /// Deprecated and ignored: the old SQLite accounts database (`auth.db`). See
    /// [`Config::warnings`].
    pub db: Option<IgnoredAny>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8787)),
            data_dir: PathBuf::from("data"),
            dashboard_dir: Some(PathBuf::from("crates/dashboard/dist")),
            rtk_path: None,
            agent: AgentConfig::default(),
            storage: StorageConfig::default(),
            llm: LlmConfig::default(),
            compression: CompressionConfig::default(),
            auth: AuthConfig::default(),
            memory: MemoryConfig::default(),
        }
    }
}

/// The model gateway CLI sessions call (`/llm/...`). The provider keys come from
/// `ANTHROPIC_API_KEY` / `GEMINI_API_KEY`, never from this file.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    /// Where Anthropic Messages calls go (`https://api.anthropic.com`, or a test double).
    pub upstream: String,
    /// Where Gemini (`gemini-*`) calls go.
    pub google_upstream: String,
    /// Model ids sessions may use; a trailing `*` matches a prefix.
    pub allowed_models: Vec<String>,
    /// Largest `max_tokens` a call may ask for.
    pub max_tokens_cap: u64,
    /// Deprecated and ignored: rtk-proxy's usage database, from before the gateway compressed
    /// in-process. Still accepted so older config files load; startup warns about it.
    pub rtk_proxy_db: Option<IgnoredAny>,
    /// A CLI session unheard from (no model call, no heartbeat) for this long is closed as
    /// abandoned. The CLI sends a heartbeat every 60 s, so keep this well above that.
    pub session_idle_timeout_secs: u64,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            upstream: ANTHROPIC_UPSTREAM.to_owned(),
            google_upstream: "https://generativelanguage.googleapis.com".to_owned(),
            allowed_models: vec!["claude-*".to_owned(), "gemini-*".to_owned()],
            max_tokens_cap: 64_000,
            rtk_proxy_db: None,
            session_idle_timeout_secs: 600,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    pub model: String,
    pub max_turns: usize,
    pub max_concurrent_runs: usize,
    /// Optional URL of a decoupled `valerie-runner` compute worker (e.g. `http://runner:8791`).
    /// When unset (and `VALERIE_RUNNER_URL` is unset), server-side runs execute locally.
    pub runner_url: Option<String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: valerie_core::DEFAULT_MODEL.to_owned(),
            max_turns: 30,
            max_concurrent_runs: 4,
            runner_url: None,
        }
    }
}

impl AgentConfig {
    pub fn resolved_runner_url(&self) -> Option<String> {
        std::env::var(ENV_RUNNER_URL)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                self.runner_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
    }

    pub fn resolved_runner_token() -> Option<String> {
        std::env::var(ENV_RUNNER_TOKEN)
            .ok()
            .filter(|s| !s.trim().is_empty())
    }
}

/// Anthropic's API, the default `[llm] upstream`.
pub const ANTHROPIC_UPSTREAM: &str = "https://api.anthropic.com";
/// Where rtk-proxy used to listen; an upstream still pointing here reaches nothing now.
const OLD_RTK_PROXY: &str = "127.0.0.1:8080";

impl Config {
    /// Settings that load but no longer do what they used to, as messages to log at startup.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = self.storage.warnings();
        if self.llm.rtk_proxy_db.is_some() {
            out.push(
                "[llm] rtk_proxy_db is ignored: the gateway compresses tool output itself \
                 (see [compression]); remove it"
                    .to_owned(),
            );
        }
        if self.llm.upstream.contains(OLD_RTK_PROXY) {
            out.push(format!(
                "[llm] upstream {} looks like the old rtk-proxy address; rtk-proxy is no longer \
                 used, so point it at {ANTHROPIC_UPSTREAM}",
                self.llm.upstream
            ));
        }
        if self.auth.db.is_some() {
            out.push(
                "[auth] db is ignored: accounts no longer use SQLite, they live under \
                 <warehouse>/auth/ on S3 (RustFS) or in memory with `catalog = \"memory\"`. \
                 Remove `db`; the old auth.db file is not used"
                    .to_owned(),
            );
        }
        if self.memory.dir.is_some() || self.memory.commit_interval_secs.is_some() {
            out.push(
                "[memory] dir and commit_interval_secs are ignored: project memory is now served \
                 by `valerie-context` (`backend = \"context\"` + `context_url`); remove them"
                    .to_owned(),
            );
        }
        out
    }

    /// Reads `path` if given; otherwise defaults (in-memory storage).
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::CatalogConfig;

    #[test]
    fn example_config_parses() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/valerie.example.toml");
        let cfg = Config::load(Some(&path)).unwrap();
        assert_eq!(cfg.agent.model, "claude-opus-5-5");
        assert_eq!(cfg.llm.upstream, ANTHROPIC_UPSTREAM);
        assert!(cfg.warnings().is_empty(), "{:?}", cfg.warnings());
        match cfg.storage.catalog {
            CatalogConfig::S3 { warehouse, s3, .. } => {
                assert_eq!(warehouse, "s3://valerie-warehouse");
                assert!(s3.path_style);
            }
            CatalogConfig::Memory => panic!("example uses the s3 catalog"),
        }
    }

    #[test]
    fn docker_config_parses() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/valerie.docker.toml");
        let cfg = Config::load(Some(&path)).unwrap();
        assert!(
            cfg.listen.ip().is_unspecified(),
            "reachable from outside the container"
        );
        assert_eq!(cfg.dashboard_dir.as_deref(), Some(Path::new("/dashboard")));
        assert_eq!(cfg.llm.upstream, ANTHROPIC_UPSTREAM);
        assert!(matches!(cfg.storage.catalog, CatalogConfig::S3 { .. }));
        assert!(cfg.compression.enabled);
        assert!(cfg.warnings().is_empty(), "{:?}", cfg.warnings());
    }

    #[test]
    fn rtk_proxy_era_configs_still_load_with_warnings() {
        let cfg: Config = toml::from_str(
            "[llm]\nupstream = \"http://127.0.0.1:8080\"\nrtk_proxy_db = \"data/rtk-proxy/rtk-proxy.db\"\n",
        )
        .unwrap();
        assert_eq!(cfg.warnings().len(), 2, "{:?}", cfg.warnings());
    }

    #[test]
    fn sqlite_auth_db_config_still_loads_with_warning() {
        let cfg: Config = toml::from_str("[auth]\ndb = \"data/auth.db\"\n").unwrap();
        assert_eq!(cfg.warnings().len(), 1, "{:?}", cfg.warnings());
    }

    #[test]
    fn compression_section() {
        let cfg: Config = toml::from_str("[compression]\nmin_tokens = 2000\n").unwrap();
        assert!(cfg.compression.enabled);
        assert_eq!(cfg.compression.min_tokens, 2000);
        assert!(toml::from_str::<Config>("[compression]\nbogus = 1\n").is_err());
    }

    #[test]
    fn empty_config_is_memory() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(matches!(cfg.storage.catalog, CatalogConfig::Memory));
        assert!(cfg.compression.enabled);
        assert!(cfg.warnings().is_empty());
        assert_eq!(cfg.storage.flush_rows, 5_000);
    }

    #[test]
    fn init_admin_env_parsing() {
        assert_eq!(InitAdminEnv::from_values(None, None, None).unwrap(), None);
        assert_eq!(
            InitAdminEnv::from_values(Some("  ".into()), None, Some(String::new())).unwrap(),
            None
        );
        assert!(InitAdminEnv::from_values(Some("admin@example.com".into()), None, None).is_err());
        assert!(
            InitAdminEnv::from_values(None, None, Some("long enough password".into())).is_err()
        );

        let default_name = InitAdminEnv::from_values(
            Some(" admin@example.com ".into()),
            None,
            Some("long enough password".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(default_name.email, "admin@example.com");
        assert_eq!(default_name.name, DEFAULT_ADMIN_NAME);
        assert_eq!(default_name.password, "long enough password");

        let custom = InitAdminEnv::from_values(
            Some("root@example.com".into()),
            Some(" Root User ".into()),
            Some("long enough password".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(custom.name, "Root User");

        assert_eq!(InitOrgEnv::from_values(None, None), None);
        assert_eq!(
            InitOrgEnv::from_values(Some("  ".into()), Some("ignored".into())),
            None
        );
        assert_eq!(
            InitOrgEnv::from_values(Some(" Acme Corp ".into()), Some(" acme ".into())),
            Some(InitOrgEnv {
                name: "Acme Corp".into(),
                slug: Some("acme".into()),
            })
        );
    }
}
