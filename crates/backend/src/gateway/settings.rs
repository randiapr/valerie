// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Persistent model gateway settings stored as `<warehouse>/settings/llm.json` on S3 (RustFS),
//! or in memory when `[storage] catalog = "memory"`.
//!
//! Provider API keys are encrypted at rest with **AES-256-GCM** using `VALERIE_LLM_MASTER_KEY`
//! (a 32-byte key encoded as 64 hex chars or base64). An optional decrypt-only
//! `VALERIE_LLM_MASTER_KEY_PREVIOUS` enables zero-downtime key rotation.
//!
//! - Every encrypted secret carries a 12-byte random nonce, field-scoped AAD, and a non-secret
//!   16-char hex key fingerprint (`kid`).
//! - Missing or mismatched master keys never brick startup: non-secret settings still load,
//!   affected providers degrade safely to env fallbacks (or 503) with an explicit
//!   [`LlmStoredKeyState`], and non-secret saves with [`ApiKeyUpdate::Keep`] leave existing
//!   ciphertexts untouched.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use valerie_core::Vendor;
use valerie_storage::{CatalogConfig, ObjectError, ObjectStore};
use valerie_types::{ApiKeyUpdate, LlmStoredKeyState, SdlcRoleModels, UpdateLlmSettingsRequest};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::config::{ENV_LLM_MASTER_KEY, ENV_LLM_MASTER_KEY_PREVIOUS};

/// Folder under the warehouse root that holds admin-managed settings.
pub const SETTINGS_DIR: &str = "settings";
/// Object key inside [`SETTINGS_DIR`] for model gateway configuration.
pub const LLM_SETTINGS_KEY: &str = "llm.json";

/// Anthropic's API, the default Anthropic upstream.
pub const ANTHROPIC_UPSTREAM: &str = "https://api.anthropic.com";
/// Google's Gemini API, the default Google upstream.
pub const GOOGLE_UPSTREAM: &str = "https://generativelanguage.googleapis.com";

const ENVELOPE_VERSION: u8 = 1;
const DOC_VERSION: u8 = 1;
const CAS_ATTEMPTS: usize = 8;
const MAX_TOKENS_CAP_LIMIT: u64 = 1_000_000;
const MIN_IDLE_TIMEOUT_SECS: u64 = 60;
const MAX_IDLE_TIMEOUT_SECS: u64 = 86_400;
const MAX_MODEL_PATTERN_LEN: usize = 128;

const AAD_ANTHROPIC_KEY: &[u8] = b"valerie:llm:v1:anthropic_api_key";
const AAD_GOOGLE_KEY: &[u8] = b"valerie:llm:v1:google_api_key";
const KID_DOMAIN: &[u8] = b"valerie:llm:kid:v1\0";

#[derive(Debug, thiserror::Error)]
pub enum LlmSettingsError {
    #[error("{0}")]
    Invalid(String),
    #[error(
        "{ENV_LLM_MASTER_KEY} must be set on the backend to store provider API keys \
         (generate one with `openssl rand -base64 32`)"
    )]
    MasterKeyRequired,
    #[error("{0}")]
    InvalidMasterKey(String),
    #[error(
        "cannot re-encrypt stored {provider} API key: decryption failed \
         (check {ENV_LLM_MASTER_KEY} / {ENV_LLM_MASTER_KEY_PREVIOUS}, or overwrite/clear the key)"
    )]
    UndecryptableForRotation { provider: &'static str },
    #[error("concurrent update to LLM settings; retry exhausted")]
    Conflict,
    #[error(transparent)]
    Storage(#[from] ObjectError),
    #[error("corrupt LLM settings object: {0}")]
    Codec(#[from] serde_json::Error),
    #[error("LLM key encryption failed: {0}")]
    Crypto(String),
}

pub type Result<T, E = LlmSettingsError> = std::result::Result<T, E>;

/// Runtime model gateway policy and upstream URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmConfig {
    /// Where Anthropic Messages calls go (`https://api.anthropic.com`, or a test double).
    pub upstream: String,
    /// Where Gemini (`gemini-*`) calls go.
    pub google_upstream: String,
    /// Model ids sessions may use; a trailing `*` matches a prefix.
    pub allowed_models: Vec<String>,
    /// Dashboard-governed model assigned to CLI sessions per Core SDLC Role.
    pub role_models: SdlcRoleModels,
    /// Largest `max_tokens` / `maxOutputTokens` a call may ask for.
    pub max_tokens_cap: u64,
    /// A CLI session unheard from (no model call, no heartbeat) for this long is closed as
    /// abandoned. The CLI sends a heartbeat every 60 s, so keep this well above that.
    pub session_idle_timeout_secs: u64,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            upstream: ANTHROPIC_UPSTREAM.to_owned(),
            google_upstream: GOOGLE_UPSTREAM.to_owned(),
            allowed_models: vec!["claude-*".to_owned(), "gemini-*".to_owned()],
            role_models: SdlcRoleModels::default(),
            max_tokens_cap: 64_000,
            session_idle_timeout_secs: 600,
        }
    }
}

