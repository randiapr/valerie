// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The agent's tools. File tools are confined to the run's [`Workspace`]; `shell` runs with the
//! workspace as cwd and, outside gateway sessions, goes through `rtk rewrite` so command output
//! is compacted. In gateway sessions the backend shortens long output instead, and `retrieve`
//! fetches the full text.

use std::sync::Arc;
use std::time::Duration;

use rig_core::tool::{Tool, ToolContext, ToolErrorKind, ToolExecutionError};
use serde::Deserialize;
use serde_json::{Value, json};
use valerie_types::tool_names;

use crate::exec::{ExecLimits, run_shell};
use crate::rtk::{RecallOptions, Rewrite, Rtk};
use crate::workspace::Workspace;

/// Shared by every tool of one run.
#[derive(Debug, Clone)]
pub struct ToolEnv {
    pub workspace: Workspace,
    pub rtk: Rtk,
    pub limits: ExecLimits,
    /// A gateway session: commands run unchanged and the backend shortens long output.
    pub gateway: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ToolError {
    kind: ToolErrorKind,
    message: String,
}

impl ToolError {
    fn new(kind: ToolErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(ToolErrorKind::InvalidArgs, message)
    }
}

/// Explicit constructors make the message model-visible, so the model can correct itself.
fn to_execution_error(e: ToolError) -> ToolExecutionError {
    ToolExecutionError::new(e.kind, e.message)
}

const MAX_READ_BYTES: usize = 256 * 1024;
const DEFAULT_READ_LINES: usize = 2_000;

// ---------------------------------------------------------------------------
// shell
// ---------------------------------------------------------------------------

/// The header `shell` puts above command output. Parsed back by the runtime to fill
/// `exit_code` / `rewritten` on `ToolResult` events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellHeader {
    pub exit_code: Option<i32>,
    pub rewritten: Option<String>,
}

impl ShellHeader {
    const EXIT: &'static str = "exit_code: ";
    const RTK: &'static str = "rtk_command: ";
    const SEP: &'static str = "---";

    fn render(&self, body: &str) -> String {
        let mut s = String::new();
        match self.exit_code {
            Some(c) => s.push_str(&format!("{}{c}\n", Self::EXIT)),
            None => s.push_str(&format!("{}none (killed or timed out)\n", Self::EXIT)),
        }
        if let Some(r) = &self.rewritten {
            s.push_str(&format!("{}{r}\n", Self::RTK));
        }
        s.push_str(Self::SEP);
        s.push('\n');
        s.push_str(body);
        s
    }

    /// Parses the header of a `shell` result; `None` if `output` has no header.
    pub fn parse(output: &str) -> Option<Self> {
        let mut lines = output.lines();
        let exit_code = lines.next()?.strip_prefix(Self::EXIT)?.trim().parse().ok();
        let mut rewritten = None;
        for line in lines {
            if line == Self::SEP {
                return Some(Self {
                    exit_code,
                    rewritten,
                });
            }
            if let Some(r) = line.strip_prefix(Self::RTK) {
                rewritten = Some(r.to_owned());
            }
        }
        None
    }
}

#[derive(Debug, Deserialize)]
pub struct ShellArgs {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

pub struct ShellTool(pub Arc<ToolEnv>);

impl Tool for ShellTool {
    const NAME: &'static str = "shell";
    type Args = ShellArgs;
    type Output = String;
    type Error = ToolError;

    // Fixed text per mode: tool definitions are part of the cached prompt prefix.
    fn description(&self) -> String {
        if self.0.gateway {
            "Run a shell command (sh -c) in the workspace root. Commands run non-interactively; \
             don't start servers or watchers that never exit. Long output may come back \
             shortened, ending with a hash: call the `retrieve` tool with that hash for the \
             full text."
                .to_owned()
        } else {
            "Run a shell command (sh -c) in the workspace root. Common dev commands (git, cargo, \
             npm, grep, ls, find, test runners) are transparently rewritten through rtk, which \
             compacts their output. If output says it was elided and shows `rtk recall <hash>`, \
             call the `recall` tool with that hash to see it. Commands run non-interactively; \
             don't start servers or watchers that never exit."
                .to_owned()
        }
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command line to run."},
                "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 600,
                    "description": "Kill the command after this many seconds (default 120)."}
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        to_execution_error(error)
    }

