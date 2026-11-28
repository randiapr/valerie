// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Types shared by the valerie CLI, backend and dashboard.
//!
//! This crate stays free of tokio/rig so it also compiles to `wasm32-unknown-unknown`.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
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
    pub ts: DateTime<Utc>,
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
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub model: String,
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
    pub when: Option<DateTime<Utc>>,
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
    /// What rtk-proxy saved on this session's model calls, when it is in the path.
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
    pub expires_at: DateTime<Utc>,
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
    /// The upstream answered its health check.
    pub upstream_ok: bool,
    /// The upstream is rtk-proxy, so Anthropic traffic is compressed (Gemini traffic goes to
    /// Google directly).
    pub compressed: bool,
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
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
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
}
