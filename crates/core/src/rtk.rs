// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Thin wrapper over the `rtk` binary. rtk has no stable library API, so it is always
//! called as a subprocess.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;
use valerie_types::RtkSavings;

const RTK_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// What `rtk rewrite <cmd>` decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rewrite {
    /// Run this command instead (exit 0 or 3).
    Rewritten(String),
    /// No rtk equivalent; run the original (exit 1).
    Unchanged,
    /// A deny/pipeline rule matched; don't run it (exit 2).
    Blocked(String),
}

impl Rewrite {
    /// Maps `rtk rewrite`'s documented exit-code contract.
    pub fn from_exit(code: Option<i32>, stdout: &str, stderr: &str, original: &str) -> Self {
        let printed = stdout.trim();
        match code {
            Some(0 | 3) if !printed.is_empty() && printed != original.trim() => {
                Self::Rewritten(printed.to_owned())
            }
            Some(0 | 3 | 1) => Self::Unchanged,
            Some(2) => {
                let msg = [printed, stderr.trim()]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .unwrap_or("command denied by an rtk/permission rule");
                Self::Blocked(msg.to_owned())
            }
            // rtk crashed or an unknown code: fail open, like rtk's own hooks.
            _ => Self::Unchanged,
        }
    }
}

/// Located rtk binary (or `None` when rtk isn't installed, in which case tools fall back to
/// running commands unfiltered).
#[derive(Debug, Clone, Default)]
pub struct Rtk {
    bin: Option<PathBuf>,
}

impl Rtk {
    /// Uses `explicit` if given, else looks for `rtk` on `PATH`.
    pub fn detect(explicit: Option<PathBuf>) -> Self {
        let bin = explicit
            .filter(|p| p.is_file())
            .or_else(|| find_on_path("rtk"));
        Self { bin }
    }

    pub fn disabled() -> Self {
        Self { bin: None }
    }

    pub fn path(&self) -> Option<&Path> {
        self.bin.as_deref()
    }

    pub fn is_available(&self) -> bool {
        self.bin.is_some()
    }

    fn command(&self, cwd: &Path) -> Option<Command> {
        let mut cmd = Command::new(self.bin.as_ref()?);
        cmd.current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Some(cmd)
    }

    /// `rtk --version`, e.g. `rtk 1.2.1`.
    pub async fn version(&self) -> Option<String> {
        let mut cmd = self.command(Path::new("."))?;
        cmd.arg("--version");
        let out = tokio::time::timeout(RTK_CALL_TIMEOUT, cmd.output())
            .await
            .ok()?
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// Asks rtk for its token-optimized equivalent of `command`.
    pub async fn rewrite(&self, command: &str, cwd: &Path) -> Rewrite {
        let Some(mut cmd) = self.command(cwd) else {
            return Rewrite::Unchanged;
        };
        cmd.arg("rewrite").arg(command);
        match tokio::time::timeout(RTK_CALL_TIMEOUT, cmd.output()).await {
            Ok(Ok(out)) => Rewrite::from_exit(
                out.status.code(),
                &String::from_utf8_lossy(&out.stdout),
                &String::from_utf8_lossy(&out.stderr),
                command,
            ),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "rtk rewrite failed to start; running unchanged");
                Rewrite::Unchanged
            }
            Err(_) => {
                tracing::warn!("rtk rewrite timed out; running unchanged");
                Rewrite::Unchanged
            }
        }
    }

    /// `rtk recall <hash>`: output rtk elided from an earlier command.
    pub async fn recall(&self, hash: &str, cwd: &Path) -> Result<String, String> {
        let mut cmd = self
            .command(cwd)
            .ok_or_else(|| "rtk is not installed".to_owned())?;
        cmd.arg("recall").arg(hash);
        let out = tokio::time::timeout(RTK_CALL_TIMEOUT, cmd.output())
            .await
            .map_err(|_| "rtk recall timed out".to_owned())?
            .map_err(|e| format!("rtk recall failed: {e}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
        }
    }

    /// Savings rtk tracked for commands run in `dir` (`rtk gain --project --format json`).
    pub async fn project_savings(&self, dir: &Path) -> Option<RtkSavings> {
        let mut cmd = self.command(dir)?;
        cmd.args(["gain", "--project", "--format", "json"]);
        let out = tokio::time::timeout(RTK_CALL_TIMEOUT, cmd.output())
            .await
            .ok()?
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_gain(&out.stdout)
    }
}