    async fn call(&self, _ctx: &mut ToolContext, args: ShellArgs) -> Result<String, ToolError> {
        let env = &self.0;
        let command = args.command.trim();
        if command.is_empty() {
            return Err(ToolError::invalid("`command` is empty"));
        }
        let cwd = env.workspace.root();
        let (to_run, rewritten) = match env.rtk.rewrite(command, cwd).await {
            Rewrite::Rewritten(r) => (r.clone(), Some(r)),
            Rewrite::Unchanged => (command.to_owned(), None),
            Rewrite::Blocked(msg) => {
                return Err(ToolError::new(
                    ToolErrorKind::PermissionDenied,
                    format!("command blocked: {msg}"),
                ));
            }
        };
        let timeout = args
            .timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(env.limits.default_timeout)
            .min(env.limits.max_timeout);

        let out = run_shell(&to_run, cwd, timeout, &env.limits)
            .await
            .map_err(|e| ToolError::new(ToolErrorKind::Other, format!("failed to start: {e}")))?;

        let mut body = out.stdout;
        if !out.stderr.is_empty() {
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str("[stderr]\n");
            body.push_str(&out.stderr);
        }
        if out.timed_out {
            body.push_str(&format!("\n[timed out after {}s]", timeout.as_secs()));
        }
        if body.trim().is_empty() {
            body = "(no output)".to_owned();
        }
        Ok(ShellHeader {
            exit_code: out.exit_code,
            rewritten,
        }
        .render(&body))
    }
}

