// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Types shared by the valerie CLI, backend and dashboard.
//!
//! This crate stays free of tokio/rig so it also compiles to `wasm32-unknown-unknown`.

use std::fmt;
use std::str::FromStr;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Identifier of one agent run (UUIDv7, so ids sort by creation time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(pub Uuid);

impl RunId {
    #[cfg(feature = "gen")]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

#[cfg(feature = "gen")]
impl Default for RunId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for RunId {
    type Err = uuid::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(Self)
    }
}

/// Lifecycle of a run. Stored as one row per transition; the latest row wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl RunStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RunStatus {
    type Err = UnknownVariant;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            other => return Err(UnknownVariant(other.to_owned())),
        })
    }
}

/// Where a run executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunSource {
    Cli,
    Backend,
}

impl RunSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Backend => "backend",
        }
    }
}

impl FromStr for RunSource {
    type Err = UnknownVariant;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "cli" => Ok(Self::Cli),
            "backend" => Ok(Self::Backend),
            other => Err(UnknownVariant(other.to_owned())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownVariant(pub String);

impl fmt::Display for UnknownVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown variant `{}`", self.0)
    }
}

impl std::error::Error for UnknownVariant {}

/// Token usage of one completed model call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Estimated cost in millionths of a US dollar.
    pub cost_micros: i64,
}

/// rtk's savings for one run, from `rtk gain --project --format json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtkSavings {
    pub commands: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub saved_tokens: u64,
}

/// Something that happened during a run. Emitted by `valerie-core`, streamed over SSE,
/// and persisted in the `run_events` table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentEvent {
    Status {
        status: RunStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// What the user typed (CLI sessions; a server run's request is its `prompt`).
    UserMessage {
        text: String,
    },
    AssistantMessage {
        text: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        args: serde_json::Value,
    },
    ToolResult {
        call_id: String,
        name: String,
        output: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// The command actually executed, when rtk rewrote it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rewritten: Option<String>,
    },
    Usage(Usage),
    RtkSavings(RtkSavings),
    Error {
        message: String,
    },
}

impl AgentEvent {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Status { .. } => "status",
            Self::UserMessage { .. } => "user_message",
            Self::AssistantMessage { .. } => "assistant_message",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolResult { .. } => "tool_result",
            Self::Usage(_) => "usage",
            Self::RtkSavings(_) => "rtk_savings",
            Self::Error { .. } => "error",
        }
    }
}

/// An [`AgentEvent`] with its position in a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEvent {
    pub run_id: RunId,
    /// Monotonic per run, starting at 0.
    pub seq: u64,
    pub ts: Timestamp,
    pub event: AgentEvent,
}

// ---------------------------------------------------------------------------
// HTTP API DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateRunRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional git URL cloned into the run's workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateRunResponse {
    pub run_id: RunId,
}

/// `POST /api/sessions`: an interactive CLI session. The agent runs on the user's machine;
/// its model calls go through the backend's gateway under the returned run id.
///
/// The active LLM model is governed by the dashboard per Core SDLC Role; CLI clients must omit
/// `model` (any non-`None` value is rejected by the backend).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// A label for the user's working directory (its name, not a full path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The project the session works on: a [`project_key`] (git origin, shared memory) or a
    /// [`local_project`] id (a folder that isn't a git checkout; memory private to the user).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionResponse {
    pub run_id: RunId,
    /// The dashboard-governed model assigned to this session for the caller's [`SdlcRole`].
    #[serde(default)]
    pub model: String,
    /// The caller's assigned Core SDLC Role used to resolve [`Self::model`].
    #[serde(default)]
    pub sdlc_role: SdlcRole,
    /// The session's long-term memory; `None` when the backend has memory off or the session
    /// has no project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<SessionMemory>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMemory {
    pub project: String,
    /// Shared with everyone who works on the project through this backend; otherwise private
    /// to the user.
    pub shared: bool,
}

/// `POST /api/sessions/{id}/events`: what happened in the CLI's agent loop, for the dashboard
/// and `valerie runs follow`. The backend assigns each event its `seq`; `Status` and
/// `RtkSavings` are the backend's own and are refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEventsRequest {
    /// The CLI's count of events it uploaded before this batch. A retried batch overlaps
    /// what the backend already has, and the overlap is skipped.
    pub first: u64,
    pub events: Vec<AgentEvent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEventsResponse {
    /// Events of this batch that were new.
    pub accepted: usize,
    /// The `first` the next batch should carry.
    pub next: u64,
}

