// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Built-in accounts: users, CLI tokens and one-time login codes stored as objects in RustFS
//! (`<warehouse>/auth/`), or in memory when `[storage] catalog = "memory"`.
//!
//! ```text
//! users/<sha256(email)>.json                     account record (argon2id hash, disabled, generation)
//! tokens/<sha256(token)>.json                    CLI token (expiry, last_used_at, revoked, generation)
//! user_tokens/<sha256(email)>/<sha256(token)>    per-user token index marker
//! codes/<sha256(code)>.json                      single-use PKCE login code
//! ```
//!
//! - Passwords are argon2id hashes. Unknown emails still pay for one hash verification, so
//!   timing doesn't reveal which accounts exist.
//! - Tokens and codes are random 256-bit values; only their SHA-256 is stored.
//! - A login code is single-use, lives 60 s, and is bound to the PKCE challenge and the
//!   loopback port of the CLI that started the login (RFC 7636, RFC 8252).
//! - Uniqueness (`add_user`) relies on `If-None-Match: *`. Updates and single-use code redemption
//!   use `If-Match` on the object's ETag on S3/RustFS, and an in-process lock on stores without
//!   `If-Match` (memory, local disk).

pub mod limiter;
pub mod secret;

use std::path::Path;
use std::time::Duration;

use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use futures::future::try_join_all;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use valerie_storage::{CatalogConfig, ObjectError, ObjectStore};
use valerie_types::{
    Organization, Permission, Role, SdlcRole, UserProfile, UserSummary, slugify_organization,
};

pub use limiter::LoginLimiter;

/// Folder under the warehouse root that holds accounts, tokens and login codes.
pub const AUTH_DIR: &str = "auth";

const USERS_PREFIX: &str = "users/";
const USERS_INIT_MARKER: &str = "users/.initialized";
const ORG_KEY: &str = "organization.json";
const CODE_TTL: Duration = Duration::from_secs(60);
pub const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(90 * 24 * 3600);
/// Maximum retries for a compare-and-swap update against S3/RustFS before giving up.
const CAS_ATTEMPTS: usize = 8;

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error(transparent)]
    Storage(#[from] ObjectError),
    #[error("corrupt auth object: {0}")]
    Codec(#[from] serde_json::Error),
    #[error("concurrent update to {0}; retry exhausted")]
    Conflict(String),
    #[error("{0} already has an account")]
    AlreadyExists(String),
    #[error("initial admin setup is already complete")]
    AlreadyInitialized,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("password hashing failed: {0}")]
    Hash(String),
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T, E = AuthError> = std::result::Result<T, E>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct User {
    pub email: String,
    pub name: String,
    pub disabled: bool,
    pub role: Role,
    pub sdlc_role: SdlcRole,
    pub created_at: Timestamp,
}

impl From<User> for UserSummary {
    fn from(u: User) -> Self {
        Self {
            email: u.email,
            name: u.name,
            role: u.role,
            sdlc_role: u.sdlc_role,
            disabled: u.disabled,
            created_at: u.created_at,
        }
    }
}

/// Result of an idempotent [`AuthStore::init_admin`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitAdminOutcome {
    Created(User),
    AlreadyExists(User),
}

#[derive(Debug, Clone, Serialize)]
pub struct TokenInfo {
    pub label: String,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
    pub revoked: bool,
}

/// Who a request is from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// The shared `VALERIE_API_TOKEN` (operators, services).
    Admin,
    /// A logged-in user.
    User(User),
    /// Auth is off: no admin token and no accounts (local development only).
    Anonymous,
}

impl Principal {
    /// The run `actor` this caller is recorded as.
    pub fn actor(&self) -> Option<String> {
        match self {
            Self::User(u) => Some(u.email.clone()),
            _ => None,
        }
    }

    /// Whether this caller may act on a session recorded with `actor`.
    pub fn may_use(&self, actor: Option<&str>) -> bool {
        match self {
            Self::Admin | Self::Anonymous => true,
            Self::User(u) => actor == Some(u.email.as_str()),
        }
    }

    /// Effective RBAC role (`admin > head > lead > member`).
    pub fn role(&self) -> Role {
        match self {
            Self::Admin | Self::Anonymous => Role::Admin,
            Self::User(u) => u.role,
        }
    }

    /// Assigned Core SDLC Role (`architect`, `developer`, `reviewer`, `security`, `qa`, `devops`).
    /// Used by the model gateway to resolve the dashboard-governed LLM model for CLI sessions.
    pub fn sdlc_role(&self) -> SdlcRole {
        match self {
            Self::User(u) => u.sdlc_role,
            Self::Admin | Self::Anonymous => SdlcRole::Developer,
        }
    }

    pub fn has_permission(&self, perm: Permission) -> bool {
        self.role().has_permission(perm)
    }