// ---------------------------------------------------------------------------
// read_file
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ReadArgs {
    path: String,
    /// 1-based first line.
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

pub struct ReadFileTool(pub Arc<ToolEnv>);

impl Tool for ReadFileTool {
    // `Read`, not `read_file`: the backend's compression engine leaves results of a tool named
    // exactly `Read` untouched, and edits must be built from the bytes on disk.
    const NAME: &'static str = tool_names::READ;
    type Args = ReadArgs;
    type Output = String;
    type Error = ToolError;

    fn description(&self) -> String {
        "Read a text file in the workspace. Returns lines prefixed with their 1-based line \
         number and a tab. Use offset/limit for large files. The text after the tab is exact, \
         so it can be used as `old_string` for edit_file."
            .to_owned()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path relative to the workspace root."},
                "offset": {"type": "integer", "minimum": 1, "description": "First line to return (1-based)."},
                "limit": {"type": "integer", "minimum": 1, "description": "Maximum lines to return (default 2000)."}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        to_execution_error(error)
    }

    async fn call(&self, _ctx: &mut ToolContext, args: ReadArgs) -> Result<String, ToolError> {
        let path = resolve(&self.0.workspace, &args.path)?;
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(io_err(&args.path))?;
        if meta.is_dir() {
            return Err(ToolError::invalid(format!(
                "`{}` is a directory; use shell `ls` to list it",
                args.path
            )));
        }
        if meta.len() as usize > MAX_READ_BYTES * 16 && args.offset.is_none() {
            return Err(ToolError::invalid(format!(
                "`{}` is {} bytes; pass offset/limit",
                args.path,
                meta.len()
            )));
        }
        let bytes = tokio::fs::read(&path).await.map_err(io_err(&args.path))?;
        if bytes.contains(&0) {
            return Err(ToolError::invalid(format!("`{}` looks binary", args.path)));
        }
        let text = String::from_utf8_lossy(&bytes);
        let start = args.offset.unwrap_or(1).max(1);
        let limit = args.limit.unwrap_or(DEFAULT_READ_LINES).max(1);
        let total = text.lines().count();
        let mut out = String::new();
        for (i, line) in text.lines().enumerate().skip(start - 1).take(limit) {
            out.push_str(&format!("{}\t{line}\n", i + 1));
            if out.len() > MAX_READ_BYTES {
                out.push_str("… [truncated: read the rest with offset]\n");
                break;
            }
        }
        let shown_end = (start - 1 + limit).min(total);
        if shown_end < total {
            out.push_str(&format!(
                "[showing lines {start}-{shown_end} of {total}; use offset to read more]\n"
            ));
        }
        if out.is_empty() {
            out = if total == 0 {
                "(empty file)".to_owned()
            } else {
                format!("(no lines at offset {start}; file has {total} lines)")
            };
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// write_file
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct WriteArgs {
    path: String,
    content: String,
}

pub struct WriteFileTool(pub Arc<ToolEnv>);

impl Tool for WriteFileTool {
    const NAME: &'static str = "write_file";
    type Args = WriteArgs;
    type Output = String;
    type Error = ToolError;

    fn description(&self) -> String {
        "Create or overwrite a file in the workspace with `content`. Creates parent \
         directories. Prefer edit_file for changing existing files."
            .to_owned()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path relative to the workspace root."},
                "content": {"type": "string", "description": "Full file content."}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }

    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        to_execution_error(error)
    }

    async fn call(&self, _ctx: &mut ToolContext, args: WriteArgs) -> Result<String, ToolError> {
        let path = resolve(&self.0.workspace, &args.path)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(io_err(&args.path))?;
        }
        let existed = path.exists();
        tokio::fs::write(&path, args.content.as_bytes())
            .await
            .map_err(io_err(&args.path))?;
        Ok(format!(
            "{} `{}` ({} bytes)",
            if existed { "overwrote" } else { "created" },
            self.0.workspace.display_path(&path),
            args.content.len()
        ))
    }
}

// ---------------------------------------------------------------------------
// edit_file
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct EditArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

pub struct EditFileTool(pub Arc<ToolEnv>);

impl Tool for EditFileTool {
    const NAME: &'static str = "edit_file";
    type Args = EditArgs;
    type Output = String;
    type Error = ToolError;

    fn description(&self) -> String {
        "Replace exact text in a file. `old_string` must match exactly (whitespace included) \
         and be unique unless replace_all is true. Read the file first."
            .to_owned()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "old_string": {"type": "string", "description": "Exact text to replace."},
                "new_string": {"type": "string", "description": "Replacement text."},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence."}
            },
            "required": ["path", "old_string", "new_string"],
            "additionalProperties": false
        })
    }

    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        to_execution_error(error)
    }

    async fn call(&self, _ctx: &mut ToolContext, args: EditArgs) -> Result<String, ToolError> {
        if args.old_string.is_empty() {
            return Err(ToolError::invalid(
                "`old_string` is empty; use write_file to create files",
            ));
        }
        if args.old_string == args.new_string {
            return Err(ToolError::invalid(
                "`old_string` and `new_string` are identical",
            ));
        }
        let path = resolve(&self.0.workspace, &args.path)?;
        let text = tokio::fs::read_to_string(&path)
            .await
            .map_err(io_err(&args.path))?;
        let count = text.matches(&args.old_string).count();
        let updated = match (count, args.replace_all) {
            (0, _) => {
                return Err(ToolError::new(
                    ToolErrorKind::NotFound,
                    format!("`old_string` not found in `{}`", args.path),
                ));
            }
            (1, _) => text.replacen(&args.old_string, &args.new_string, 1),
            (_, true) => text.replace(&args.old_string, &args.new_string),
            (n, false) => {
                return Err(ToolError::invalid(format!(
                    "`old_string` occurs {n} times in `{}`; add context or set replace_all",
                    args.path
                )));
            }
        };
        tokio::fs::write(&path, updated)
            .await
            .map_err(io_err(&args.path))?;
        Ok(format!(
            "edited `{}` ({count} replacement{})",
            self.0.workspace.display_path(&path),
            if count == 1 { "" } else { "s" }
        ))
    }
}

// ---------------------------------------------------------------------------
// recall
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct RecallArgs {
    hash: String,
    #[serde(default)]
    full: bool,
    #[serde(default)]
    from: Option<usize>,
    #[serde(default)]
    lines: Option<usize>,
    #[serde(default)]
    grep: Option<String>,
}

pub struct RecallTool(pub Arc<ToolEnv>);

impl Tool for RecallTool {
    const NAME: &'static str = "recall";
    type Args = RecallArgs;
    type Output = String;
    type Error = ToolError;