/// `POST /api/sessions/{id}/memory/recall`: what earlier sessions of the project said about
/// `query`. The session's own turns are never returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecallRequest {
    pub query: String,
    /// Default and maximum are set by the backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecallResponse {
    /// Best first.
    pub hits: Vec<MemoryHit>,
    /// Set when the backend answered in a degraded way (e.g. vector search only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryHit {
    pub id: String,
    /// What was said, attributed: `Alice said, "…"`.
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Timestamp>,
}

/// `POST /api/sessions/{id}/memory/turns`: one finished turn, verbatim. `assistant` is `None`
/// for a turn that was cancelled or failed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryTurnRequest {
    /// 1-based, unique within the session; storing the same turn twice is a no-op.
    pub turn: u32,
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<String>,
}

/// `POST /api/sessions/{id}/memory/remember`: a durable fact the agent chose to keep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RememberRequest {
    pub text: String,
}

/// `POST /api/sessions/{id}/retrieve`: the full text of a tool result the gateway's compression
/// engine shortened, by the hash its marker names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrieveRequest {
    pub hash: String,
    /// Keep only the lines mentioning one of these words (plus a line of context each).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrieveResponse {
    pub text: String,
}

/// Tool names the agent and the backend's compression engine agree on.
pub mod tool_names {
    /// Reads a file. Its results are never rewritten: edits are built from the exact bytes.
    pub const READ: &str = "Read";
    /// Fetches the full text of a shortened tool result. Its results are never rewritten
    /// either, or retrieving would loop.
    pub const RETRIEVE: &str = "retrieve";
}

/// Prefix of a [`local_project`] id.
pub const LOCAL_PROJECT_PREFIX: &str = "local:";

/// The project id for a folder that isn't a git checkout: `local:` + 32 hex characters that
/// the CLI derives from the folder's canonical path (the path itself never leaves the
/// machine). Returns `digest_hex` validated into that form.
pub fn local_project(digest_hex: &str) -> Option<String> {
    let d = digest_hex.get(..32)?;
    d.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        .then(|| format!("{LOCAL_PROJECT_PREFIX}{d}"))
}

/// The shareable identity of a git remote URL: `host/path`, lowercased, without scheme,
/// credentials, port or `.git`. `git@github.com:Org/Repo.git`,
/// `https://user:token@github.com/org/repo` and `ssh://git@github.com:22/org/repo/` are all
/// `github.com/org/repo`. Local remotes (paths, `file://`) have none.
pub fn project_key(remote: &str) -> Option<String> {
    let r = remote.trim();
    let (host, path) = if let Some((scheme, rest)) = r.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if !matches!(
            scheme.as_str(),
            "https" | "http" | "ssh" | "git" | "git+ssh" | "ssh+git"
        ) {
            return None;
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        (host.split(':').next().unwrap_or_default(), path)
    } else {
        // scp-like `[user@]host:path`. A `/` before the `:` makes it a local path, and a
        // one-letter "host" is a Windows drive (`C:\repo`).
        let (left, path) = r.split_once(':')?;
        if left.contains('/') || left.contains('\\') || left.len() <= 1 {
            return None;
        }
        (left.rsplit_once('@').map_or(left, |(_, h)| h), path)
    };
    let host = host.to_ascii_lowercase();
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let key = format!("{host}/{}", segments.join("/")).to_lowercase();
    (!host.is_empty() && !segments.is_empty() && is_project_key(&key)).then_some(key)
}

/// Whether `key` has the shape [`project_key`] produces.
pub fn is_project_key(key: &str) -> bool {
    let Some((host, path)) = key.split_once('/') else {
        return false;
    };
    let part_ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'-' | b'_' | b'~' | b'+')
            })
    };
    key.len() <= 512 && part_ok(host) && path.split('/').all(part_ok)
}

/// `POST /api/sessions/{id}/finish`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FinishSessionRequest {
    /// Must be terminal.
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FinishSessionResponse {
    /// What the gateway's compression engine saved on this session's model calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtk: Option<RtkSavings>,
}