#[derive(Deserialize)]
struct Gain {
    summary: GainSummary,
}

#[derive(Deserialize)]
struct GainSummary {
    #[serde(default)]
    total_commands: u64,
    #[serde(default)]
    total_input: u64,
    #[serde(default)]
    total_output: u64,
    #[serde(default)]
    total_saved: u64,
}

fn parse_gain(json: &[u8]) -> Option<RtkSavings> {
    let g: Gain = serde_json::from_slice(json).ok()?;
    Some(RtkSavings {
        commands: g.summary.total_commands,
        input_tokens: g.summary.total_input,
        output_tokens: g.summary.total_output,
        saved_tokens: g.summary.total_saved,
    })
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_exit_code_contract() {
        let cases = [
            (
                Some(0),
                "rtk git status\n",
                "",
                "git status",
                Rewrite::Rewritten("rtk git status".into()),
            ),
            (
                Some(3),
                "rtk cargo test",
                "",
                "cargo test",
                Rewrite::Rewritten("rtk cargo test".into()),
            ),
            // Already in rtk form: comes back as itself.
            (
                Some(3),
                "rtk git log",
                "",
                "rtk git log",
                Rewrite::Unchanged,
            ),
            (Some(1), "", "", "echo hi", Rewrite::Unchanged),
            (
                Some(2),
                "",
                "",
                "rm -rf /",
                Rewrite::Blocked("command denied by an rtk/permission rule".into()),
            ),
            (
                Some(2),
                "routed to review",
                "",
                "x",
                Rewrite::Blocked("routed to review".into()),
            ),
            (None, "", "", "x", Rewrite::Unchanged),
            (Some(101), "", "panic", "x", Rewrite::Unchanged),
        ];
        for (code, out, err, original, want) in cases {
            assert_eq!(
                Rewrite::from_exit(code, out, err, original),
                want,
                "{code:?} {out:?}"
            );
        }
    }

    #[test]
    fn parses_gain_summary() {
        let json = br#"{"summary":{"total_commands":1,"total_input":81,"total_output":13,
            "total_saved":68,"avg_savings_pct":83.9,"total_time_ms":2}}"#;
        assert_eq!(
            parse_gain(json),
            Some(RtkSavings {
                commands: 1,
                input_tokens: 81,
                output_tokens: 13,
                saved_tokens: 68
            })
        );
    }

    /// Exercises the real binary when it's installed.
    #[tokio::test]
    async fn real_rtk_rewrites_git_status() {
        let rtk = Rtk::detect(None);
        if !rtk.is_available() {
            eprintln!("rtk not installed; skipping");
            return;
        }
        let dir = std::env::temp_dir();
        assert_eq!(
            rtk.rewrite("git status", &dir).await,
            Rewrite::Rewritten("rtk git status".into())
        );
        assert_eq!(rtk.rewrite("echo hi", &dir).await, Rewrite::Unchanged);
    }

    /// The rtk this wrapper is checked against is pinned twice (local install and Docker image).
    #[test]
    fn rtk_pin_is_the_same_everywhere() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap();
        let quoted_after = |text: &str, key: &str| -> String {
            let line = text
                .lines()
                .find(|l| l.trim_start().starts_with(key))
                .unwrap_or_else(|| panic!("no `{key}` line"));
            line.split(['"', '='])
                .map(str::trim)
                .find(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .unwrap_or_else(|| panic!("no commit in `{line}`"))
                .to_owned()
        };
        let justfile = quoted_after(&read("justfile"), "rtk_rev");
        let dockerfile = quoted_after(&read("crates/backend/Dockerfile"), "ARG RTK_REV");
        assert_eq!(
            justfile, dockerfile,
            "justfile rtk_rev vs Dockerfile RTK_REV"
        );
    }
}