    fn description(&self) -> String {
        "Fetch command output that rtk elided, by the hash shown in a `rtk recall <hash>` hint. \
         Optionally narrow it with `grep` (regex/substring), `from` (1-based line), `lines` \
         (first N lines), or pass `full: true` for the complete stored output."
            .to_owned()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hash": {"type": "string", "description": "The hash from the hint."},
                "full": {"type": "boolean", "description": "Return the complete output, not just the elided portion."},
                "from": {"type": "integer", "minimum": 1, "description": "Start from this 1-based line of the full output (conflicts with `lines`)."},
                "lines": {"type": "integer", "minimum": 1, "description": "Return only the first N lines of the full output (conflicts with `from`)."},
                "grep": {"type": "string", "description": "Filter recalled lines by regex (falls back to literal match)."}
            },
            "required": ["hash"],
            "additionalProperties": false
        })
    }

    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        to_execution_error(error)
    }

    async fn call(&self, _ctx: &mut ToolContext, args: RecallArgs) -> Result<String, ToolError> {
        let hash = args.hash.trim();
        if hash.is_empty() || !hash.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(ToolError::invalid(
                "`hash` must be the alphanumeric hash from the hint",
            ));
        }
        if args.from.is_some() && args.lines.is_some() {
            return Err(ToolError::invalid(
                "`from` and `lines` cannot be used together",
            ));
        }
        if matches!(args.from, Some(0)) || matches!(args.lines, Some(0)) {
            return Err(ToolError::invalid("`from` and `lines` must be >= 1"));
        }
        let grep = args
            .grep
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty());
        let opts = RecallOptions {
            full: args.full,
            from: args.from,
            lines: args.lines,
            grep,
        };
        self.0
            .rtk
            .recall_with(hash, opts, self.0.workspace.root())
            .await
            .map_err(|e| ToolError::new(ToolErrorKind::NotFound, e))
    }
}

/// Where the `remember` tool saves facts. The CLI sends them to the session's project memory
/// on the backend.
pub trait FactSink: Send + Sync {
    fn remember(&self, fact: String) -> futures::future::BoxFuture<'static, Result<(), String>>;
}

/// Longest fact `remember` accepts; the backend enforces the same limit.
pub const MAX_FACT_CHARS: usize = 2_000;

#[derive(Debug, Deserialize)]
pub struct RememberArgs {
    pub fact: String,
}

pub struct RememberTool(pub Arc<dyn FactSink>);

impl Tool for RememberTool {
    const NAME: &'static str = "remember";
    type Args = RememberArgs;
    type Output = String;
    type Error = ToolError;

    // Fixed text: tool definitions are part of the cached prompt prefix.
    fn description(&self) -> String {
        "Save one durable fact about this project to its long-term memory, for future \
         sessions: a decision, convention, command or environment detail that will still be \
         true later. Project memory can be shared with teammates, so never save secrets, \
         credentials or personal data, and don't save what is already in the repository."
            .to_owned()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"fact": {
                "type": "string",
                "description": "One self-contained fact, e.g. `The staging database listens on port 6543.`",
                "maxLength": MAX_FACT_CHARS
            }},
            "required": ["fact"],
            "additionalProperties": false
        })
    }

    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        to_execution_error(error)
    }

    async fn call(&self, _ctx: &mut ToolContext, args: RememberArgs) -> Result<String, ToolError> {
        let fact = args.fact.trim();
        if fact.is_empty() {
            return Err(ToolError::invalid("`fact` is empty"));
        }
        if fact.chars().count() > MAX_FACT_CHARS {
            return Err(ToolError::invalid(format!(
                "`fact` is longer than {MAX_FACT_CHARS} characters; save one short fact"
            )));
        }
        self.0
            .remember(fact.to_owned())
            .await
            .map_err(|e| ToolError::new(ToolErrorKind::Other, format!("not saved: {e}")))?;
        Ok("Saved to project memory.".to_owned())
    }
}

// ---------------------------------------------------------------------------
// retrieve
// ---------------------------------------------------------------------------

/// Where the `retrieve` tool gets shortened output back from. The CLI asks the session's
/// backend, which stored the original when it shortened it.
pub trait OutputSource: Send + Sync {
    fn retrieve(
        &self,
        hash: String,
        query: Option<String>,
    ) -> futures::future::BoxFuture<'static, Result<String, String>>;
}

#[derive(Debug, Deserialize)]
pub struct RetrieveArgs {
    pub hash: String,
    #[serde(default)]
    pub query: Option<String>,
}