/// `POST /auth/cli/token`: the CLI trades the one-time code from the browser login, plus its
/// PKCE verifier, for a token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CliTokenRequest {
    pub code: String,
    pub code_verifier: String,
    /// The loopback port the login redirected to; the code is bound to it.
    pub port: u16,
    /// Names the token in `tokens list` (e.g. the machine's hostname).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CliTokenResponse {
    pub token: String,
    pub email: String,
    pub name: String,
    pub expires_at: Timestamp,
}

/// HTTP header carrying the serialized JSON [`UserProfile`] (with role and permissions).
/// Persisted server-side in `tower-sessions` and echoed by the dashboard on `/api/*` requests.
pub const CSRF_TOKEN_HEADER: &str = "x-csrf-token";

/// Hierarchical RBAC role: `admin > head > lead > member`.
/// Higher roles inherit every permission of lower roles.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Member,
    Lead,
    Head,
    Admin,
}

impl Role {
    /// All RBAC roles ordered from lowest to highest privilege.
    pub const ALL: [Self; 4] = [Self::Member, Self::Lead, Self::Head, Self::Admin];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::Lead => "lead",
            Self::Head => "head",
            Self::Admin => "admin",
        }
    }

    /// Cumulative permissions granted to this role along `admin -> head -> lead -> member`.
    pub fn permissions(self) -> Vec<Permission> {
        let mut perms = vec![Permission::RunsRead, Permission::RunsCreate];
        if self >= Self::Lead {
            perms.push(Permission::RunsCancel);
        }
        if self >= Self::Head {
            perms.push(Permission::UsageRead);
        }
        if self >= Self::Admin {
            perms.push(Permission::UsersManage);
            perms.push(Permission::LlmManage);
        }
        perms
    }

    pub const fn has_permission(self, perm: Permission) -> bool {
        match perm {
            Permission::RunsRead | Permission::RunsCreate => true,
            Permission::RunsCancel => matches!(self, Self::Lead | Self::Head | Self::Admin),
            Permission::UsageRead => matches!(self, Self::Head | Self::Admin),
            Permission::UsersManage | Permission::LlmManage => matches!(self, Self::Admin),
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = UnknownVariant;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "member" => Ok(Self::Member),
            "lead" => Ok(Self::Lead),
            "head" => Ok(Self::Head),
            "admin" => Ok(Self::Admin),
            _ => Err(UnknownVariant(s.to_owned())),
        }
    }
}

/// Fine-grained capability evaluated for API and dashboard RBAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Permission {
    #[serde(rename = "runs:read")]
    RunsRead,
    #[serde(rename = "runs:create")]
    RunsCreate,
    #[serde(rename = "runs:cancel")]
    RunsCancel,
    #[serde(rename = "usage:read")]
    UsageRead,
    #[serde(rename = "users:manage")]
    UsersManage,
    #[serde(rename = "llm:manage")]
    LlmManage,
}

impl Permission {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RunsRead => "runs:read",
            Self::RunsCreate => "runs:create",
            Self::RunsCancel => "runs:cancel",
            Self::UsageRead => "usage:read",
            Self::UsersManage => "users:manage",
            Self::LlmManage => "llm:manage",
        }
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Permission {
    type Err = UnknownVariant;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "runs:read" => Ok(Self::RunsRead),
            "runs:create" => Ok(Self::RunsCreate),
            "runs:cancel" => Ok(Self::RunsCancel),
            "usage:read" => Ok(Self::UsageRead),
            "users:manage" => Ok(Self::UsersManage),
            "llm:manage" => Ok(Self::LlmManage),
            other => Err(UnknownVariant(other.to_owned())),
        }
    }
}

/// Default governed model assigned to Core SDLC Roles before an admin customizes them in the
/// dashboard LLM Provider menu.
pub const DEFAULT_GOVERNED_MODEL: &str = "claude-opus-5-5";

fn default_governed_model() -> String {
    DEFAULT_GOVERNED_MODEL.to_owned()
}

/// Core SDLC Role assigned to a user account in the dashboard Users UI.
///
/// The backend resolves each user's `SdlcRole` against [`SdlcRoleModels`] when opening an
/// interactive CLI session so LLM model selection is governed exclusively by the dashboard.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SdlcRole {
    Architect,
    #[default]
    Developer,
    Reviewer,
    Security,
    Qa,
    Devops,
}

