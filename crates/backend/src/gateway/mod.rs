// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The model gateway for interactive CLI sessions.
//!
//! The CLI runs the agent loop on the user's machine but never holds a provider key: its
//! model client points at `/llm/sessions/{run}/{vendor}`, so every model call arrives here.
//! The gateway checks the caller's valerie credential and the request, compresses the tool
//! output in it ([`valerie_compression`]), swaps in the server's key, forwards the call, streams
//! the reply back unchanged, and records the call's usage and savings.
//!
//! Runtime configuration (upstreams, allowed models, token cap, idle timeout, and optional
//! AES-256-GCM encrypted provider API keys) is managed from the dashboard **LLM Provider** admin
//! menu and persisted at `<warehouse>/settings/llm.json` ([`settings::LlmSettingsStore`]). When no
//! stored key is active for a provider, the gateway falls back to `ANTHROPIC_API_KEY` /
//! `GEMINI_API_KEY`.
//!
//! - `settings` persists and encrypts provider config + keys on S3/RustFS (or in memory)
//! - `usage` reads token counts out of the reply

pub mod settings;
pub mod usage;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::HeaderMap;
use jiff::Timestamp;
use serde_json::Value;
use valerie_compression::engine::tokens::estimate_bytes;
use valerie_compression::{Compressor, Dialect};
use valerie_core::Vendor;
use valerie_types::{
    LlmKeySource, LlmProviderSettings, LlmSettingsResponse, LlmStatus, LlmStoredKeyState,
    RtkSavings, RunId, RunSource, RunStatus, SdlcRole, UpdateLlmSettingsRequest,
};

pub use settings::{
    ANTHROPIC_UPSTREAM, GOOGLE_UPSTREAM, LlmConfig, LlmSettingsError, LlmSettingsStore,
    LoadedLlmSettings, LoadedStoredKey, MasterKey, MasterKeyRing, ReencryptReport, ResetKeysReport,
};

use crate::runner::RunManager;
use crate::storage::{RtkSavingsRecord, RunRecord, RunStore, StoreError};

const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

struct GatewayRuntime {
    cfg: LlmConfig,
    stored_anthropic: LoadedStoredKey,
    stored_google: LoadedStoredKey,
    env_anthropic_key: Option<String>,
    env_google_key: Option<String>,
    updated_at: Option<Timestamp>,
    updated_by: Option<String>,
}

impl GatewayRuntime {
    fn active_anthropic_key(&self) -> Option<&str> {
        self.stored_anthropic
            .plaintext
            .as_deref()
            .or(self.env_anthropic_key.as_deref())
    }

    fn active_google_key(&self) -> Option<&str> {
        self.stored_google
            .plaintext
            .as_deref()
            .or(self.env_google_key.as_deref())
    }

    fn anthropic_key_source(&self) -> LlmKeySource {
        if self.stored_anthropic.plaintext.is_some() {
            LlmKeySource::Stored
        } else if self.env_anthropic_key.is_some() {
            LlmKeySource::Env
        } else {
            LlmKeySource::None
        }
    }

    fn google_key_source(&self) -> LlmKeySource {
        if self.stored_google.plaintext.is_some() {
            LlmKeySource::Stored
        } else if self.env_google_key.is_some() {
            LlmKeySource::Env
        } else {
            LlmKeySource::None
        }
    }

    fn apply_loaded(&mut self, loaded: LoadedLlmSettings) {
        self.cfg = loaded.cfg;
        self.stored_anthropic = loaded.anthropic_key;
        self.stored_google = loaded.google_key;
        self.updated_at = loaded.updated_at;
        self.updated_by = loaded.updated_by;
    }

    fn to_response(&self, store: &LlmSettingsStore) -> LlmSettingsResponse {
        let ring = store.key_ring();
        LlmSettingsResponse {
            anthropic: LlmProviderSettings {
                upstream: self.cfg.upstream.clone(),
                key_source: self.anthropic_key_source(),
                stored_key_state: self.stored_anthropic.state,
                stored_key_hint: self.stored_anthropic.hint.clone(),
                stored_key_id: self.stored_anthropic.key_id.clone(),
                env_key_configured: self.env_anthropic_key.is_some(),
            },
            google: LlmProviderSettings {
                upstream: self.cfg.google_upstream.clone(),
                key_source: self.google_key_source(),
                stored_key_state: self.stored_google.state,
                stored_key_hint: self.stored_google.hint.clone(),
                stored_key_id: self.stored_google.key_id.clone(),
                env_key_configured: self.env_google_key.is_some(),
            },
            allowed_models: self.cfg.allowed_models.clone(),
            role_models: self.cfg.role_models.clone(),
            max_tokens_cap: self.cfg.max_tokens_cap,
            session_idle_timeout_secs: self.cfg.session_idle_timeout_secs,
            encryption_configured: ring.has_primary(),
            rotation_key_configured: ring.has_previous(),
            primary_key_id: ring.primary_kid(),
            persistent: store.is_persistent(),
            updated_at: self.updated_at,
            updated_by: self.updated_by.clone(),
        }
    }
}