/// Registered in every gateway session, so the tool list matches what the preamble promises;
/// without a source it says retrieval is unavailable.
pub struct RetrieveTool(pub Option<Arc<dyn OutputSource>>);

impl Tool for RetrieveTool {
    const NAME: &'static str = tool_names::RETRIEVE;
    type Args = RetrieveArgs;
    type Output = String;
    type Error = ToolError;

    // Fixed text: tool definitions are part of the cached prompt prefix.
    fn description(&self) -> String {
        "Get the full text of a tool result that was shortened before you saw it. A shortened \
         result ends with `Call retrieve with hash \"…\"`; pass that hash. Give `query` (a few \
         words) to get only the lines that mention them, with a line of context each."
            .to_owned()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hash": {"type": "string", "description": "The 16-character hash from the shortened result."},
                "query": {"type": "string", "description": "Optional words to narrow the result to matching lines."}
            },
            "required": ["hash"],
            "additionalProperties": false
        })
    }

    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        to_execution_error(error)
    }

    async fn call(&self, _ctx: &mut ToolContext, args: RetrieveArgs) -> Result<String, ToolError> {
        let hash = args.hash.trim();
        if hash.len() != 16 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ToolError::invalid(
                "`hash` must be the 16-character hash from the shortened result",
            ));
        }
        let Some(source) = &self.0 else {
            return Err(ToolError::new(
                ToolErrorKind::Other,
                "retrieval is unavailable in this session",
            ));
        };
        let query = args.query.filter(|q| !q.trim().is_empty());
        source
            .retrieve(hash.to_owned(), query)
            .await
            .map_err(|e| ToolError::new(ToolErrorKind::NotFound, format!("not retrieved: {e}")))
    }
}

fn resolve(ws: &Workspace, path: &str) -> Result<std::path::PathBuf, ToolError> {
    ws.resolve(path)
        .map_err(|e| ToolError::new(ToolErrorKind::PermissionDenied, e.to_string()))
}