impl SdlcRole {
    /// All Core SDLC Roles in dashboard display order.
    pub const ALL: [Self; 6] = [
        Self::Architect,
        Self::Developer,
        Self::Reviewer,
        Self::Security,
        Self::Qa,
        Self::Devops,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Architect => "architect",
            Self::Developer => "developer",
            Self::Reviewer => "reviewer",
            Self::Security => "security",
            Self::Qa => "qa",
            Self::Devops => "devops",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Architect => "Architect",
            Self::Developer => "Developer",
            Self::Reviewer => "Reviewer",
            Self::Security => "Security",
            Self::Qa => "QA",
            Self::Devops => "DevOps",
        }
    }
}

impl fmt::Display for SdlcRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SdlcRole {
    type Err = UnknownVariant;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "architect" => Ok(Self::Architect),
            "developer" => Ok(Self::Developer),
            "reviewer" => Ok(Self::Reviewer),
            "security" => Ok(Self::Security),
            "qa" => Ok(Self::Qa),
            "devops" => Ok(Self::Devops),
            _ => Err(UnknownVariant(s.to_owned())),
        }
    }
}

/// Dashboard-governed LLM model contract keyed by Core SDLC Role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdlcRoleModels {
    #[serde(default = "default_governed_model")]
    pub architect: String,
    #[serde(default = "default_governed_model")]
    pub developer: String,
    #[serde(default = "default_governed_model")]
    pub reviewer: String,
    #[serde(default = "default_governed_model")]
    pub security: String,
    #[serde(default = "default_governed_model")]
    pub qa: String,
    #[serde(default = "default_governed_model")]
    pub devops: String,
}

impl Default for SdlcRoleModels {
    fn default() -> Self {
        Self::uniform(DEFAULT_GOVERNED_MODEL)
    }
}

impl SdlcRoleModels {
    /// Maps every Core SDLC Role to the same `model`.
    pub fn uniform(model: impl Into<String>) -> Self {
        let m = model.into();
        Self {
            architect: m.clone(),
            developer: m.clone(),
            reviewer: m.clone(),
            security: m.clone(),
            qa: m.clone(),
            devops: m,
        }
    }

    pub fn model_for(&self, role: SdlcRole) -> &str {
        match role {
            SdlcRole::Architect => &self.architect,
            SdlcRole::Developer => &self.developer,
            SdlcRole::Reviewer => &self.reviewer,
            SdlcRole::Security => &self.security,
            SdlcRole::Qa => &self.qa,
            SdlcRole::Devops => &self.devops,
        }
    }

    pub fn set_for(&mut self, role: SdlcRole, model: String) {
        match role {
            SdlcRole::Architect => self.architect = model,
            SdlcRole::Developer => self.developer = model,
            SdlcRole::Reviewer => self.reviewer = model,
            SdlcRole::Security => self.security = model,
            SdlcRole::Qa => self.qa = model,
            SdlcRole::Devops => self.devops = model,
        }
    }

    pub fn iter(&self) -> [(SdlcRole, &str); 6] {
        [
            (SdlcRole::Architect, self.architect.as_str()),
            (SdlcRole::Developer, self.developer.as_str()),
            (SdlcRole::Reviewer, self.reviewer.as_str()),
            (SdlcRole::Security, self.security.as_str()),
            (SdlcRole::Qa, self.qa.as_str()),
            (SdlcRole::Devops, self.devops.as_str()),
        ]
    }
}

/// Authenticated user profile and RBAC permissions carried as JSON in [`CSRF_TOKEN_HEADER`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub role: Role,
    #[serde(default)]
    pub sdlc_role: SdlcRole,
    pub permissions: Vec<Permission>,
}

impl UserProfile {
    pub fn for_role(email: Option<String>, name: Option<String>, role: Role) -> Self {
        Self {
            email,
            name,
            role,
            sdlc_role: SdlcRole::Developer,
            permissions: role.permissions(),
        }
    }

    pub fn with_sdlc_role(mut self, sdlc_role: SdlcRole) -> Self {
        self.sdlc_role = sdlc_role;
        self
    }