    /// Authoritative user profile and permissions serialized into `x-csrf-token`.
    pub fn profile(&self) -> UserProfile {
        match self {
            Self::User(u) => {
                UserProfile::for_role(Some(u.email.clone()), Some(u.name.clone()), u.role)
                    .with_sdlc_role(u.sdlc_role)
            }
            Self::Admin | Self::Anonymous => UserProfile::for_role(None, None, Role::Admin),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OrgDoc {
    name: String,
    slug: String,
    created_at: i64,
}

impl OrgDoc {
    fn to_org(&self) -> Organization {
        Organization {
            name: self.name.clone(),
            slug: self.slug.clone(),
            created_at: ts(self.created_at),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UserDoc {
    email: String,
    name: String,
    password_hash: String,
    disabled: bool,
    created_at: i64,
    #[serde(default)]
    role: Role,
    #[serde(default)]
    sdlc_role: SdlcRole,
    /// Incremented whenever all of the user's tokens are revoked (disable, password reset,
    /// `tokens revoke`). Any token whose `generation < token_generation` is treated as revoked
    /// immediately, even before its own object is updated.
    #[serde(default)]
    token_generation: u64,
}

impl UserDoc {
    fn to_user(&self) -> User {
        User {
            email: self.email.clone(),
            name: self.name.clone(),
            disabled: self.disabled,
            role: self.role,
            sdlc_role: self.sdlc_role,
            created_at: ts(self.created_at),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenDoc {
    email: String,
    label: String,
    created_at: i64,
    expires_at: i64,
    #[serde(default)]
    last_used_at: Option<i64>,
    #[serde(default)]
    revoked: bool,
    #[serde(default)]
    generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodeDoc {
    email: String,
    challenge: String,
    port: u16,
    expires_at: i64,
    #[serde(default)]
    used: bool,
    /// Unique per redemption attempt so an S3 retry after a dropped response only matches our
    /// own write, never another concurrent caller's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    redeemed_by: Option<String>,
}

enum CasAction<R> {
    /// Persist the modified document and return `R` once the conditional write succeeds.
    Write(R),
    /// Leave the object untouched and return `R` immediately.
    Keep(R),
}

fn now() -> i64 {
    Timestamp::now().as_second()
}

fn ts(secs: i64) -> Timestamp {
    Timestamp::from_second(secs).unwrap_or_default()
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(value)?)
}

fn decode<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(bytes)?)
}

fn user_key(email: &str) -> String {
    format!("{USERS_PREFIX}{}.json", secret::sha256_hex(email))
}

fn token_key(hash: &str) -> String {
    format!("tokens/{hash}.json")
}

fn user_tokens_prefix(email: &str) -> String {
    format!("user_tokens/{}/", secret::sha256_hex(email))
}

fn user_token_key(email: &str, token_hash: &str) -> String {
    format!("{}{token_hash}", user_tokens_prefix(email))
}

fn code_key(hash: &str) -> String {
    format!("codes/{hash}.json")
}

/// An argon2id PHC string with a random salt (generated by argon2 from the OS RNG).
pub fn hash_password(password: &str) -> Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| AuthError::Hash(e.to_string()))
}

async fn hash_password_async(password: String) -> Result<String> {
    tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|e| AuthError::Io(std::io::Error::other(e)))?
}

/// Checks `password` against a stored PHC string, which carries its own parameters. A malformed
/// hash is a mismatch.
fn verify_password(password: &str, hash: &str) -> bool {
    Argon2::default()
        .verify_password(password.as_bytes(), hash)
        .is_ok()
}

/// Normalized email: trimmed and lowercased, with a minimal shape check.
pub fn normalize_email(email: &str) -> Result<String> {
    let e = email.trim().to_lowercase();
    let valid = e.len() <= 254
        && e.split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'))
        && !e.contains(char::is_whitespace);
    if valid {
        Ok(e)
    } else {
        Err(AuthError::Invalid(format!(
            "`{email}` is not an email address"
        )))
    }
}

pub fn check_password_strength(password: &str) -> Result<()> {
    if password.chars().count() < 12 {
        return Err(AuthError::Invalid(
            "passwords must be at least 12 characters".into(),
        ));
    }
    Ok(())
}

/// Validates and normalizes an organization display name (1..=100 chars).
pub fn normalize_org_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(AuthError::Invalid(
            "an organization name is required".into(),
        ));
    }
    if trimmed.chars().count() > 100 {
        return Err(AuthError::Invalid(
            "organization name must be at most 100 characters".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates an explicit organization slug, or derives one from `fallback_name` when omitted.
pub fn normalize_org_slug(slug: Option<&str>, fallback_name: &str) -> Result<String> {
    let explicit = slug.map(str::trim).filter(|s| !s.is_empty());
    let candidate = match explicit {
        Some(raw) => raw.to_ascii_lowercase(),
        None => {
            let derived = slugify_organization(fallback_name);
            if derived.is_empty() {
                "default".to_owned()
            } else {
                derived
            }
        }
    };
    let valid = (1..=64).contains(&candidate.len())
        && !candidate.starts_with('-')
        && !candidate.ends_with('-')
        && !candidate.contains("--")
        && candidate
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid {
        Ok(candidate)
    } else {
        Err(AuthError::Invalid(
            "organization slug must use lowercase letters, numbers, and single hyphens (1-64 chars)"
                .into(),
        ))
    }
}

pub struct AuthStore {
    store: ObjectStore,
    /// Verified for unknown emails, so a miss costs as much as a wrong password.
    dummy_hash: String,
    /// Serializes read-modify-writes where `If-Match` is not enforced (memory, local disk).
    lock: Mutex<()>,
}

impl AuthStore {
    /// Builds an account store backed by `store`.
    pub async fn new(store: ObjectStore) -> Result<Self> {
        let dummy_hash = hash_password_async("dummy password for timing".to_owned()).await?;
        Ok(Self {
            store,
            dummy_hash,
            lock: Mutex::new(()),
        })
    }

    /// Opens the account store matching `cfg`: `<warehouse>/auth/` on S3 (RustFS), or an
    /// in-process memory store for [`CatalogConfig::Memory`].
    pub async fn open(cfg: &CatalogConfig) -> Result<Self> {
        let store = ObjectStore::open_dir(cfg, AUTH_DIR)?;
        Self::new(store).await
    }

    /// An in-memory store, for tests and `catalog = "memory"`.
    pub async fn memory() -> Result<Self> {
        Self::new(ObjectStore::memory()).await
    }

    /// Objects in `dir` on local disk, for restart tests without RustFS.
    pub async fn on_disk(dir: &Path) -> Result<Self> {
        let store = ObjectStore::on_disk(dir)?;
        Self::new(store).await
    }

    async fn get_user_doc(&self, email: &str) -> Result<Option<UserDoc>> {
        let Some(bytes) = self.store.get(&user_key(email)).await? else {
            return Ok(None);
        };
        Ok(Some(decode(&bytes)?))
    }

    async fn user_token_hashes(&self, email: &str) -> Result<Vec<String>> {
        let prefix = user_tokens_prefix(email);
        let keys = self.store.list(&prefix, false).await?;
        Ok(keys
            .into_iter()
            .filter_map(|k| k.strip_prefix(&prefix).map(str::to_owned))
            .filter(|name| !name.is_empty() && !name.contains('/'))
            .collect())
    }

    /// Atomically reads, transforms and writes back an existing JSON object at `key`. Returns
    /// `Ok(None)` when `key` does not exist.
    async fn cas_update<T, F, R>(&self, key: &str, mut f: F) -> Result<Option<R>>
    where
        T: Serialize + for<'de> Deserialize<'de>,
        F: FnMut(&mut T) -> CasAction<R>,
    {
        if self.store.supports_if_match() {
            for attempt in 0..CAS_ATTEMPTS {
                let Some((bytes, etag)) = self.store.get_with_etag(key).await? else {
                    return Ok(None);
                };
                let mut doc: T = decode(&bytes)?;
                let out = match f(&mut doc) {
                    CasAction::Keep(r) => return Ok(Some(r)),
                    CasAction::Write(r) => r,
                };
                let etag = etag.ok_or_else(|| {
                    AuthError::Io(std::io::Error::other(format!("missing ETag for {key}")))
                })?;
                if self.store.put_if_match(key, encode(&doc)?, &etag).await? {
                    return Ok(Some(out));
                }
                if attempt + 1 < CAS_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(10 << attempt.min(5))).await;
                }
            }
            Err(AuthError::Conflict(key.to_owned()))
        } else {
            let _guard = self.lock.lock().await;
            let Some(bytes) = self.store.get(key).await? else {
                return Ok(None);
            };
            let mut doc: T = decode(&bytes)?;
            let out = match f(&mut doc) {
                CasAction::Keep(r) => return Ok(Some(r)),
                CasAction::Write(r) => r,
            };
            self.store.put(key, encode(&doc)?).await?;
            Ok(Some(out))
        }
    }

    /// Marks every token of `email` with `generation < min_gen` as `revoked = true`. Returns the
    /// number of tokens that were newly revoked by the transition to `min_gen`.
    async fn mark_tokens_revoked(&self, email: &str, min_gen: u64) -> Result<u64> {
        let hashes = self.user_token_hashes(email).await?;
        let results = try_join_all(hashes.into_iter().map(|hash| {
            let key = token_key(&hash);
            async move {
                let counted = self
                    .cas_update::<TokenDoc, _, _>(&key, |doc| {
                        if doc.revoked || doc.generation >= min_gen {
                            CasAction::Keep(false)
                        } else {
                            let newly_revoked = doc.generation.saturating_add(1) == min_gen;
                            doc.revoked = true;
                            CasAction::Write(newly_revoked)
                        }
                    })
                    .await?;
                Ok::<bool, AuthError>(counted.unwrap_or(false))
            }
        }))
        .await?;
        Ok(results.into_iter().filter(|&b| b).count() as u64)
    }

    /// Atomically marks a login code as spent, returning it only to the single caller that spent
    /// it. Concurrent attempts lose the `If-Match` race (or wait on the local lock) and get `None`.
    async fn spend_code(&self, key: &str) -> Result<Option<CodeDoc>> {
        let attempt_id = secret::random_verifier();
        if self.store.supports_if_match() {
            let Some((bytes, etag)) = self.store.get_with_etag(key).await? else {
                return Ok(None);
            };
            let mut doc: CodeDoc = decode(&bytes)?;
            if doc.used {
                return Ok(None);
            }
            let etag = etag.ok_or_else(|| {
                AuthError::Io(std::io::Error::other(format!("missing ETag for {key}")))
            })?;
            doc.used = true;
            doc.redeemed_by = Some(attempt_id);
            let swapped = self.store.put_if_match(key, encode(&doc)?, &etag).await?;
            Ok(swapped.then_some(doc))
        } else {
            let _guard = self.lock.lock().await;
            let Some(bytes) = self.store.get(key).await? else {
                return Ok(None);
            };
            let mut doc: CodeDoc = decode(&bytes)?;
            if doc.used {
                return Ok(None);
            }
            doc.used = true;
            doc.redeemed_by = Some(attempt_id);
            self.store.put(key, encode(&doc)?).await?;
            Ok(Some(doc))
        }
    }

    /// Records `last_used_at` on a live token with a single conditional write. If another writer
    /// modified the token concurrently (e.g. a revocation or another request), skips the write so
    /// a stale touch can never un-revoke a token.
    async fn touch_token(&self, key: &str, ts_now: i64) -> Result<()> {
        if self.store.supports_if_match() {
            let Some((bytes, etag)) = self.store.get_with_etag(key).await? else {
                return Ok(());
            };
            let mut doc: TokenDoc = decode(&bytes)?;
            if doc.revoked || doc.last_used_at.is_some_and(|t| t >= ts_now - 60) {
                return Ok(());
            }
            if let Some(etag) = etag {
                doc.last_used_at = Some(ts_now);
                let _ = self.store.put_if_match(key, encode(&doc)?, &etag).await?;
            }
        } else {
            let _guard = self.lock.lock().await;
            let Some(bytes) = self.store.get(key).await? else {
                return Ok(());
            };
            let mut doc: TokenDoc = decode(&bytes)?;
            if doc.revoked || doc.last_used_at.is_some_and(|t| t >= ts_now - 60) {
                return Ok(());
            }
            doc.last_used_at = Some(ts_now);
            self.store.put(key, encode(&doc)?).await?;
        }
        Ok(())
    }

    pub async fn has_users(&self) -> Result<bool> {
        let keys = self.store.list(USERS_PREFIX, false).await?;
        Ok(keys.iter().any(|k| k.ends_with(".json")))
    }

    pub async fn add_user(&self, email: &str, name: &str, password: &str) -> Result<User> {
        self.add_user_with_role(email, name, password, Role::Member)
            .await
    }

    pub async fn add_user_with_role(
        &self,
        email: &str,
        name: &str,
        password: &str,
        role: Role,
    ) -> Result<User> {
        self.add_user_with_roles(email, name, password, role, SdlcRole::Developer)
            .await
    }

    pub async fn add_user_with_roles(
        &self,
        email: &str,
        name: &str,
        password: &str,
        role: Role,
        sdlc_role: SdlcRole,
    ) -> Result<User> {
        let email = normalize_email(email)?;
        check_password_strength(password)?;
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err(AuthError::Invalid("a name is required".into()));
        }
        let password_hash = hash_password_async(password.to_owned()).await?;
        let doc = UserDoc {
            email: email.clone(),
            name,
            password_hash,
            disabled: false,
            created_at: now(),
            role,
            sdlc_role,
            token_generation: 0,
        };
        let key = user_key(&email);
        if !self.store.put_if_absent(&key, encode(&doc)?).await? {
            return Err(AuthError::AlreadyExists(email));
        }
        Ok(doc.to_user())
    }

    /// Ensures an administrator account exists for `email` (idempotent). If an account already
    /// exists for `email`, leaves its password, role, name and status untouched and returns
    /// [`InitAdminOutcome::AlreadyExists`].
    pub async fn init_admin(
        &self,
        email: &str,
        name: &str,
        password: &str,
    ) -> Result<InitAdminOutcome> {
        let email = normalize_email(email)?;
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err(AuthError::Invalid("a name is required".into()));
        }
        check_password_strength(password)?;
        if let Some(existing) = self.get_user_doc(&email).await? {
            return Ok(InitAdminOutcome::AlreadyExists(existing.to_user()));
        }
        match self
            .add_user_with_role(&email, &name, password, Role::Admin)
            .await
        {
            Ok(user) => {
                let _ = self
                    .store
                    .put_if_absent(USERS_INIT_MARKER, b"{}".to_vec())
                    .await;
                Ok(InitAdminOutcome::Created(user))
            }
            Err(AuthError::AlreadyExists(_)) => {
                let existing = self
                    .get_user_doc(&email)
                    .await?
                    .ok_or_else(|| AuthError::Conflict(user_key(&email)))?;
                Ok(InitAdminOutcome::AlreadyExists(existing.to_user()))
            }
            Err(e) => Err(e),
        }
    }

    /// Reads organization metadata, if configured.
    pub async fn organization(&self) -> Result<Option<Organization>> {
        let Some(bytes) = self.store.get(ORG_KEY).await? else {
            return Ok(None);
        };
        let doc: OrgDoc = decode(&bytes)?;
        Ok(Some(doc.to_org()))
    }

    /// Initializes organization metadata if it does not already exist (idempotent). Returns the
    /// stored organization and whether it was newly created.
    pub async fn init_organization(
        &self,
        name: &str,
        slug: Option<&str>,
    ) -> Result<(Organization, bool)> {
        let name = normalize_org_name(name)?;
        let slug = normalize_org_slug(slug, &name)?;
        if let Some(existing) = self.organization().await? {
            return Ok((existing, false));
        }
        let doc = OrgDoc {
            name,
            slug,
            created_at: now(),
        };
        if self.store.put_if_absent(ORG_KEY, encode(&doc)?).await? {
            return Ok((doc.to_org(), true));
        }
        let existing = self
            .organization()
            .await?
            .ok_or_else(|| AuthError::Conflict(ORG_KEY.to_owned()))?;
        Ok((existing, false))
    }

    /// Atomically initializes the organization and creates the very first account as
    /// [`Role::Admin`]. Refuses with [`AuthError::AlreadyInitialized`] once any account exists or
    /// another concurrent setup claims initialization first.
    pub async fn init_first_admin_and_org(
        &self,
        org_name: &str,
        org_slug: Option<&str>,
        email: &str,
        name: &str,
        password: &str,
    ) -> Result<(User, Organization)> {
        let org_name = normalize_org_name(org_name)?;
        let org_slug = normalize_org_slug(org_slug, &org_name)?;
        let email = normalize_email(email)?;
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err(AuthError::Invalid("a name is required".into()));
        }
        check_password_strength(password)?;
        if self.has_users().await? {
            return Err(AuthError::AlreadyInitialized);
        }
        let password_hash = hash_password_async(password.to_owned()).await?;
        let claimed = self
            .store
            .put_if_absent(USERS_INIT_MARKER, b"{}".to_vec())
            .await?;
        if !claimed || self.has_users().await? {
            return Err(AuthError::AlreadyInitialized);
        }
        let ts_now = now();
        let org_doc = OrgDoc {
            name: org_name,
            slug: org_slug,
            created_at: ts_now,
        };
        let org = if self.store.put_if_absent(ORG_KEY, encode(&org_doc)?).await? {
            org_doc.to_org()
        } else {
            self.organization()
                .await?
                .unwrap_or_else(|| org_doc.to_org())
        };
        let doc = UserDoc {
            email: email.clone(),
            name,
            password_hash,
            disabled: false,
            created_at: ts_now,
            role: Role::Admin,
            sdlc_role: SdlcRole::Developer,
            token_generation: 0,
        };
        let key = user_key(&email);
        if !self.store.put_if_absent(&key, encode(&doc)?).await? {
            return Err(AuthError::AlreadyInitialized);
        }
        Ok((doc.to_user(), org))
    }

    /// Fetches a single user account by email.
    pub async fn get_user(&self, email: &str) -> Result<Option<User>> {
        let email = normalize_email(email)?;
        Ok(self.get_user_doc(&email).await?.map(|d| d.to_user()))
    }

    /// Atomically updates an account's name, RBAC role, Core SDLC Role, and/or disabled state.
    /// Disabling also revokes all of the user's tokens. Returns `Ok(None)` for an unknown email.
    pub async fn update_user(
        &self,
        email: &str,
        name: Option<&str>,
        role: Option<Role>,
        sdlc_role: Option<SdlcRole>,
        disabled: Option<bool>,
    ) -> Result<Option<User>> {
        let email = normalize_email(email)?;
        let cleaned_name = match name {
            Some(raw) => {
                let trimmed = raw.trim().to_owned();
                if trimmed.is_empty() {
                    return Err(AuthError::Invalid("a name is required".into()));
                }
                Some(trimmed)
            }
            None => None,
        };
        let key = user_key(&email);
        let updated = self
            .cas_update::<UserDoc, _, _>(&key, |doc| {
                let mut revoke_gen = None;
                if let Some(ref n) = cleaned_name {
                    doc.name = n.clone();
                }
                if let Some(r) = role {
                    doc.role = r;
                }
                if let Some(sr) = sdlc_role {
                    doc.sdlc_role = sr;
                }
                if let Some(d) = disabled {
                    let newly_disabled = d && !doc.disabled;
                    doc.disabled = d;
                    if newly_disabled {
                        doc.token_generation = doc.token_generation.saturating_add(1);
                        revoke_gen = Some(doc.token_generation);
                    }
                }
                CasAction::Write((doc.to_user(), revoke_gen))
            })
            .await?;
        let Some((user, revoke_gen)) = updated else {
            return Ok(None);
        };
        if let Some(new_gen) = revoke_gen {
            self.mark_tokens_revoked(&email, new_gen).await?;
        }
        Ok(Some(user))
    }

    /// Updates an account's Core SDLC Role. Returns false for an unknown email.
    pub async fn set_sdlc_role(&self, email: &str, sdlc_role: SdlcRole) -> Result<bool> {
        let email = normalize_email(email)?;
        let key = user_key(&email);
        let updated = self
            .cas_update::<UserDoc, _, _>(&key, |doc| {
                doc.sdlc_role = sdlc_role;
                CasAction::Write(())
            })
            .await?;
        Ok(updated.is_some())
    }

    /// Updates an account's RBAC role. Returns false for an unknown email.
    pub async fn set_role(&self, email: &str, role: Role) -> Result<bool> {
        let email = normalize_email(email)?;
        let key = user_key(&email);
        let updated = self
            .cas_update::<UserDoc, _, _>(&key, |doc| {
                doc.role = role;
                CasAction::Write(())
            })
            .await?;
        Ok(updated.is_some())
    }

    pub async fn list_users(&self) -> Result<Vec<User>> {
        let keys = self.store.list(USERS_PREFIX, false).await?;
        let docs = try_join_all(keys.into_iter().filter(|k| k.ends_with(".json")).map(
            |key| async move {
                let Some(bytes) = self.store.get(&key).await? else {
                    return Ok(None);
                };
                let doc: UserDoc = decode(&bytes)?;
                Ok::<Option<User>, AuthError>(Some(doc.to_user()))
            },
        ))
        .await?;
        let mut users: Vec<User> = docs.into_iter().flatten().collect();
        users.sort_by(|a, b| a.email.cmp(&b.email));
        Ok(users)
    }

    /// Disabling also revokes the user's tokens. Returns false for an unknown email.
    pub async fn set_disabled(&self, email: &str, disabled: bool) -> Result<bool> {
        let email = normalize_email(email)?;
        let key = user_key(&email);
        let updated = self
            .cas_update::<UserDoc, _, _>(&key, |doc| {
                doc.disabled = disabled;
                if disabled {
                    doc.token_generation = doc.token_generation.saturating_add(1);
                }
                CasAction::Write(doc.token_generation)
            })
            .await?;
        let Some(new_gen) = updated else {
            return Ok(false);
        };
        if disabled {
            self.mark_tokens_revoked(&email, new_gen).await?;
        }
        Ok(true)
    }

    /// Also revokes the user's tokens, so a reset logs every device out.
    pub async fn set_password(&self, email: &str, password: &str) -> Result<bool> {
        let email = normalize_email(email)?;
        check_password_strength(password)?;
        let hash = hash_password_async(password.to_owned()).await?;
        let key = user_key(&email);
        let updated = self
            .cas_update::<UserDoc, _, _>(&key, |doc| {
                doc.password_hash = hash.clone();
                doc.token_generation = doc.token_generation.saturating_add(1);
                CasAction::Write(doc.token_generation)
            })
            .await?;
        let Some(new_gen) = updated else {
            return Ok(false);
        };
        self.mark_tokens_revoked(&email, new_gen).await?;
        Ok(true)
    }

    /// The user, if `password` is theirs and the account is enabled.
    pub async fn check_password(&self, email: &str, password: &str) -> Result<Option<User>> {
        let password = password.to_owned();
        let dummy = self.dummy_hash.clone();
        let Ok(email) = normalize_email(email) else {
            tokio::task::spawn_blocking(move || verify_password(&password, &dummy))
                .await
                .map_err(|e| AuthError::Io(std::io::Error::other(e)))?;
            return Ok(None);
        };
        let doc = self.get_user_doc(&email).await?;
        tokio::task::spawn_blocking(move || match doc {
            Some(doc) => {
                let ok = verify_password(&password, &doc.password_hash) && !doc.disabled;
                Ok(ok.then(|| doc.to_user()))
            }
            None => {
                verify_password(&password, &dummy);
                Ok(None)
            }
        })
        .await
        .map_err(|e| AuthError::Io(std::io::Error::other(e)))?
    }

    /// A one-time login code for `user`, bound to the CLI's PKCE challenge and port.
    pub async fn create_code(&self, user: &User, challenge: &str, port: u16) -> Result<String> {
        let email = normalize_email(&user.email)?;
        if !self.store.exists(&user_key(&email)).await? {
            return Err(AuthError::Invalid(format!("no account for {email}")));
        }
        let code = secret::random_token("vlc_");
        let hash = secret::sha256_hex(&code);
        let doc = CodeDoc {
            email,
            challenge: challenge.to_owned(),
            port,
            expires_at: now() + CODE_TTL.as_secs() as i64,
            used: false,
            redeemed_by: None,
        };
        if !self
            .store
            .put_if_absent(&code_key(&hash), encode(&doc)?)
            .await?
        {
            return Err(AuthError::Conflict(code_key(&hash)));
        }
        Ok(code)
    }

    /// Trades a login code for its user. The code is spent by any attempt, right or wrong,
    /// so a verifier can't be guessed against it.
    pub async fn redeem_code(&self, code: &str, verifier: &str, port: u16) -> Result<Option<User>> {
        let hash = secret::sha256_hex(code);
        let Some(doc) = self.spend_code(&code_key(&hash)).await? else {
            return Ok(None);
        };
        let fresh = doc.expires_at >= now();
        let same_port = doc.port == port;
        if !(fresh && same_port && secret::pkce_matches(verifier, &doc.challenge)) {
            return Ok(None);
        }
        let user = self.get_user_doc(&doc.email).await?;
        Ok(user.filter(|u| !u.disabled).map(|u| u.to_user()))
    }

    /// A new CLI token for `user`. Returns it and its expiry.
    pub async fn issue_token(
        &self,
        user: &User,
        label: &str,
        ttl: Duration,
    ) -> Result<(String, Timestamp)> {
        let email = normalize_email(&user.email)?;
        let Some(user_doc) = self.get_user_doc(&email).await? else {
            return Err(AuthError::Invalid(format!("no account for {email}")));
        };
        let token = secret::random_token("vlr_");
        let hash = secret::sha256_hex(&token);
        let created = now();
        let expires = created + ttl.as_secs() as i64;
        let label: String = label.trim().chars().take(100).collect();
        let label = if label.is_empty() {
            "cli".to_owned()
        } else {
            label
        };
        let doc = TokenDoc {
            email: email.clone(),
            label,
            created_at: created,
            expires_at: expires,
            last_used_at: None,
            revoked: false,
            generation: user_doc.token_generation,
        };
        // Write the user -> token index marker before the token itself so a crash in between
        // never leaves an unindexed live token.
        self.store
            .put(&user_token_key(&email, &hash), b"{}".to_vec())
            .await?;
        if !self
            .store
            .put_if_absent(&token_key(&hash), encode(&doc)?)
            .await?
        {
            return Err(AuthError::Conflict(token_key(&hash)));
        }
        Ok((token, ts(expires)))
    }

    /// The enabled user a live (unrevoked, unexpired) token belongs to.
    pub async fn user_for_token(&self, token: &str) -> Result<Option<User>> {
        if !token.starts_with("vlr_") {
            return Ok(None);
        }
        let hash = secret::sha256_hex(token);
        let key = token_key(&hash);
        let Some(bytes) = self.store.get(&key).await? else {
            return Ok(None);
        };
        let doc: TokenDoc = decode(&bytes)?;
        let current = now();
        if doc.revoked || doc.expires_at <= current {
            return Ok(None);
        }
        let Some(user) = self.get_user_doc(&doc.email).await? else {
            return Ok(None);
        };
        if user.disabled || doc.generation < user.token_generation {
            return Ok(None);
        }
        // At most one write a minute per token.
        if doc.last_used_at.is_none_or(|t| t < current - 60) {
            self.touch_token(&key, current).await?;
        }
        Ok(Some(user.to_user()))
    }

    pub async fn revoke_token(&self, token: &str) -> Result<bool> {
        let hash = secret::sha256_hex(token);
        let key = token_key(&hash);
        let Some(bytes) = self.store.get(&key).await? else {
            return Ok(false);
        };
        let initial: TokenDoc = decode(&bytes)?;
        if initial.revoked {
            return Ok(false);
        }
        let min_gen = self
            .get_user_doc(&initial.email)
            .await?
            .map_or(u64::MAX, |u| u.token_generation);
        let changed = self
            .cas_update::<TokenDoc, _, _>(&key, |doc| {
                if doc.revoked {
                    CasAction::Keep(false)
                } else {
                    let was_live = doc.generation >= min_gen;
                    doc.revoked = true;
                    CasAction::Write(was_live)
                }
            })
            .await?;
        Ok(changed.unwrap_or(false))
    }

    pub async fn revoke_user_tokens(&self, email: &str) -> Result<u64> {
        let email = normalize_email(email)?;
        let key = user_key(&email);
        let updated = self
            .cas_update::<UserDoc, _, _>(&key, |doc| {
                doc.token_generation = doc.token_generation.saturating_add(1);
                CasAction::Write(doc.token_generation)
            })
            .await?;
        let Some(new_gen) = updated else {
            return Ok(0);
        };
        self.mark_tokens_revoked(&email, new_gen).await
    }

    pub async fn list_tokens(&self, email: &str) -> Result<Vec<TokenInfo>> {
        let email = normalize_email(email)?;
        let Some(user) = self.get_user_doc(&email).await? else {
            return Ok(Vec::new());
        };
        let hashes = self.user_token_hashes(&email).await?;
        let docs = try_join_all(hashes.into_iter().map(|hash| {
            let key = token_key(&hash);
            async move {
                let Some(bytes) = self.store.get(&key).await? else {
                    return Ok(None);
                };
                let doc: TokenDoc = decode(&bytes)?;
                Ok::<Option<(i64, String, TokenInfo)>, AuthError>(Some((
                    doc.created_at,
                    hash,
                    TokenInfo {
                        label: doc.label,
                        created_at: ts(doc.created_at),
                        expires_at: ts(doc.expires_at),
                        last_used_at: doc.last_used_at.map(ts),
                        revoked: doc.revoked || doc.generation < user.token_generation,
                    },
                )))
            }
        }))
        .await?;
        let mut items: Vec<_> = docs.into_iter().flatten().collect();
        items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        Ok(items.into_iter().map(|(_, _, info)| info).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PW: &str = "correct horse battery";

    async fn store_with_alice() -> (AuthStore, User) {
        let store = AuthStore::memory().await.unwrap();
        let alice = store
            .add_user(" Alice@Example.com ", "Alice", PW)
            .await
            .unwrap();
        (store, alice)
    }

    #[test]
    fn verifies_hashes_from_argon2_0_5() {
        // Made by argon2 0.5.3 (before the 0.6 upgrade): existing PHC hashes must still sign in.
        let old = "$argon2id$v=19$m=19456,t=2,p=1$1Ee+kta3AnbYfFtv3+2jqQ$pKjnCAA67dUGmUZYmalhZf/qFXq4LDHzIe30e0gWY6I";
        assert!(verify_password("correct horse battery staple", old));
        assert!(!verify_password("correct horse battery stapler", old));
        assert!(!verify_password(
            "correct horse battery staple",
            "not a phc string"
        ));

        let new = hash_password(PW).unwrap();
        assert!(new.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{new}");
        assert!(verify_password(PW, &new) && !verify_password("wrong", &new));
        assert_ne!(hash_password(PW).unwrap(), new, "a fresh salt each time");
    }

    #[tokio::test]
    async fn passwords_and_account_rules() {
        let (store, alice) = store_with_alice().await;
        assert_eq!(alice.email, "alice@example.com");
        assert!(store.has_users().await.unwrap());
        assert_eq!(
            store.check_password("ALICE@example.com", PW).await.unwrap(),
            Some(alice.clone())
        );
        assert_eq!(
            store
                .check_password("alice@example.com", "wrong password!")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store.check_password("bob@example.com", PW).await.unwrap(),
            None
        );
        assert!(
            store
                .add_user("alice@example.com", "Again", PW)
                .await
                .is_err(),
            "unique email"
        );
        assert!(
            store
                .add_user("bob@example.com", "Bob", "short")
                .await
                .is_err(),
            "length"
        );
        assert!(store.add_user("not-an-email", "X", PW).await.is_err());

        assert!(store.set_disabled("alice@example.com", true).await.unwrap());
        assert_eq!(
            store.check_password("alice@example.com", PW).await.unwrap(),
            None
        );
        assert!(
            !store
                .set_disabled("nobody@example.com", true)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn codes_are_single_use_and_bound_to_pkce_and_port() {
        let (store, alice) = store_with_alice().await;
        let verifier = secret::random_verifier();
        let challenge = secret::pkce_challenge(&verifier);

        let code = store.create_code(&alice, &challenge, 50001).await.unwrap();
        assert_eq!(
            store
                .redeem_code(&code, "wrong-verifier", 50001)
                .await
                .unwrap(),
            None
        );
        // The failed attempt spent it.
        assert_eq!(
            store.redeem_code(&code, &verifier, 50001).await.unwrap(),
            None
        );

        let code = store.create_code(&alice, &challenge, 50001).await.unwrap();
        assert_eq!(
            store.redeem_code(&code, &verifier, 50002).await.unwrap(),
            None,
            "port"
        );

        let code = store.create_code(&alice, &challenge, 50001).await.unwrap();
        assert_eq!(
            store.redeem_code(&code, &verifier, 50001).await.unwrap(),
            Some(alice.clone())
        );
        assert_eq!(
            store.redeem_code(&code, &verifier, 50001).await.unwrap(),
            None,
            "reuse"
        );

        // Expired.
        let code = store.create_code(&alice, &challenge, 50001).await.unwrap();
        let key = code_key(&secret::sha256_hex(&code));
        let mut doc: CodeDoc = decode(&store.store.get(&key).await.unwrap().unwrap()).unwrap();
        doc.expires_at = 0;
        store.store.put(&key, encode(&doc).unwrap()).await.unwrap();
        assert_eq!(
            store.redeem_code(&code, &verifier, 50001).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn tokens_authenticate_until_revoked_expired_or_disabled() {
        let (store, alice) = store_with_alice().await;
        let (token, expires) = store
            .issue_token(&alice, "laptop", DEFAULT_TOKEN_TTL)
            .await
            .unwrap();
        assert!(token.starts_with("vlr_") && token.len() > 40);
        assert!(expires > Timestamp::now());
        assert_eq!(
            store.user_for_token(&token).await.unwrap(),
            Some(alice.clone())
        );
        assert_eq!(store.user_for_token("vlr_nope").await.unwrap(), None);
        let listed = store.list_tokens("alice@example.com").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].last_used_at.is_some());

        // Only the hash is stored: the raw token never appears in any object key or body.
        for key in store.store.list("", true).await.unwrap() {
            assert!(!key.contains(&token), "raw token in key {key}");
            let body = store.store.get(&key).await.unwrap().unwrap();
            assert!(
                !String::from_utf8_lossy(&body).contains(&token),
                "raw token in body of {key}"
            );
        }

        assert!(store.revoke_token(&token).await.unwrap());
        assert!(!store.revoke_token(&token).await.unwrap());
        assert_eq!(store.user_for_token(&token).await.unwrap(), None);

        let (token, _) = store
            .issue_token(&alice, "x", Duration::from_secs(0))
            .await
            .unwrap();
        assert_eq!(store.user_for_token(&token).await.unwrap(), None, "expired");

        let (token, _) = store
            .issue_token(&alice, "x", DEFAULT_TOKEN_TTL)
            .await
            .unwrap();
        store
            .set_password("alice@example.com", "another long password")
            .await
            .unwrap();
        assert_eq!(
            store.user_for_token(&token).await.unwrap(),
            None,
            "reset revokes"
        );
        assert!(
            !store.revoke_token(&token).await.unwrap(),
            "already revoked by reset"
        );

        // Disabling revokes tokens, and re-enabling keeps those old tokens revoked while
        // allowing fresh ones.
        let (before_disable, _) = store
            .issue_token(&alice, "old", DEFAULT_TOKEN_TTL)
            .await
            .unwrap();
        assert!(store.set_disabled("alice@example.com", true).await.unwrap());
        assert!(
            store
                .set_disabled("alice@example.com", false)
                .await
                .unwrap()
        );
        assert_eq!(
            store.user_for_token(&before_disable).await.unwrap(),
            None,
            "old token stays revoked after re-enable"
        );
        let (after_enable, _) = store
            .issue_token(&alice, "new", DEFAULT_TOKEN_TTL)
            .await
            .unwrap();
        assert_eq!(
            store.user_for_token(&after_enable).await.unwrap(),
            Some(alice.clone())
        );
        assert_eq!(
            store.revoke_user_tokens("alice@example.com").await.unwrap(),
            1
        );
        assert_eq!(
            store.revoke_user_tokens("alice@example.com").await.unwrap(),
            0
        );
        assert_eq!(store.user_for_token(&after_enable).await.unwrap(), None);
    }

    #[tokio::test]
    async fn concurrent_redeem_spends_code_once() {
        let (store, alice) = store_with_alice().await;
        let verifier = secret::random_verifier();
        let challenge = secret::pkce_challenge(&verifier);
        let code = store.create_code(&alice, &challenge, 50001).await.unwrap();
        let (a, b) = tokio::join!(
            store.redeem_code(&code, &verifier, 50001),
            store.redeem_code(&code, &verifier, 50001),
        );
        let winners = [a.unwrap(), b.unwrap()].into_iter().flatten().count();
        assert_eq!(winners, 1);
    }

    #[test]
    fn principals() {
        let user = User {
            email: "a@example.com".into(),
            name: "A".into(),
            disabled: false,
            role: Role::Lead,
            sdlc_role: SdlcRole::Developer,
            created_at: Timestamp::UNIX_EPOCH,
        };
        let p = Principal::User(user);
        assert!(p.may_use(Some("a@example.com")));
        assert!(!p.may_use(Some("b@example.com")));
        assert!(!p.may_use(None));
        assert!(Principal::Admin.may_use(Some("b@example.com")));
        assert_eq!(p.actor().as_deref(), Some("a@example.com"));
        assert_eq!(p.role(), Role::Lead);
        assert!(p.has_permission(Permission::RunsCancel));
        assert!(!p.has_permission(Permission::UsageRead));
        assert_eq!(p.profile().role, Role::Lead);
    }

    #[tokio::test]
    async fn init_admin_is_idempotent_and_preserves_existing_account() {
        let store = AuthStore::memory().await.unwrap();
        let created = store
            .init_admin(" Admin@Example.com ", "Initial Admin", PW)
            .await
            .unwrap();
        let user = match created {
            InitAdminOutcome::Created(u) => u,
            other => panic!("expected Created, got {other:?}"),
        };
        assert_eq!(user.email, "admin@example.com");
        assert_eq!(user.name, "Initial Admin");
        assert_eq!(user.role, Role::Admin);

        // Second call with a different password/name leaves the original account untouched.
        let second = store
            .init_admin("admin@example.com", "Other Name", "different long password")
            .await
            .unwrap();
        assert_eq!(second, InitAdminOutcome::AlreadyExists(user.clone()));
        assert_eq!(
            store.check_password("admin@example.com", PW).await.unwrap(),
            Some(user)
        );
        assert_eq!(
            store
                .check_password("admin@example.com", "different long password")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn init_first_admin_and_org_succeeds_once_even_under_concurrency() {
        let store = AuthStore::memory().await.unwrap();
        // Validation errors (bad org or password) do not poison the setup marker.
        assert!(matches!(
            store
                .init_first_admin_and_org("   ", None, "admin@example.com", "Admin", PW)
                .await,
            Err(AuthError::Invalid(_))
        ));
        assert!(matches!(
            store
                .init_first_admin_and_org(
                    "Acme",
                    Some("BAD--SLUG"),
                    "admin@example.com",
                    "Admin",
                    PW,
                )
                .await,
            Err(AuthError::Invalid(_))
        ));
        assert!(matches!(
            store
                .init_first_admin_and_org("Acme", None, "admin@example.com", "Admin", "short")
                .await,
            Err(AuthError::Invalid(_))
        ));
        assert!(!store.has_users().await.unwrap());
        assert_eq!(store.organization().await.unwrap(), None);

        let (a, b) = tokio::join!(
            store.init_first_admin_and_org("Acme Corp", None, "a@example.com", "A", PW),
            store.init_first_admin_and_org("Beta Labs", None, "b@example.com", "B", PW),
        );
        let winners: Vec<(User, Organization)> =
            [a, b].into_iter().filter_map(Result::ok).collect();
        assert_eq!(winners.len(), 1);
        assert_eq!(winners[0].0.role, Role::Admin);
        assert_eq!(
            store.organization().await.unwrap(),
            Some(winners[0].1.clone())
        );
        assert!(matches!(
            store
                .init_first_admin_and_org("Gamma", None, "c@example.com", "C", PW)
                .await,
            Err(AuthError::AlreadyInitialized)
        ));
    }

    #[tokio::test]
    async fn init_organization_is_idempotent_and_validates_slug() {
        let store = AuthStore::memory().await.unwrap();
        assert_eq!(store.organization().await.unwrap(), None);

        let (org, created) = store
            .init_organization("  Acme Corp  ", None)
            .await
            .unwrap();
        assert!(created);
        assert_eq!(org.name, "Acme Corp");
        assert_eq!(org.slug, "acme-corp");

        let (again, created_again) = store
            .init_organization("Different Name", Some("different"))
            .await
            .unwrap();
        assert!(!created_again);
        assert_eq!(again, org);
    }

    #[tokio::test]
    async fn update_user_updates_fields_and_revokes_tokens_on_disable() {
        let (store, alice) = store_with_alice().await;
        let (token, _) = store
            .issue_token(&alice, "cli", DEFAULT_TOKEN_TTL)
            .await
            .unwrap();
        assert!(store.user_for_token(&token).await.unwrap().is_some());

        let updated = store
            .update_user(
                "alice@example.com",
                Some("Alice Smith"),
                Some(Role::Head),
                Some(SdlcRole::Architect),
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "Alice Smith");
        assert_eq!(updated.role, Role::Head);
        assert_eq!(updated.sdlc_role, SdlcRole::Architect);
        assert!(!updated.disabled);
        assert!(store.user_for_token(&token).await.unwrap().is_some());

        let disabled = store
            .update_user("alice@example.com", None, None, None, Some(true))
            .await
            .unwrap()
            .unwrap();
        assert!(disabled.disabled);
        assert!(store.user_for_token(&token).await.unwrap().is_none());

        assert!(
            store
                .update_user("alice@example.com", Some("   "), None, None, None)
                .await
                .is_err()
        );
        assert!(
            store
                .update_user("missing@example.com", Some("Nobody"), None, None, None)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn roles_persist_and_update() {
        let store = AuthStore::memory().await.unwrap();
        let head = store
            .add_user_with_role("head@example.com", "Head", PW, Role::Head)
            .await
            .unwrap();
        assert_eq!(head.role, Role::Head);
        assert!(
            store
                .set_role("head@example.com", Role::Admin)
                .await
                .unwrap()
        );
        assert!(
            !store
                .set_role("missing@example.com", Role::Lead)
                .await
                .unwrap()
        );
        let loaded = store
            .check_password("head@example.com", PW)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.role, Role::Admin);
    }

    /// Accounts and tokens survive reopening on local disk (standing in for RustFS).
    #[tokio::test]
    async fn on_disk_persists_accounts_and_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/auth");
        let store = AuthStore::on_disk(&path).await.unwrap();
        let alice = store
            .add_user("alice@example.com", "Alice", PW)
            .await
            .unwrap();
        let (token, _) = store
            .issue_token(&alice, "laptop", DEFAULT_TOKEN_TTL)
            .await
            .unwrap();
        drop(store);

        let reopened = AuthStore::on_disk(&path).await.unwrap();
        assert!(reopened.has_users().await.unwrap());
        assert_eq!(reopened.list_users().await.unwrap().len(), 1);
        assert!(
            reopened
                .check_password("alice@example.com", PW)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            reopened.user_for_token(&token).await.unwrap(),
            Some(alice.clone())
        );
        assert_eq!(
            reopened
                .list_tokens("alice@example.com")
                .await
                .unwrap()
                .len(),
            1
        );
    }

    /// End-to-end account lifecycle on RustFS, including `If-None-Match: *` uniqueness and
    /// `If-Match` single-use code redemption across two independent stores.
    ///
    /// Needs RustFS (`just docker-rustfs-up` or `just native-rustfs` + `VALERIE_S3_*`), then
    /// `just test-rustfs`.
    #[tokio::test]
    #[ignore = "requires RustFS"]
    async fn rustfs_round_trip() {
        let base = std::env::var("VALERIE_TEST_WAREHOUSE")
            .unwrap_or_else(|_| "s3://valerie-warehouse/test".to_owned());
        let warehouse = format!(
            "{}/auth-{}",
            base.trim_end_matches('/'),
            valerie_types::RunId::new()
        );
        let cfg = CatalogConfig::s3(
            warehouse,
            valerie_storage::S3Config {
                endpoint: std::env::var("VALERIE_S3_ENDPOINT")
                    .unwrap_or_else(|_| "http://localhost:9000".to_owned()),
                region: "us-east-1".to_owned(),
                path_style: true,
            },
        );

        let store = AuthStore::open(&cfg).await.expect("RustFS reachable");
        assert!(store.store.supports_if_match());
        assert!(!store.has_users().await.unwrap());

        let alice = store
            .add_user("alice@example.com", "Alice", PW)
            .await
            .unwrap();
        assert!(store.has_users().await.unwrap());
        assert!(
            store
                .add_user("alice@example.com", "Duplicate", PW)
                .await
                .is_err(),
            "If-None-Match: * refuses duplicate accounts"
        );

        // Two separate AuthStore instances race to redeem the same login code on RustFS.
        let other = AuthStore::open(&cfg).await.unwrap();
        let verifier = secret::random_verifier();
        let challenge = secret::pkce_challenge(&verifier);
        let code = store.create_code(&alice, &challenge, 50001).await.unwrap();
        let (a, b) = tokio::join!(
            store.redeem_code(&code, &verifier, 50001),
            other.redeem_code(&code, &verifier, 50001),
        );
        let winners = [a.unwrap(), b.unwrap()].into_iter().flatten().count();
        assert_eq!(winners, 1, "If-Match guarantees single-use across stores");

        let (token, _) = store
            .issue_token(&alice, "workstation", DEFAULT_TOKEN_TTL)
            .await
            .unwrap();
        // A freshly opened store sees the account and authenticates + records last_used_at.
        let reopened = AuthStore::open(&cfg).await.unwrap();
        assert_eq!(reopened.list_users().await.unwrap(), vec![alice.clone()]);
        assert_eq!(
            reopened.user_for_token(&token).await.unwrap(),
            Some(alice.clone())
        );
        let listed = reopened.list_tokens("alice@example.com").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].last_used_at.is_some());

        // Password reset revokes tokens, visible from another store immediately.
        assert!(
            store
                .set_password("alice@example.com", "new very long password")
                .await
                .unwrap()
        );
        assert_eq!(reopened.user_for_token(&token).await.unwrap(), None);

        let (t2, _) = reopened
            .issue_token(&alice, "second", DEFAULT_TOKEN_TTL)
            .await
            .unwrap();
        assert!(
            reopened
                .set_disabled("alice@example.com", true)
                .await
                .unwrap()
        );
        assert_eq!(store.user_for_token(&t2).await.unwrap(), None);
        assert!(
            reopened
                .set_disabled("alice@example.com", false)
                .await
                .unwrap()
        );
        assert_eq!(
            store.user_for_token(&t2).await.unwrap(),
            None,
            "disabled-revoked token stays revoked after re-enable"
        );

        // Clean up the throwaway test prefix.
        for key in store.store.list("", true).await.unwrap() {
            store.store.delete(&key).await.unwrap();
        }
    }
}