fn io_err(path: &str) -> impl Fn(std::io::Error) -> ToolError + '_ {
    move |e| {
        let kind = if e.kind() == std::io::ErrorKind::NotFound {
            ToolErrorKind::NotFound
        } else {
            ToolErrorKind::Other
        };
        ToolError::new(kind, format!("`{path}`: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(dir: &std::path::Path) -> Arc<ToolEnv> {
        Arc::new(ToolEnv {
            workspace: Workspace::new(dir).unwrap(),
            rtk: Rtk::disabled(),
            limits: ExecLimits::default(),
            gateway: false,
        })
    }

    #[test]
    fn shell_header_round_trips() {
        let h = ShellHeader {
            exit_code: Some(1),
            rewritten: Some("rtk git status".into()),
        };
        let rendered = h.render("body\n---\nmore");
        assert_eq!(ShellHeader::parse(&rendered), Some(h));
        let killed = ShellHeader {
            exit_code: None,
            rewritten: None,
        };
        assert_eq!(ShellHeader::parse(&killed.render("x")), Some(killed));
        assert_eq!(ShellHeader::parse("plain output"), None);
    }

    #[tokio::test]
    async fn write_read_edit_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(dir.path());
        let mut ctx = ToolContext::default();

        WriteFileTool(env.clone())
            .call(
                &mut ctx,
                WriteArgs {
                    path: "src/lib.rs".into(),
                    content: "fn a() {}\nfn b() {}\n".into(),
                },
            )
            .await
            .unwrap();
        let read = ReadFileTool(env.clone())
            .call(
                &mut ctx,
                ReadArgs {
                    path: "src/lib.rs".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(read, "1\tfn a() {}\n2\tfn b() {}\n");

        EditFileTool(env.clone())
            .call(
                &mut ctx,
                EditArgs {
                    path: "src/lib.rs".into(),
                    old_string: "fn b() {}".into(),
                    new_string: "fn c() {}".into(),
                    replace_all: false,
                },
            )
            .await
            .unwrap();
        let text = std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap();
        assert_eq!(text, "fn a() {}\nfn c() {}\n");

        let ambiguous = EditFileTool(env.clone())
            .call(
                &mut ctx,
                EditArgs {
                    path: "src/lib.rs".into(),
                    old_string: "fn".into(),
                    new_string: "pub fn".into(),
                    replace_all: false,
                },
            )
            .await;
        assert!(ambiguous.unwrap_err().message.contains("occurs 2 times"));
    }

    #[tokio::test]
    async fn file_tools_stay_in_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let err = ReadFileTool(env(dir.path()))
            .call(
                &mut ToolContext::default(),
                ReadArgs {
                    path: "../../etc/passwd".into(),
                    offset: None,
                    limit: None,
                },
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("outside the workspace"));
    }

    #[tokio::test]
    async fn shell_reports_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let out = ShellTool(env(dir.path()))
            .call(
                &mut ToolContext::default(),
                ShellArgs {
                    command: "echo hi; exit 2".into(),
                    timeout_secs: None,
                },
            )
            .await
            .unwrap();
        let header = ShellHeader::parse(&out).unwrap();
        assert_eq!(header.exit_code, Some(2));
        assert!(out.ends_with("hi\n"));
    }

    struct Stored;

    impl OutputSource for Stored {
        fn retrieve(
            &self,
            hash: String,
            query: Option<String>,
        ) -> futures::future::BoxFuture<'static, Result<String, String>> {
            Box::pin(async move {
                match hash.as_str() {
                    "0123456789abcdef" => Ok(format!("full text, query {query:?}")),
                    _ => Err("no shortened output with that hash in this session".into()),
                }
            })
        }
    }

    async fn call(hash: &str, query: Option<&str>) -> Result<String, ToolError> {
        RetrieveTool(Some(Arc::new(Stored)))
            .call(
                &mut ToolContext::default(),
                RetrieveArgs {
                    hash: hash.into(),
                    query: query.map(str::to_owned),
                },
            )
            .await
    }

    #[tokio::test]
    async fn retrieve_checks_the_hash_and_asks_the_source() {
        assert_eq!(
            call(" 0123456789abcdef ", Some("  ")).await.unwrap(),
            "full text, query None",
            "trimmed hash, blank query dropped"
        );
        assert_eq!(
            call("0123456789abcdef", Some("error")).await.unwrap(),
            "full text, query Some(\"error\")"
        );
        let missing = call("ffffffffffffffff", None).await.unwrap_err();
        assert!(missing.to_string().contains("not retrieved"), "{missing}");
        assert!(call("../../etc", None).await.is_err(), "not a hash");

        let unavailable = RetrieveTool(None)
            .call(
                &mut ToolContext::default(),
                RetrieveArgs {
                    hash: "0123456789abcdef".into(),
                    query: None,
                },
            )
            .await
            .unwrap_err();
        assert!(unavailable.to_string().contains("unavailable"));
    }

    #[test]
    fn shell_description_depends_on_the_mode() {
        let dir = tempfile::tempdir().unwrap();
        let local = ShellTool(env(dir.path())).description();
        assert!(local.contains("recall"));
        let mut gw = (*env(dir.path())).clone();
        gw.gateway = true;
        let gateway = ShellTool(Arc::new(gw)).description();
        assert!(
            gateway.contains("retrieve") && !gateway.contains("rtk"),
            "{gateway}"
        );
    }

    #[tokio::test]
    async fn recall_validates_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let tool = RecallTool(env(dir.path()));
        let bad_hash = tool
            .call(
                &mut ToolContext::default(),
                RecallArgs {
                    hash: "../bad".into(),
                    full: false,
                    from: None,
                    lines: None,
                    grep: None,
                },
            )
            .await
            .unwrap_err();
        assert!(bad_hash.message.contains("alphanumeric"));

        let conflict = tool
            .call(
                &mut ToolContext::default(),
                RecallArgs {
                    hash: "abc123".into(),
                    full: false,
                    from: Some(10),
                    lines: Some(20),
                    grep: None,
                },
            )
            .await
            .unwrap_err();
        assert!(conflict.message.contains("cannot be used together"));

        let zero = tool
            .call(
                &mut ToolContext::default(),
                RecallArgs {
                    hash: "abc123".into(),
                    full: false,
                    from: Some(0),
                    lines: None,
                    grep: None,
                },
            )
            .await
            .unwrap_err();
        assert!(zero.message.contains(">= 1"));
    }
}