    pub fn has_permission(&self, perm: Permission) -> bool {
        self.permissions.contains(&perm)
    }

    pub fn has_role_at_least(&self, min: Role) -> bool {
        self.role >= min
    }

    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(self.email.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or(match self.role {
                Role::Admin => "Administrator",
                Role::Head => "Head",
                Role::Lead => "Lead",
                Role::Member => "Member",
            })
    }

    /// Serializes as compact ASCII-safe JSON (escaping non-ASCII chars as `\uXXXX`) so the
    /// value is always a valid HTTP header value while remaining standard JSON.
    pub fn to_header_json(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned());
        escape_non_ascii_json(&json)
    }

    pub fn from_header_json(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(raw)
    }
}

fn escape_non_ascii_json(json: &str) -> String {
    if json.is_ascii() {
        return json.to_owned();
    }
    let mut out = String::with_capacity(json.len() + 16);
    for ch in json.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                use std::fmt::Write;
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// `POST /api/auth/login`: dashboard email + password sign-in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardLoginRequest {
    pub email: String,
    pub password: String,
}

/// Organization metadata configured during initial setup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Organization {
    pub name: String,
    pub slug: String,
    pub created_at: Timestamp,
}

/// Derives a URL-safe lowercase slug from an organization display name.
pub fn slugify_organization(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 64 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardLoginResponse {
    pub token: String,
    pub profile: UserProfile,
    pub expires_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<Organization>,
}

/// `GET /api/auth/setup`: whether first-run organization & administrator setup is available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthSetupStatus {
    pub needs_setup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<Organization>,
}

/// `POST /api/auth/setup`: initialize the organization and first administrator account when the
/// backend has no accounts and no `VALERIE_API_TOKEN`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitAdminRequest {
    pub organization_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_slug: Option<String>,
    pub email: String,
    pub name: String,
    pub password: String,
}

/// One built-in account returned by the user management API (`/api/users`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSummary {
    pub email: String,
    pub name: String,
    pub role: Role,
    #[serde(default)]
    pub sdlc_role: SdlcRole,
    pub disabled: bool,
    pub created_at: Timestamp,
}

/// `POST /api/users`: create a new built-in account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateUserRequest {
    pub email: String,
    pub name: String,
    pub password: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub sdlc_role: SdlcRole,
}

/// `PATCH /api/users/{email}`: update an account's name, role, SDLC role, and/or disabled state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateUserRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdlc_role: Option<SdlcRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
}

/// `POST /api/users/{email}/reset-password`: replace a user's password and revoke all tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetUserPasswordRequest {
    pub password: String,
}

/// `POST /api/users/{email}/tokens/revoke`: number of active tokens revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeTokensResponse {
    pub revoked: u64,
}

/// `GET /api/me`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Me {
    /// `None` for the admin token, or when auth is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub admin: bool,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub sdlc_role: SdlcRole,
    #[serde(default)]
    pub permissions: Vec<Permission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<Organization>,
}

impl Me {
    pub fn to_profile(&self) -> UserProfile {
        let permissions = if self.permissions.is_empty() {
            self.role.permissions()
        } else {
            self.permissions.clone()
        };
        UserProfile {
            email: self.email.clone(),
            name: self.name.clone(),
            role: self.role,
            sdlc_role: self.sdlc_role,
            permissions,
        }
    }
}

/// `GET /api/llm/status`: whether the gateway can serve model calls.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LlmStatus {
    /// The backend has a provider key for at least one vendor.
    pub configured: bool,
    /// Vendors the backend has a key for (`anthropic`, `google`).
    #[serde(default)]
    pub providers: Vec<String>,
    pub upstream: String,
    /// The Anthropic upstream answered its health check.
    pub upstream_ok: bool,
    /// Configured Google Gemini upstream URL.
    #[serde(default)]
    pub google_upstream: String,
    /// The Google Gemini upstream answered its health check.
    #[serde(default)]
    pub google_upstream_ok: bool,
    /// Whether the gateway compresses tool output in model calls (Anthropic and Gemini).
    pub compressed: bool,
    /// Dashboard-governed model contract mapped by Core SDLC Role.
    #[serde(default)]
    pub role_models: SdlcRoleModels,
}

/// Where a provider's active API key is currently sourced from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmKeySource {
    #[default]
    None,
    Stored,
    Env,
}