/// 256-bit AES-GCM master key for encrypting stored provider API keys. Zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct MasterKey {
    bytes: [u8; 32],
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey([REDACTED])")
    }
}

impl MasterKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self { bytes }
    }

    /// Parses a 32-byte key encoded as 64 hex characters or base64 (standard or URL-safe,
    /// padded or unpadded).
    pub fn parse(raw: &str, env_name: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.len() == 64
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
            && let Some(bytes) = decode_hex_32(trimmed)
        {
            return Ok(Self { bytes });
        }
        for engine in [&STANDARD, &STANDARD_NO_PAD] {
            if let Ok(decoded) = engine.decode(trimmed)
                && let Ok(bytes) = <[u8; 32]>::try_from(decoded)
            {
                return Ok(Self { bytes });
            }
        }
        for engine in [&URL_SAFE, &URL_SAFE_NO_PAD] {
            if let Ok(decoded) = engine.decode(trimmed)
                && let Ok(bytes) = <[u8; 32]>::try_from(decoded)
            {
                return Ok(Self { bytes });
            }
        }
        Err(LlmSettingsError::InvalidMasterKey(format!(
            "{env_name} must be a 32-byte key encoded as 64 hex characters or base64 \
             (generate one with `openssl rand -base64 32` or `openssl rand -hex 32`)"
        )))
    }

    /// Non-secret 16-char lowercase hex fingerprint identifying this key.
    pub fn kid(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(KID_DOMAIN);
        hasher.update(self.bytes);
        let digest = hasher.finalize();
        hex_lower(&digest[..8])
    }

    fn encrypt(&self, plaintext: &str, aad: &[u8]) -> Result<EncryptedSecret> {
        let cipher = Aes256Gcm::new_from_slice(&self.bytes)
            .map_err(|e| LlmSettingsError::Crypto(e.to_string()))?;
        let mut nonce_bytes = [0u8; 12];
        getrandom::fill(&mut nonce_bytes)
            .map_err(|e| LlmSettingsError::Crypto(format!("random nonce failed: {e}")))?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad,
                },
            )
            .map_err(|e| LlmSettingsError::Crypto(e.to_string()))?;
        Ok(EncryptedSecret {
            v: ENVELOPE_VERSION,
            kid: self.kid(),
            nonce: URL_SAFE_NO_PAD.encode(nonce_bytes),
            ciphertext: URL_SAFE_NO_PAD.encode(ciphertext),
            hint: mask_key_hint(plaintext),
        })
    }

    fn decrypt(&self, secret: &EncryptedSecret, aad: &[u8]) -> std::result::Result<String, ()> {
        if secret.v != ENVELOPE_VERSION {
            return Err(());
        }
        let nonce_vec = URL_SAFE_NO_PAD.decode(&secret.nonce).map_err(|_| ())?;
        if nonce_vec.len() != 12 {
            return Err(());
        }
        let ct = URL_SAFE_NO_PAD.decode(&secret.ciphertext).map_err(|_| ())?;
        let cipher = Aes256Gcm::new_from_slice(&self.bytes).map_err(|_| ())?;
        let plaintext = cipher
            .decrypt(Nonce::from_slice(&nonce_vec), Payload { msg: &ct, aad })
            .map_err(|_| ())?;
        String::from_utf8(plaintext).map_err(|_| ())
    }
}

/// Primary (encrypt + decrypt) and optional previous (decrypt-only) master keys.
#[derive(Debug, Clone, Default)]
pub struct MasterKeyRing {
    primary: Option<MasterKey>,
    previous: Option<MasterKey>,
}

impl MasterKeyRing {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn new(primary: Option<MasterKey>, previous: Option<MasterKey>) -> Result<Self> {
        if primary.is_none() && previous.is_some() {
            return Err(LlmSettingsError::InvalidMasterKey(format!(
                "{ENV_LLM_MASTER_KEY_PREVIOUS} cannot be set without {ENV_LLM_MASTER_KEY}"
            )));
        }
        Ok(Self { primary, previous })
    }

    /// Reads `VALERIE_LLM_MASTER_KEY` and optional `VALERIE_LLM_MASTER_KEY_PREVIOUS`.
    pub fn from_env() -> Result<Self> {
        Self::from_raw(
            std::env::var(ENV_LLM_MASTER_KEY).ok(),
            std::env::var(ENV_LLM_MASTER_KEY_PREVIOUS).ok(),
        )
    }