pub struct Gateway {
    http: reqwest::Client,
    runtime: RwLock<GatewayRuntime>,
    settings_store: LlmSettingsStore,
    /// Open CLI sessions, by run id.
    sessions: Mutex<HashMap<RunId, Open>>,
    /// Where open sessions are served live (events, SSE). Without it sessions still work,
    /// but don't take uploaded events.
    live: Option<Arc<RunManager>>,
    /// Rewrites tool output in request bodies; disabled unless [`Gateway::with_compressor`].
    compressor: Arc<Compressor>,
}

/// An open CLI session: its latest `runs` row, when it was last heard from (a model call or a
/// heartbeat) and what compression saved on its calls so far.
struct Open {
    record: RunRecord,
    seen: Instant,
    savings: RtkSavings,
}

impl Gateway {
    /// `key` is the Anthropic env fallback (`ANTHROPIC_API_KEY`); without any active key, calls
    /// get 503.
    pub fn new(cfg: LlmConfig, key: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client builds");
        Self {
            http,
            runtime: RwLock::new(GatewayRuntime {
                cfg,
                stored_anthropic: LoadedStoredKey::default(),
                stored_google: LoadedStoredKey::default(),
                env_anthropic_key: key.filter(|k| !k.is_empty()),
                env_google_key: None,
                updated_at: None,
                updated_by: None,
            }),
            settings_store: LlmSettingsStore::memory(MasterKeyRing::empty()),
            sessions: Mutex::new(HashMap::new()),
            live: None,
            compressor: Arc::new(Compressor::disabled()),
        }
    }

    /// Attaches a persistent (or encrypted) [`LlmSettingsStore`] for `<warehouse>/settings/llm.json`.
    pub fn with_settings_store(mut self, store: LlmSettingsStore) -> Self {
        self.settings_store = store;
        self
    }

    /// Compresses tool output in every call with `compressor`.
    pub fn with_compressor(mut self, compressor: Arc<Compressor>) -> Self {
        self.compressor = compressor;
        self
    }

    pub fn compressor(&self) -> &Compressor {
        &self.compressor
    }

    /// The env fallback key for `gemini-*` models (`GEMINI_API_KEY`); without one they get 503.
    pub fn with_google_key(self, key: Option<String>) -> Self {
        self.runtime_write().env_google_key = key.filter(|k| !k.is_empty());
        self
    }

    /// Serves open sessions live through `runs`.
    pub fn with_live(mut self, runs: Arc<RunManager>) -> Self {
        self.live = Some(runs);
        self
    }