/// Health of the encrypted API key stored in `<warehouse>/settings/llm.json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmStoredKeyState {
    /// No encrypted key is stored for this provider.
    #[default]
    None,
    /// Encrypted with the active primary `VALERIE_LLM_MASTER_KEY`.
    Active,
    /// Decrypted via `VALERIE_LLM_MASTER_KEY_PREVIOUS`; should be re-encrypted with the primary key.
    NeedsRotation,
    /// Ciphertext exists in storage, but `VALERIE_LLM_MASTER_KEY` is unset.
    MasterKeyMissing,
    /// Ciphertext exists in storage, but decryption failed (lost/wrong master key or corrupted blob).
    DecryptFailed,
}

/// Non-secret view of one built-in LLM provider's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmProviderSettings {
    pub upstream: String,
    pub key_source: LlmKeySource,
    pub stored_key_state: LlmStoredKeyState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_key_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_key_id: Option<String>,
    pub env_key_configured: bool,
}

/// `GET /api/llm/settings`, `PUT /api/llm/settings`, and `POST /api/llm/settings/reencrypt`
/// response (never returns raw API keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmSettingsResponse {
    pub anthropic: LlmProviderSettings,
    pub google: LlmProviderSettings,
    pub allowed_models: Vec<String>,
    /// Dashboard-governed active model per Core SDLC Role.
    #[serde(default)]
    pub role_models: SdlcRoleModels,
    pub max_tokens_cap: u64,
    pub session_idle_timeout_secs: u64,
    pub encryption_configured: bool,
    pub rotation_key_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_key_id: Option<String>,
    pub persistent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
}

/// Explicit write-only action for a provider's stored API key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ApiKeyUpdate {
    #[default]
    Keep,
    Set {
        value: String,
    },
    Clear,
}

/// `PUT /api/llm/settings`: replaces gateway policy & upstreams and applies write-only key actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateLlmSettingsRequest {
    pub anthropic_upstream: String,
    #[serde(default)]
    pub anthropic_api_key: ApiKeyUpdate,
    pub google_upstream: String,
    #[serde(default)]
    pub google_api_key: ApiKeyUpdate,
    pub allowed_models: Vec<String>,
    /// Dashboard-governed active model per Core SDLC Role.
    #[serde(default)]
    pub role_models: SdlcRoleModels,
    pub max_tokens_cap: u64,
    pub session_idle_timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub run_id: RunId,
    pub status: RunStatus,
    pub source: RunSource,
    /// Who started it: the signed-in user's email (self-reported only for the admin token or
    /// with auth off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub prompt: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cost_micros: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunDetail {
    pub run: RunSummary,
    pub events: Vec<RunEvent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    /// `YYYY-MM-DD` (UTC).
    pub day: String,
    pub model: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_micros: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageSummary {
    pub rows: Vec<UsageRow>,
    pub total_cost_micros: i64,
    pub rtk_saved_tokens: u64,
    pub rtk_commands: u64,
}