    pub fn from_raw(primary_raw: Option<String>, previous_raw: Option<String>) -> Result<Self> {
        let primary = primary_raw
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| MasterKey::parse(raw, ENV_LLM_MASTER_KEY))
            .transpose()?;
        let previous = previous_raw
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| MasterKey::parse(raw, ENV_LLM_MASTER_KEY_PREVIOUS))
            .transpose()?;
        Self::new(primary, previous)
    }

    pub fn has_primary(&self) -> bool {
        self.primary.is_some()
    }

    pub fn has_previous(&self) -> bool {
        self.previous.is_some()
    }

    pub fn primary_kid(&self) -> Option<String> {
        self.primary.as_ref().map(MasterKey::kid)
    }

    fn encrypt(&self, plaintext: &str, aad: &[u8]) -> Result<EncryptedSecret> {
        let key = self
            .primary
            .as_ref()
            .ok_or(LlmSettingsError::MasterKeyRequired)?;
        key.encrypt(plaintext, aad)
    }

    fn decrypt(&self, secret: &EncryptedSecret, aad: &[u8]) -> LoadedStoredKey {
        let hint = Some(secret.hint.clone());
        let key_id = (!secret.kid.is_empty()).then(|| secret.kid.clone());

        let Some(primary) = self.primary.as_ref() else {
            return LoadedStoredKey {
                state: LlmStoredKeyState::MasterKeyMissing,
                plaintext: None,
                hint,
                key_id,
            };
        };

        if let Ok(pt) = primary.decrypt(secret, aad) {
            return LoadedStoredKey {
                state: LlmStoredKeyState::Active,
                plaintext: Some(pt),
                hint,
                key_id,
            };
        }
        if let Some(previous) = self.previous.as_ref()
            && let Ok(pt) = previous.decrypt(secret, aad)
        {
            return LoadedStoredKey {
                state: LlmStoredKeyState::NeedsRotation,
                plaintext: Some(pt),
                hint,
                key_id,
            };
        }

        LoadedStoredKey {
            state: LlmStoredKeyState::DecryptFailed,
            plaintext: None,
            hint,
            key_id,
        }
    }
}

/// Decrypted (or degraded) state of one stored provider API key.
#[derive(Clone, Default)]
pub struct LoadedStoredKey {
    pub state: LlmStoredKeyState,
    pub plaintext: Option<String>,
    pub hint: Option<String>,
    pub key_id: Option<String>,
}

impl fmt::Debug for LoadedStoredKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedStoredKey")
            .field("state", &self.state)
            .field("has_plaintext", &self.plaintext.is_some())
            .field("hint", &self.hint)
            .field("key_id", &self.key_id)
            .finish()
    }
}

/// Hydrated settings loaded from `<warehouse>/settings/llm.json`.
#[derive(Debug, Clone)]
pub struct LoadedLlmSettings {
    pub cfg: LlmConfig,
    pub anthropic_key: LoadedStoredKey,
    pub google_key: LoadedStoredKey,
    pub updated_at: Option<Timestamp>,
    pub updated_by: Option<String>,
}

/// Summary returned by [`LlmSettingsStore::reencrypt`].
#[derive(Debug, Clone)]
pub struct ReencryptReport {
    pub loaded: LoadedLlmSettings,
    pub reencrypted_count: usize,
}