    fn runtime_read(&self) -> std::sync::RwLockReadGuard<'_, GatewayRuntime> {
        self.runtime.read().unwrap_or_else(|e| e.into_inner())
    }

    fn runtime_write(&self) -> std::sync::RwLockWriteGuard<'_, GatewayRuntime> {
        self.runtime.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Hydrates runtime settings from `<warehouse>/settings/llm.json` if present. Logs clear
    /// warnings/errors for keys that need rotation or failed decryption without blocking startup.
    pub async fn load_persisted(&self) -> Result<bool, LlmSettingsError> {
        let Some(loaded) = self.settings_store.load().await? else {
            return Ok(false);
        };
        log_stored_key_health("anthropic", &loaded.anthropic_key);
        log_stored_key_health("google", &loaded.google_key);
        self.runtime_write().apply_loaded(loaded);
        Ok(true)
    }

    /// Returns the non-secret view of current LLM provider settings, refreshing from storage if
    /// persisted so multi-replica reads stay current.
    pub async fn get_settings(&self) -> Result<LlmSettingsResponse, LlmSettingsError> {
        if let Some(loaded) = self.settings_store.load().await? {
            self.runtime_write().apply_loaded(loaded);
        }
        Ok(self.runtime_read().to_response(&self.settings_store))
    }

    /// Validates, persists, and immediately hot-reloads LLM provider settings into this gateway.
    pub async fn update_settings(
        &self,
        req: &UpdateLlmSettingsRequest,
        updated_by: Option<String>,
    ) -> Result<LlmSettingsResponse, LlmSettingsError> {
        let loaded = self.settings_store.save(req, updated_by).await?;
        let mut rt = self.runtime_write();
        rt.apply_loaded(loaded);
        Ok(rt.to_response(&self.settings_store))
    }

    /// Re-encrypts stored provider keys under the active primary master key and hot-reloads.
    pub async fn reencrypt_settings(
        &self,
        updated_by: Option<String>,
    ) -> Result<LlmSettingsResponse, LlmSettingsError> {
        let report = self.settings_store.reencrypt(updated_by).await?;
        let mut rt = self.runtime_write();
        rt.apply_loaded(report.loaded);
        Ok(rt.to_response(&self.settings_store))
    }

    /// Whether the backend has an active key for `vendor`.
    pub fn serves(&self, vendor: Vendor) -> bool {
        let rt = self.runtime_read();
        match vendor {
            Vendor::Anthropic => rt.active_anthropic_key().is_some(),
            Vendor::Google => rt.active_google_key().is_some(),
        }
    }

    /// The backend has an active Anthropic key.
    pub fn configured(&self) -> bool {
        self.runtime_read().active_anthropic_key().is_some()
    }

    pub fn upstream(&self) -> String {
        self.runtime_read().cfg.upstream.clone()
    }

    pub fn google_upstream(&self) -> String {
        self.runtime_read().cfg.google_upstream.clone()
    }

    pub fn max_tokens_cap(&self) -> u64 {
        self.runtime_read().cfg.max_tokens_cap
    }

    pub fn model_allowed(&self, model: &str) -> bool {
        if model.is_empty() {
            return false;
        }
        self.runtime_read()
            .cfg
            .allowed_models
            .iter()
            .any(|p| match p.strip_suffix('*') {
                Some(prefix) => model.starts_with(prefix),
                None => model == p,
            })
    }

    /// Dashboard-governed model assigned to interactive CLI sessions for `role`.
    pub fn model_for_role(&self, role: SdlcRole) -> String {
        self.runtime_read()
            .cfg
            .role_models
            .model_for(role)
            .to_owned()
    }

    /// How long an open session may go unheard before it is closed as abandoned.
    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.runtime_read().cfg.session_idle_timeout_secs.max(1))
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<RunId, Open>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens a new session.
    pub fn register(&self, record: RunRecord) {
        self.open(record, Vec::new(), RtkSavings::default());
    }

    /// Opens `record` unless it already is (two calls resuming it at once): the open entry
    /// keeps its savings tally.
    fn open(&self, record: RunRecord, history: Vec<valerie_types::RunEvent>, savings: RtkSavings) {
        let id = record.run_id;
        if self.sessions().contains_key(&id) {
            return;
        }
        if let Some(live) = &self.live {
            live.attach_session(record.clone(), history);
        }
        self.sessions().entry(id).or_insert(Open {
            record,
            seen: Instant::now(),
            savings,
        });
    }

    /// Re-opens a session from before a restart, with the events and savings the store has for
    /// it.
    async fn reopen(&self, record: RunRecord, store: &dyn RunStore) -> Result<(), StoreError> {
        let history = match &self.live {
            Some(_) => store.events(record.run_id, None).await?,
            None => Vec::new(),
        };
        let savings = store.rtk_savings(record.run_id).await?;
        self.open(record, history, savings);
        Ok(())
    }

    /// Compresses the tool output in one call's body (`request` is `body` parsed) and records
    /// what that saved. With compression on, every body is re-serialized, whether or not
    /// anything changed, so all of a session's calls render their shared history the same way.
    pub async fn compress(
        &self,
        run: RunId,
        dialect: Dialect,
        mut request: Value,
        body: Bytes,
        store: &dyn RunStore,
    ) -> Bytes {
        if !self.compressor.enabled() {
            return body;
        }
        let started = Instant::now();
        let stats = self.compressor.rewrite(run, dialect, &mut request).await;
        let rewritten = match serde_json::to_vec(&request) {
            Ok(b) => Bytes::from(b),
            Err(e) => {
                tracing::warn!(%run, error = %e, "re-serializing a compressed body failed; sending it as received");
                return body;
            }
        };
        let elapsed_us = started.elapsed().as_micros() as u64;
        tracing::debug!(
            %run,
            vendor = dialect.as_str(),
            shortened = stats.shortened,
            normalized = stats.normalized,
            saved_tokens = stats.saved_tokens,
            elapsed_us,
            "compressed gateway request"
        );
        if stats.saved_tokens > 0 {
            let input = estimate_bytes(body.len());
            let savings = RtkSavings {
                commands: 1,
                input_tokens: input,
                output_tokens: input.saturating_sub(stats.saved_tokens),
                saved_tokens: stats.saved_tokens,
            };
            if let Some(open) = self.sessions().get_mut(&run) {
                add(&mut open.savings, savings);
            }
            let row = RtkSavingsRecord {
                run_id: run,
                ts: Timestamp::now(),
                savings,
            };
            if let Err(e) = store.append_rtk_savings(row).await {
                tracing::error!(%run, error = %e, "recording compression savings failed");
            }
        }
        rewritten
    }

    /// An open session, marked as just heard from. A session this process doesn't know (it
    /// was opened before a restart) is resumed from the store if it is a CLI session still
    /// `running`.
    pub async fn session(
        &self,
        id: RunId,
        store: &dyn RunStore,
    ) -> Result<Option<RunRecord>, StoreError> {
        if let Some(open) = self.sessions().get_mut(&id) {
            open.seen = Instant::now();
            return Ok(Some(open.record.clone()));
        }
        let Some(record) = store.run_record(id).await? else {
            return Ok(None);
        };
        if record.source != RunSource::Cli || record.status != RunStatus::Running {
            return Ok(None);
        }
        tracing::info!(%id, "resumed a CLI session opened before this process started");
        self.reopen(record.clone(), store).await?;
        Ok(Some(record))
    }

    /// Re-registers the CLI sessions the store says are still running, so a restart doesn't
    /// end them; the ones whose CLI is gone expire after [`Self::idle_timeout`].
    pub async fn resume_open(&self, store: &dyn RunStore) -> Result<usize, StoreError> {
        let open = store.open_cli_sessions().await?;
        let n = open.len();
        for record in open {
            self.reopen(record, store).await?;
        }
        Ok(n)
    }

    /// Ends a session: records `status`, makes its rows readable, and accepts no more calls for
    /// it. Returns what compression saved on its calls (`None` inside when nothing was), or
    /// `None` if it wasn't open.
    pub async fn close(
        &self,
        id: RunId,
        status: RunStatus,
        error: Option<String>,
        store: &dyn RunStore,
    ) -> Result<Option<Option<RtkSavings>>, StoreError> {
        let Some(open) = self.sessions().remove(&id) else {
            return Ok(None);
        };
        store
            .append_run(open.record.transition(status, error.clone()))
            .await?;
        // The per-call savings rows are already queued; this is only their total.
        let rtk = (open.savings.commands > 0).then_some(open.savings);
        self.compressor.forget(id);
        // Live readers see the final status (and their streams end) before the flush.
        if let Some(live) = &self.live {
            live.close_session(id, status, error, rtk).await;
        }
        store.flush().await?;
        if let Some(live) = &self.live {
            live.forget_session(id);
        }
        Ok(Some(rtk))
    }

    /// Closes every session unheard from for longer than `idle` as `failed` (abandoned: its CLI
    /// was killed or lost its connection). Returns how many.
    pub async fn reap_idle(&self, idle: Duration, store: &dyn RunStore) -> usize {
        let stale: Vec<RunId> = self
            .sessions()
            .iter()
            .filter(|(_, open)| open.seen.elapsed() > idle)
            .map(|(id, _)| *id)
            .collect();
        let mut closed = 0;
        for id in stale {
            let error = format!("abandoned: no heartbeat for {}s", idle.as_secs());
            match self.close(id, RunStatus::Failed, Some(error), store).await {
                Ok(Some(_)) => {
                    closed += 1;
                    tracing::warn!(%id, "closed an abandoned CLI session");
                }
                Ok(None) => {}
                Err(e) => tracing::error!(%id, error = %e, "closing an abandoned session failed"),
            }
        }
        closed
    }

    /// Forwards one Messages call. Only the request body and the Anthropic protocol headers
    /// are passed on; the caller's credentials never leave this process.
    pub async fn forward(
        &self,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let (upstream, key) = {
            let rt = self.runtime_read();
            (
                rt.cfg.upstream.clone(),
                rt.active_anthropic_key().unwrap_or_default().to_owned(),
            )
        };
        let version = headers
            .get("anthropic-version")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(DEFAULT_ANTHROPIC_VERSION);
        let mut req = self
            .http
            .post(format!("{}/v1/messages", upstream.trim_end_matches('/')))
            .header("content-type", "application/json")
            .header("x-api-key", key)
            .header("anthropic-version", version);
        for name in ["anthropic-beta", "accept"] {
            if let Some(v) = headers.get(name) {
                req = req.header(name, v);
            }
        }
        req.body(body).send().await
    }

    /// Forwards one Gemini call (`call` is `<model>:<method>`). Only the body and the call go
    /// upstream; the caller's credential never leaves this process.
    pub async fn forward_google(
        &self,
        call: &str,
        streamed: bool,
        body: Bytes,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let (google_upstream, key) = {
            let rt = self.runtime_read();
            (
                rt.cfg.google_upstream.clone(),
                rt.active_google_key().unwrap_or_default().to_owned(),
            )
        };
        let mut url = format!(
            "{}/v1beta/models/{call}",
            google_upstream.trim_end_matches('/')
        );
        if streamed {
            url.push_str("?alt=sse");
        }
        self.http
            .post(url)
            .header("content-type", "application/json")
            .header("x-goog-api-key", key)
            .body(body)
            .send()
            .await
    }

    pub async fn status(&self) -> LlmStatus {
        let (upstream, google_upstream, providers, role_models) = {
            let rt = self.runtime_read();
            let mut providers = Vec::new();
            if rt.active_anthropic_key().is_some() {
                providers.push(Vendor::Anthropic.name().to_owned());
            }
            if rt.active_google_key().is_some() {
                providers.push(Vendor::Google.name().to_owned());
            }
            (
                rt.cfg.upstream.clone(),
                rt.cfg.google_upstream.clone(),
                providers,
                rt.cfg.role_models.clone(),
            )
        };
        // Any HTTP answer means the upstream is reachable (the API itself answers 404 here).
        let (upstream_ok, google_upstream_ok) = tokio::join!(
            async {
                self.http
                    .get(&upstream)
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await
                    .is_ok()
            },
            async {
                self.http
                    .get(&google_upstream)
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await
                    .is_ok()
            },
        );
        LlmStatus {
            configured: !providers.is_empty(),
            providers,
            upstream,
            upstream_ok,
            google_upstream,
            google_upstream_ok,
            compressed: self.compressor.enabled(),
            role_models,
        }
    }
}