/// Formats micro-dollars as `$1.234567` trimmed to cents for display.
pub fn format_usd(cost_micros: i64) -> String {
    let dollars = cost_micros as f64 / 1_000_000.0;
    if dollars != 0.0 && dollars.abs() < 0.01 {
        format!("${dollars:.4}")
    } else {
        format!("${dollars:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_keys_from_git_remotes() {
        let same = [
            "git@github.com:Org/Repo.git",
            "https://github.com/org/repo",
            "https://user:s3cret@GitHub.com/org/repo.git/",
            "ssh://git@github.com:22/org/repo",
            "git+ssh://git@github.com/org/repo.git",
            "http://github.com/org/repo?ref=x#frag",
            " github.com:org/repo ",
        ];
        for r in same {
            assert_eq!(
                project_key(r).as_deref(),
                Some("github.com/org/repo"),
                "{r}"
            );
        }
        assert_eq!(
            project_key("https://gitlab.example.com/group/sub/proj.git").as_deref(),
            Some("gitlab.example.com/group/sub/proj")
        );
        assert_eq!(
            project_key("gitea:team/app").as_deref(),
            Some("gitea/team/app")
        );
        for local in [
            "/srv/git/repo.git",
            "../repo",
            "file:///srv/git/repo",
            "C:\\repos\\app",
            "./a:b",
            "https://github.com",
            "https://github.com/",
            "git@github.com:",
            "",
            "https://exa mple.com/a",
            "https://github.com/../etc",
        ] {
            assert_eq!(project_key(local), None, "{local}");
        }
        // Credentials never survive into the key.
        assert!(
            !project_key("https://u:tok@github.com/o/r")
                .unwrap()
                .contains("tok")
        );
    }

    #[test]
    fn project_key_shapes() {
        assert!(is_project_key("github.com/org/repo"));
        assert!(!is_project_key("GitHub.com/org/repo"), "lowercase only");
        assert!(!is_project_key("github.com"));
        assert!(!is_project_key("github.com//repo"));
        assert!(!is_project_key("local:0123"));
        let local = local_project("0123456789abcdef0123456789abcdef99").unwrap();
        assert_eq!(local, "local:0123456789abcdef0123456789abcdef");
        assert_eq!(local_project("0123"), None);
        assert_eq!(local_project("0123456789ABCDEF0123456789abcdef"), None);
    }

    #[test]
    fn event_serializes_with_kind_tag() {
        let ev = AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "shell".into(),
            args: serde_json::json!({"command": "git status"}),
        };
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["kind"], "tool_call");
        assert_eq!(ev.kind(), "tool_call");
        let back: AgentEvent = serde_json::from_value(json).unwrap();
        assert_eq!(back, ev);
    }

    #[test]
    fn usage_event_is_flattened() {
        let ev = AgentEvent::Usage(Usage {
            model: "claude-opus-5-5".into(),
            input_tokens: 10,
            ..Default::default()
        });
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["kind"], "usage");
        assert_eq!(json["input_tokens"], 10);
    }

    #[test]
    fn status_round_trips_through_str() {
        for s in [
            RunStatus::Queued,
            RunStatus::Running,
            RunStatus::Succeeded,
            RunStatus::Failed,
            RunStatus::Cancelled,
        ] {
            assert_eq!(s.as_str().parse::<RunStatus>().unwrap(), s);
        }
    }

    #[test]
    fn formats_usd() {
        assert_eq!(format_usd(1_500_000), "$1.50");
        assert_eq!(format_usd(1_234), "$0.0012");
        assert_eq!(format_usd(0), "$0.00");
    }

    #[test]
    fn role_hierarchy_and_permissions() {
        assert!(Role::Admin > Role::Head);
        assert!(Role::Head > Role::Lead);
        assert!(Role::Lead > Role::Member);

        for r in [Role::Member, Role::Lead, Role::Head, Role::Admin] {
            assert_eq!(r.as_str().parse::<Role>().unwrap(), r);
            assert_eq!(r.as_str().to_uppercase().parse::<Role>().unwrap(), r);
        }
        assert!("owner".parse::<Role>().is_err());

        assert_eq!(
            Role::Member.permissions(),
            vec![Permission::RunsRead, Permission::RunsCreate]
        );
        assert_eq!(
            Role::Lead.permissions(),
            vec![
                Permission::RunsRead,
                Permission::RunsCreate,
                Permission::RunsCancel
            ]
        );
        assert_eq!(
            Role::Head.permissions(),
            vec![
                Permission::RunsRead,
                Permission::RunsCreate,
                Permission::RunsCancel,
                Permission::UsageRead
            ]
        );
        assert_eq!(
            Role::Admin.permissions(),
            vec![
                Permission::RunsRead,
                Permission::RunsCreate,
                Permission::RunsCancel,
                Permission::UsageRead,
                Permission::UsersManage,
                Permission::LlmManage
            ]
        );

        for role in [Role::Member, Role::Lead, Role::Head, Role::Admin] {
            let list = role.permissions();
            for perm in [
                Permission::RunsRead,
                Permission::RunsCreate,
                Permission::RunsCancel,
                Permission::UsageRead,
                Permission::UsersManage,
                Permission::LlmManage,
            ] {
                assert_eq!(role.has_permission(perm), list.contains(&perm));
                assert_eq!(perm.as_str().parse::<Permission>().unwrap(), perm);
            }
        }
    }

    #[test]
    fn user_profile_header_json_round_trips_and_escapes_unicode() {
        let profile = UserProfile::for_role(
            Some("jose@example.com".into()),
            Some("José 🚀".into()),
            Role::Head,
        );
        let raw = profile.to_header_json();
        assert!(raw.is_ascii(), "header json must be valid ASCII: {raw}");
        assert!(raw.contains("\"role\":\"head\""));
        assert!(raw.contains("\"usage:read\""));

        let decoded = UserProfile::from_header_json(&raw).unwrap();
        assert_eq!(decoded, profile);
        assert!(decoded.has_permission(Permission::UsageRead));
        assert!(!decoded.has_permission(Permission::UsersManage));
        assert!(decoded.has_role_at_least(Role::Lead));
        assert!(!decoded.has_role_at_least(Role::Admin));
        assert_eq!(decoded.display_name(), "José 🚀");
    }

    #[test]
    fn me_deserializes_legacy_payload_without_role_or_permissions() {
        let legacy = r#"{"email":"alice@example.com","name":"Alice","admin":false}"#;
        let me: Me = serde_json::from_str(legacy).unwrap();
        assert_eq!(me.role, Role::Member);
        assert!(me.permissions.is_empty());
        let profile = me.to_profile();
        assert_eq!(profile.role, Role::Member);
        assert_eq!(profile.permissions, Role::Member.permissions());
    }

    #[test]
    fn user_management_and_setup_dtos_round_trip() {
        assert_eq!(slugify_organization("  Acme Corp, Inc.! "), "acme-corp-inc");
        assert_eq!(
            slugify_organization("Valerie  Labs 2026"),
            "valerie-labs-2026"
        );
        assert_eq!(slugify_organization("---"), "");

        let org = Organization {
            name: "Acme Corp".into(),
            slug: "acme-corp".into(),
            created_at: Timestamp::UNIX_EPOCH,
        };
        let setup = AuthSetupStatus {
            needs_setup: false,
            organization: Some(org),
        };
        assert_eq!(
            serde_json::from_str::<AuthSetupStatus>(&serde_json::to_string(&setup).unwrap())
                .unwrap(),
            setup
        );

        let create: CreateUserRequest = serde_json::from_str(
            r#"{"email":"a@example.com","name":"Alice","password":"very long password"}"#,
        )
        .unwrap();
        assert_eq!(create.role, Role::Member);

        let update = UpdateUserRequest {
            name: Some("Alice B".into()),
            role: Some(Role::Lead),
            sdlc_role: Some(SdlcRole::Architect),
            disabled: None,
        };
        let encoded = serde_json::to_string(&update).unwrap();
        assert!(!encoded.contains("disabled"));
        assert!(encoded.contains("\"sdlc_role\":\"architect\""));
        assert_eq!(
            serde_json::from_str::<UpdateUserRequest>(&encoded).unwrap(),
            update
        );
    }

    #[test]
    fn sdlc_roles_and_role_models_round_trip_with_defaults() {
        for role in SdlcRole::ALL {
            assert_eq!(role.as_str().parse::<SdlcRole>().unwrap(), role);
            assert_eq!(
                role.as_str().to_uppercase().parse::<SdlcRole>().unwrap(),
                role
            );
            assert!(!role.label().is_empty());
        }
        assert!("manager".parse::<SdlcRole>().is_err());

        // Legacy empty JSON populates every role with the default governed model.
        let legacy: SdlcRoleModels = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy, SdlcRoleModels::default());
        for role in SdlcRole::ALL {
            assert_eq!(legacy.model_for(role), DEFAULT_GOVERNED_MODEL);
        }

        let mut models = SdlcRoleModels::default();
        models.set_for(SdlcRole::Developer, "gemini-3.5-flash-lite".into());
        models.set_for(SdlcRole::Security, "claude-sonnet-5-5".into());
        let json = serde_json::to_string(&models).unwrap();
        let back: SdlcRoleModels = serde_json::from_str(&json).unwrap();
        assert_eq!(back, models);
        assert_eq!(back.model_for(SdlcRole::Developer), "gemini-3.5-flash-lite");
        assert_eq!(back.model_for(SdlcRole::Security), "claude-sonnet-5-5");
        assert_eq!(back.model_for(SdlcRole::Architect), DEFAULT_GOVERNED_MODEL);
    }
}