/// Summary returned by [`LlmSettingsStore::reset_keys`].
#[derive(Debug, Clone)]
pub struct ResetKeysReport {
    pub cleared_count: usize,
    pub existed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedSecret {
    v: u8,
    #[serde(default)]
    kid: String,
    nonce: String,
    ciphertext: String,
    hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LlmSettingsDoc {
    version: u8,
    anthropic_upstream: String,
    google_upstream: String,
    allowed_models: Vec<String>,
    #[serde(default)]
    role_models: SdlcRoleModels,
    max_tokens_cap: u64,
    session_idle_timeout_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anthropic_api_key: Option<EncryptedSecret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    google_api_key: Option<EncryptedSecret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_by: Option<String>,
}

impl Default for LlmSettingsDoc {
    fn default() -> Self {
        let cfg = LlmConfig::default();
        Self {
            version: DOC_VERSION,
            anthropic_upstream: cfg.upstream,
            google_upstream: cfg.google_upstream,
            allowed_models: cfg.allowed_models,
            role_models: cfg.role_models,
            max_tokens_cap: cfg.max_tokens_cap,
            session_idle_timeout_secs: cfg.session_idle_timeout_secs,
            anthropic_api_key: None,
            google_api_key: None,
            updated_at: None,
            updated_by: None,
        }
    }
}

/// Non-secret display hint for a saved API key (never reveals significant secret material).
pub fn mask_key_hint(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if secret.is_ascii() && chars.len() >= 20 {
        let prefix: String = chars[..4].iter().collect();
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        format!("{prefix}…{suffix}")
    } else if chars.len() >= 8 {
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        format!("••••{suffix}")
    } else {
        "••••".to_owned()
    }
}

/// Persistent store for `<warehouse>/settings/llm.json` backed by [`ObjectStore`].
pub struct LlmSettingsStore {
    store: ObjectStore,
    keys: MasterKeyRing,
    persistent: bool,
    /// Serializes read-modify-writes where `If-Match` is not enforced (memory, local disk).
    lock: Mutex<()>,
}

impl LlmSettingsStore {
    pub fn new(store: ObjectStore, keys: MasterKeyRing, persistent: bool) -> Self {
        Self {
            store,
            keys,
            persistent,
            lock: Mutex::new(()),
        }
    }

    /// Opens the settings store matching `cfg`: `<warehouse>/settings/` on S3 (RustFS), or an
    /// in-process memory store for [`CatalogConfig::Memory`].
    pub fn open(cfg: &CatalogConfig, keys: MasterKeyRing) -> Result<Self> {
        let persistent = !matches!(cfg, CatalogConfig::Memory);
        let store = ObjectStore::open_dir(cfg, SETTINGS_DIR)?;
        Ok(Self::new(store, keys, persistent))
    }

    pub fn memory(keys: MasterKeyRing) -> Self {
        Self::new(ObjectStore::memory(), keys, false)
    }

    pub fn on_disk(dir: &Path, keys: MasterKeyRing) -> Result<Self> {
        let store = ObjectStore::on_disk(dir)?;
        Ok(Self::new(store, keys, true))
    }

    pub fn key_ring(&self) -> &MasterKeyRing {
        &self.keys
    }

    pub fn is_persistent(&self) -> bool {
        self.persistent
    }

    /// Loads persisted settings if present. Never fails on missing or mismatched master keys:
    /// affected providers are returned with [`LlmStoredKeyState::MasterKeyMissing`] or
    /// [`LlmStoredKeyState::DecryptFailed`] so the backend can boot in degraded mode.
    pub async fn load(&self) -> Result<Option<LoadedLlmSettings>> {
        let Some(bytes) = self.store.get(LLM_SETTINGS_KEY).await? else {
            return Ok(None);
        };
        let doc: LlmSettingsDoc = serde_json::from_slice(&bytes)?;
        Ok(Some(self.hydrate(&doc)))
    }

    /// Validates, encrypts any newly supplied keys, and persists settings via CAS.
    pub async fn save(
        &self,
        req: &UpdateLlmSettingsRequest,
        updated_by: Option<String>,
    ) -> Result<LoadedLlmSettings> {
        let validated = validate_update(req)?;
        let new_anthropic = match &validated.anthropic_api_key {
            ApiKeyUpdate::Set { value } => Some(self.keys.encrypt(value, AAD_ANTHROPIC_KEY)?),
            ApiKeyUpdate::Keep | ApiKeyUpdate::Clear => None,
        };
        let new_google = match &validated.google_api_key {
            ApiKeyUpdate::Set { value } => Some(self.keys.encrypt(value, AAD_GOOGLE_KEY)?),
            ApiKeyUpdate::Keep | ApiKeyUpdate::Clear => None,
        };

        let doc = self
            .cas_write(|existing| {
                let mut next = existing.unwrap_or_default();
                next.version = DOC_VERSION;
                next.anthropic_upstream = validated.anthropic_upstream.clone();
                next.google_upstream = validated.google_upstream.clone();
                next.allowed_models = validated.allowed_models.clone();
                next.role_models = validated.role_models.clone();
                next.max_tokens_cap = validated.max_tokens_cap;
                next.session_idle_timeout_secs = validated.session_idle_timeout_secs;
                match &validated.anthropic_api_key {
                    ApiKeyUpdate::Keep => {}
                    ApiKeyUpdate::Set { .. } => next.anthropic_api_key = new_anthropic.clone(),
                    ApiKeyUpdate::Clear => next.anthropic_api_key = None,
                }
                match &validated.google_api_key {
                    ApiKeyUpdate::Keep => {}
                    ApiKeyUpdate::Set { .. } => next.google_api_key = new_google.clone(),
                    ApiKeyUpdate::Clear => next.google_api_key = None,
                }
                next.updated_at = Some(Timestamp::now().as_second());
                next.updated_by = updated_by.clone();
                Ok(next)
            })
            .await?;

        Ok(self.hydrate(&doc))
    }

    /// Re-encrypts all stored provider API keys using the current primary master key with fresh
    /// nonces and updated `kid`. Fails without modifying storage if any stored key cannot be
    /// decrypted by either `primary` or `previous`.
    pub async fn reencrypt(&self, updated_by: Option<String>) -> Result<ReencryptReport> {
        if !self.keys.has_primary() {
            return Err(LlmSettingsError::MasterKeyRequired);
        }
        let mut reencrypted_count = 0usize;
        let doc = self
            .cas_write(|existing| {
                let mut next = existing.unwrap_or_default();
                reencrypted_count = 0;
                if let Some(secret) = next.anthropic_api_key.as_ref() {
                    let loaded = self.keys.decrypt(secret, AAD_ANTHROPIC_KEY);
                    let pt =
                        loaded
                            .plaintext
                            .ok_or(LlmSettingsError::UndecryptableForRotation {
                                provider: "anthropic",
                            })?;
                    next.anthropic_api_key = Some(self.keys.encrypt(&pt, AAD_ANTHROPIC_KEY)?);
                    reencrypted_count += 1;
                }
                if let Some(secret) = next.google_api_key.as_ref() {
                    let loaded = self.keys.decrypt(secret, AAD_GOOGLE_KEY);
                    let pt = loaded
                        .plaintext
                        .ok_or(LlmSettingsError::UndecryptableForRotation { provider: "google" })?;
                    next.google_api_key = Some(self.keys.encrypt(&pt, AAD_GOOGLE_KEY)?);
                    reencrypted_count += 1;
                }
                if reencrypted_count > 0 {
                    next.updated_at = Some(Timestamp::now().as_second());
                    next.updated_by = updated_by.clone();
                }
                Ok(next)
            })
            .await?;

        Ok(ReencryptReport {
            loaded: self.hydrate(&doc),
            reencrypted_count,
        })
    }

    /// Clears all stored encrypted API keys from `llm.json` while preserving upstreams and policy.
    /// Works even when `VALERIE_LLM_MASTER_KEY` is missing or lost.
    pub async fn reset_keys(&self, updated_by: Option<String>) -> Result<ResetKeysReport> {
        let mut cleared_count = 0usize;
        let mut existed = false;
        let _ = self
            .cas_write(|existing| {
                let Some(mut next) = existing else {
                    existed = false;
                    cleared_count = 0;
                    return Ok(LlmSettingsDoc::default());
                };
                existed = true;
                cleared_count = usize::from(next.anthropic_api_key.take().is_some())
                    + usize::from(next.google_api_key.take().is_some());
                next.updated_at = Some(Timestamp::now().as_second());
                next.updated_by = updated_by.clone();
                Ok(next)
            })
            .await?;
        Ok(ResetKeysReport {
            cleared_count,
            existed,
        })
    }

    fn hydrate(&self, doc: &LlmSettingsDoc) -> LoadedLlmSettings {
        let anthropic_key = match &doc.anthropic_api_key {
            Some(secret) => self.keys.decrypt(secret, AAD_ANTHROPIC_KEY),
            None => LoadedStoredKey::default(),
        };
        let google_key = match &doc.google_api_key {
            Some(secret) => self.keys.decrypt(secret, AAD_GOOGLE_KEY),
            None => LoadedStoredKey::default(),
        };
        LoadedLlmSettings {
            cfg: LlmConfig {
                upstream: doc.anthropic_upstream.clone(),
                google_upstream: doc.google_upstream.clone(),
                allowed_models: doc.allowed_models.clone(),
                role_models: doc.role_models.clone(),
                max_tokens_cap: doc.max_tokens_cap,
                session_idle_timeout_secs: doc.session_idle_timeout_secs,
            },
            anthropic_key,
            google_key,
            updated_at: doc.updated_at.and_then(|s| Timestamp::from_second(s).ok()),
            updated_by: doc.updated_by.clone(),
        }
    }

    async fn cas_write<F>(&self, mut mutate: F) -> Result<LlmSettingsDoc>
    where
        F: FnMut(Option<LlmSettingsDoc>) -> Result<LlmSettingsDoc>,
    {
        let _guard = (!self.store.supports_if_match()).then_some(self.lock.lock().await);
        for _ in 0..CAS_ATTEMPTS {
            let current = self.store.get_with_etag(LLM_SETTINGS_KEY).await?;
            let (existing_doc, etag) = match current {
                Some((bytes, etag)) => (Some(serde_json::from_slice(&bytes)?), etag),
                None => (None, None),
            };
            let next = mutate(existing_doc)?;
            let bytes = serde_json::to_vec(&next)?;
            let written = if self.store.supports_if_match() {
                match etag.as_deref() {
                    Some(tag) => {
                        self.store
                            .put_if_match(LLM_SETTINGS_KEY, bytes, tag)
                            .await?
                    }
                    None => self.store.put_if_absent(LLM_SETTINGS_KEY, bytes).await?,
                }
            } else {
                self.store.put(LLM_SETTINGS_KEY, bytes).await?;
                true
            };
            if written {
                return Ok(next);
            }
        }
        Err(LlmSettingsError::Conflict)
    }
}

struct ValidatedUpdate {
    anthropic_upstream: String,
    anthropic_api_key: ApiKeyUpdate,
    google_upstream: String,
    google_api_key: ApiKeyUpdate,
    allowed_models: Vec<String>,
    role_models: SdlcRoleModels,
    max_tokens_cap: u64,
    session_idle_timeout_secs: u64,
}

fn validate_update(req: &UpdateLlmSettingsRequest) -> Result<ValidatedUpdate> {
    let anthropic_upstream = validate_upstream(&req.anthropic_upstream, "Anthropic")?;
    let google_upstream = validate_upstream(&req.google_upstream, "Google")?;
    let allowed_models = validate_allowed_models(&req.allowed_models)?;
    let role_models = validate_role_models(&req.role_models, &allowed_models)?;
    if req.max_tokens_cap == 0 || req.max_tokens_cap > MAX_TOKENS_CAP_LIMIT {
        return Err(LlmSettingsError::Invalid(format!(
            "max_tokens_cap must be between 1 and {MAX_TOKENS_CAP_LIMIT}"
        )));
    }
    if req.session_idle_timeout_secs < MIN_IDLE_TIMEOUT_SECS
        || req.session_idle_timeout_secs > MAX_IDLE_TIMEOUT_SECS
    {
        return Err(LlmSettingsError::Invalid(format!(
            "session_idle_timeout_secs must be between {MIN_IDLE_TIMEOUT_SECS} and {MAX_IDLE_TIMEOUT_SECS}"
        )));
    }
    let anthropic_api_key = validate_key_update(&req.anthropic_api_key, "Anthropic")?;
    let google_api_key = validate_key_update(&req.google_api_key, "Google")?;

    Ok(ValidatedUpdate {
        anthropic_upstream,
        anthropic_api_key,
        google_upstream,
        google_api_key,
        allowed_models,
        role_models,
        max_tokens_cap: req.max_tokens_cap,
        session_idle_timeout_secs: req.session_idle_timeout_secs,
    })
}

fn model_matches_allowed(model: &str, allowed_models: &[String]) -> bool {
    !model.is_empty()
        && allowed_models.iter().any(|p| match p.strip_suffix('*') {
            Some(prefix) => model.starts_with(prefix),
            None => model == p,
        })
}

fn validate_role_models(raw: &SdlcRoleModels, allowed_models: &[String]) -> Result<SdlcRoleModels> {
    let mut out = SdlcRoleModels::default();
    for (role, raw_model) in raw.iter() {
        let model = raw_model.trim();
        if model.is_empty() {
            return Err(LlmSettingsError::Invalid(format!(
                "governed model for SDLC role `{}` is required",
                role.as_str()
            )));
        }
        if model.chars().count() > MAX_MODEL_PATTERN_LEN || model.chars().any(char::is_whitespace) {
            return Err(LlmSettingsError::Invalid(format!(
                "governed model `{model}` for SDLC role `{}` is invalid",
                role.as_str()
            )));
        }
        if Vendor::of(model).is_none() {
            return Err(LlmSettingsError::Invalid(format!(
                "governed model `{model}` for SDLC role `{}` is not supported (use a `claude-*` or `gemini-*` model)",
                role.as_str()
            )));
        }
        if !model_matches_allowed(model, allowed_models) {
            return Err(LlmSettingsError::Invalid(format!(
                "governed model `{model}` for SDLC role `{}` is not permitted by allowed_models",
                role.as_str()
            )));
        }
        out.set_for(role, model.to_owned());
    }
    Ok(out)
}

fn validate_upstream(raw: &str, provider: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(LlmSettingsError::Invalid(format!(
            "{provider} upstream URL is required"
        )));
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| {
        LlmSettingsError::Invalid(format!(
            "{provider} upstream `{trimmed}` is not a valid URL"
        ))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(LlmSettingsError::Invalid(format!(
            "{provider} upstream must be an http:// or https:// URL with a host"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_allowed_models(raw: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        let pattern = item.trim();
        if pattern.is_empty() {
            continue;
        }
        if pattern.chars().count() > MAX_MODEL_PATTERN_LEN {
            return Err(LlmSettingsError::Invalid(format!(
                "model pattern `{pattern}` exceeds {MAX_MODEL_PATTERN_LEN} characters"
            )));
        }
        if pattern.chars().any(char::is_whitespace) {
            return Err(LlmSettingsError::Invalid(format!(
                "model pattern `{pattern}` must not contain whitespace"
            )));
        }
        if seen.insert(pattern.to_owned()) {
            out.push(pattern.to_owned());
        }
    }
    if out.is_empty() {
        return Err(LlmSettingsError::Invalid(
            "at least one allowed model pattern is required".into(),
        ));
    }
    Ok(out)
}

fn validate_key_update(update: &ApiKeyUpdate, provider: &str) -> Result<ApiKeyUpdate> {
    match update {
        ApiKeyUpdate::Keep => Ok(ApiKeyUpdate::Keep),
        ApiKeyUpdate::Clear => Ok(ApiKeyUpdate::Clear),
        ApiKeyUpdate::Set { value } => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(LlmSettingsError::Invalid(format!(
                    "{provider} API key cannot be empty when setting a new key"
                )));
            }
            Ok(ApiKeyUpdate::Set {
                value: trimmed.to_owned(),
            })
        }
    }
}

fn decode_hex_32(s: &str) -> Option<[u8; 32]> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (bytes[i * 2] as char).to_digit(16)? as u8;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)? as u8;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key(byte: u8) -> MasterKey {
        MasterKey::from_bytes([byte; 32])
    }

    fn base_update() -> UpdateLlmSettingsRequest {
        UpdateLlmSettingsRequest {
            anthropic_upstream: "https://api.anthropic.com".into(),
            anthropic_api_key: ApiKeyUpdate::Keep,
            google_upstream: "https://generativelanguage.googleapis.com".into(),
            google_api_key: ApiKeyUpdate::Keep,
            allowed_models: vec!["claude-*".into(), "gemini-*".into()],
            role_models: SdlcRoleModels::default(),
            max_tokens_cap: 64_000,
            session_idle_timeout_secs: 600,
        }
    }

    #[test]
    fn master_key_parses_hex_and_base64_and_rejects_invalid() {
        let raw = [0xab_u8; 32];
        let hex = hex_lower(&raw);
        let b64 = STANDARD.encode(raw);
        let b64_url = URL_SAFE_NO_PAD.encode(raw);

        let k1 = MasterKey::parse(&hex, ENV_LLM_MASTER_KEY).unwrap();
        let k2 = MasterKey::parse(&b64, ENV_LLM_MASTER_KEY).unwrap();
        let k3 = MasterKey::parse(&b64_url, ENV_LLM_MASTER_KEY).unwrap();
        assert_eq!(k1.kid(), k2.kid());
        assert_eq!(k2.kid(), k3.kid());
        assert_eq!(k1.kid().len(), 16);
        assert_eq!(format!("{k1:?}"), "MasterKey([REDACTED])");

        assert!(MasterKey::parse("too-short", ENV_LLM_MASTER_KEY).is_err());
        assert!(MasterKey::parse(&hex[..62], ENV_LLM_MASTER_KEY).is_err());
        assert!(
            MasterKeyRing::from_raw(None, Some(hex)).is_err(),
            "previous key without primary must fail"
        );
    }

    #[test]
    fn encryption_uses_unique_nonces_and_binds_aad() {
        let key = test_key(0x11);
        let a = key
            .encrypt("sk-ant-secret-1234567890", AAD_ANTHROPIC_KEY)
            .unwrap();
        let b = key
            .encrypt("sk-ant-secret-1234567890", AAD_ANTHROPIC_KEY)
            .unwrap();
        assert_ne!(a.nonce, b.nonce);
        assert_ne!(a.ciphertext, b.ciphertext);
        assert_eq!(a.kid, key.kid());
        assert_eq!(a.hint, "sk-a…7890");
        assert_eq!(
            key.decrypt(&a, AAD_ANTHROPIC_KEY).unwrap(),
            "sk-ant-secret-1234567890"
        );
        // Cross-field AAD mismatch must fail authentication.
        assert!(key.decrypt(&a, AAD_GOOGLE_KEY).is_err());
        // Tampered ciphertext must fail authentication.
        let mut tampered = a.clone();
        tampered.ciphertext.push('A');
        assert!(key.decrypt(&tampered, AAD_ANTHROPIC_KEY).is_err());
    }

    #[test]
    fn mask_key_hint_never_leaks_short_keys() {
        assert_eq!(mask_key_hint("short"), "••••");
        assert_eq!(mask_key_hint("1234567890"), "••••7890");
        assert_eq!(mask_key_hint("sk-ant-api03-abcdefghijkl"), "sk-a…ijkl");
    }

    #[tokio::test]
    async fn persist_degraded_recovery_and_rotation_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let key_v1 = test_key(0x11);
        let key_v2 = test_key(0x22);
        let wrong_key = test_key(0x99);

        // 1. Save settings + encrypted keys with key_v1.
        let store1 = LlmSettingsStore::on_disk(
            dir.path(),
            MasterKeyRing::new(Some(key_v1.clone()), None).unwrap(),
        )
        .unwrap();
        let mut req = base_update();
        req.anthropic_upstream = "https://proxy.internal/anthropic/".into();
        req.anthropic_api_key = ApiKeyUpdate::Set {
            value: "sk-ant-api03-supersecret9999".into(),
        };
        req.google_api_key = ApiKeyUpdate::Set {
            value: "AIzaSyExampleKey1234567890".into(),
        };
        req.max_tokens_cap = 32_000;
        let saved = store1
            .save(&req, Some("admin@example.com".into()))
            .await
            .unwrap();
        assert_eq!(saved.cfg.upstream, "https://proxy.internal/anthropic");
        assert_eq!(saved.anthropic_key.state, LlmStoredKeyState::Active);
        assert_eq!(
            saved.anthropic_key.plaintext.as_deref(),
            Some("sk-ant-api03-supersecret9999")
        );
        assert_eq!(saved.google_key.state, LlmStoredKeyState::Active);

        // Raw keys must never appear in llm.json on disk.
        let raw_file = std::fs::read_to_string(dir.path().join(LLM_SETTINGS_KEY)).unwrap();
        assert!(!raw_file.contains("supersecret9999"));
        assert!(!raw_file.contains("AIzaSyExampleKey1234567890"));

        // 2. Missing master key: boots in degraded mode, Keep preserves ciphertext!
        let missing_store = LlmSettingsStore::on_disk(dir.path(), MasterKeyRing::empty()).unwrap();
        let loaded = missing_store.load().await.unwrap().unwrap();
        assert_eq!(loaded.cfg.max_tokens_cap, 32_000);
        assert_eq!(
            loaded.anthropic_key.state,
            LlmStoredKeyState::MasterKeyMissing
        );
        assert!(loaded.anthropic_key.plaintext.is_none());
        assert_eq!(loaded.anthropic_key.hint.as_deref(), Some("sk-a…9999"));

        // Saving non-secret settings with Keep leaves ciphertext intact.
        let mut edit = base_update();
        edit.max_tokens_cap = 48_000;
        missing_store.save(&edit, None).await.unwrap();
        // Attempting to Set without master key is rejected.
        let mut bad = edit.clone();
        bad.anthropic_api_key = ApiKeyUpdate::Set {
            value: "new-key".into(),
        };
        assert!(matches!(
            missing_store.save(&bad, None).await,
            Err(LlmSettingsError::MasterKeyRequired)
        ));

        // Restoring key_v1 recovers both secrets intact alongside the updated cap!
        let restored = LlmSettingsStore::on_disk(
            dir.path(),
            MasterKeyRing::new(Some(key_v1.clone()), None).unwrap(),
        )
        .unwrap()
        .load()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(restored.cfg.max_tokens_cap, 48_000);
        assert_eq!(restored.anthropic_key.state, LlmStoredKeyState::Active);
        assert_eq!(
            restored.anthropic_key.plaintext.as_deref(),
            Some("sk-ant-api03-supersecret9999")
        );

        // 3. Wrong master key: degraded DecryptFailed state.
        let wrong_store = LlmSettingsStore::on_disk(
            dir.path(),
            MasterKeyRing::new(Some(wrong_key), None).unwrap(),
        )
        .unwrap();
        let failed = wrong_store.load().await.unwrap().unwrap();
        assert_eq!(failed.anthropic_key.state, LlmStoredKeyState::DecryptFailed);
        assert!(failed.anthropic_key.plaintext.is_none());

        // 4. Zero-downtime rotation: primary=key_v2, previous=key_v1.
        let rot_store = LlmSettingsStore::on_disk(
            dir.path(),
            MasterKeyRing::new(Some(key_v2.clone()), Some(key_v1.clone())).unwrap(),
        )
        .unwrap();
        let pre_rot = rot_store.load().await.unwrap().unwrap();
        assert_eq!(
            pre_rot.anthropic_key.state,
            LlmStoredKeyState::NeedsRotation
        );
        assert_eq!(
            pre_rot.anthropic_key.plaintext.as_deref(),
            Some("sk-ant-api03-supersecret9999")
        );

        let report = rot_store
            .reencrypt(Some("admin@example.com".into()))
            .await
            .unwrap();
        assert_eq!(report.reencrypted_count, 2);
        assert_eq!(report.loaded.anthropic_key.state, LlmStoredKeyState::Active);
        assert_eq!(
            report.loaded.anthropic_key.key_id.as_deref(),
            Some(key_v2.kid().as_str())
        );

        // Removing key_v1 completely: key_v2 alone decrypts as Active.
        let v2_only =
            LlmSettingsStore::on_disk(dir.path(), MasterKeyRing::new(Some(key_v2), None).unwrap())
                .unwrap();
        let post_rot = v2_only.load().await.unwrap().unwrap();
        assert_eq!(post_rot.anthropic_key.state, LlmStoredKeyState::Active);
        assert_eq!(
            post_rot.anthropic_key.plaintext.as_deref(),
            Some("sk-ant-api03-supersecret9999")
        );

        // 5. Break-glass reset_keys works even without any master key, preserving policy.
        let reset = LlmSettingsStore::on_disk(dir.path(), MasterKeyRing::empty())
            .unwrap()
            .reset_keys(Some("cli-operator".into()))
            .await
            .unwrap();
        assert!(reset.existed);
        assert_eq!(reset.cleared_count, 2);

        let after_reset = v2_only.load().await.unwrap().unwrap();
        assert_eq!(after_reset.cfg.max_tokens_cap, 48_000);
        assert_eq!(after_reset.anthropic_key.state, LlmStoredKeyState::None);
        assert_eq!(after_reset.google_key.state, LlmStoredKeyState::None);
    }

    #[tokio::test]
    async fn validation_rejects_bad_inputs() {
        let store = LlmSettingsStore::memory(MasterKeyRing::empty());

        let mut bad_url = base_update();
        bad_url.anthropic_upstream = "ftp://example.com".into();
        assert!(matches!(
            store.save(&bad_url, None).await,
            Err(LlmSettingsError::Invalid(_))
        ));

        let mut empty_models = base_update();
        empty_models.allowed_models = vec!["   ".into()];
        assert!(matches!(
            store.save(&empty_models, None).await,
            Err(LlmSettingsError::Invalid(_))
        ));

        let mut zero_cap = base_update();
        zero_cap.max_tokens_cap = 0;
        assert!(matches!(
            store.save(&zero_cap, None).await,
            Err(LlmSettingsError::Invalid(_))
        ));

        let mut short_idle = base_update();
        short_idle.session_idle_timeout_secs = 30;
        assert!(matches!(
            store.save(&short_idle, None).await,
            Err(LlmSettingsError::Invalid(_))
        ));
    }
}