fn log_stored_key_health(provider: &str, key: &LoadedStoredKey) {
    match key.state {
        LlmStoredKeyState::None | LlmStoredKeyState::Active => {}
        LlmStoredKeyState::NeedsRotation => {
            tracing::warn!(
                provider,
                key_id = key.key_id.as_deref().unwrap_or("unknown"),
                "stored LLM API key was decrypted with VALERIE_LLM_MASTER_KEY_PREVIOUS; \
                 re-encrypt in the dashboard LLM Provider menu or run `valerie-backend llm rotate-key`"
            );
        }
        LlmStoredKeyState::MasterKeyMissing => {
            tracing::error!(
                provider,
                key_id = key.key_id.as_deref().unwrap_or("unknown"),
                "stored encrypted LLM API key cannot be decrypted because VALERIE_LLM_MASTER_KEY \
                 is not set; falling back to env var or unconfigured until restored or cleared"
            );
        }
        LlmStoredKeyState::DecryptFailed => {
            tracing::error!(
                provider,
                key_id = key.key_id.as_deref().unwrap_or("unknown"),
                "stored encrypted LLM API key failed decryption (wrong or lost VALERIE_LLM_MASTER_KEY); \
                 falling back to env var or unconfigured; overwrite or clear in the dashboard \
                 LLM Provider menu or run `valerie-backend llm reset-keys`"
            );
        }
    }
}

fn add(total: &mut RtkSavings, call: RtkSavings) {
    total.commands += call.commands;
    total.input_tokens += call.input_tokens;
    total.output_tokens += call.output_tokens;
    total.saved_tokens += call.saved_tokens;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_allow_list() {
        let gw = Gateway::new(
            LlmConfig {
                allowed_models: vec!["claude-*".into(), "exact-model".into()],
                ..LlmConfig::default()
            },
            None,
        );
        assert!(gw.model_allowed("claude-opus-5-5"));
        assert!(gw.model_allowed("exact-model"));
        assert!(!gw.model_allowed("exact-model-2"));
        assert!(!gw.model_allowed("gpt-5.5"));
        assert!(!gw.model_allowed(""));
        assert!(!gw.configured());
        assert!(!gw.compressor().enabled(), "off unless given a compressor");
    }
}
