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

/// Narrowing options passed to `rtk recall`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecallOptions<'a> {
    /// Return the complete stored output instead of starting after the shown lines.
    pub full: bool,
    /// Start from this 1-based line (mutually exclusive with `lines`).
    pub from: Option<usize>,
    /// Return only the first N lines (mutually exclusive with `from`).
    pub lines: Option<usize>,
    /// Keep only lines matching this regex (rtk falls back to literal match on invalid regex).
    pub grep: Option<&'a str>,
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
            .env("RTK_TELEMETRY_DISABLED", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Some(cmd)
    }

    /// `rtk --version`, e.g. `rtk 1.4.0`.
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
        // Scrub RTK_REWRITE_HOST so an inherited value cannot relax rtk's approval gate,
        // and pass `--` so commands starting with `-` (e.g. `--help`) are not parsed as flags.
        cmd.env_remove("RTK_REWRITE_HOST")
            .args(["rewrite", "--"])
            .arg(command);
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
        self.recall_with(hash, RecallOptions::default(), cwd).await
    }

    /// `rtk recall [flags] -- <hash>`: output rtk elided, narrowed by `opts`.
    pub async fn recall_with(
        &self,
        hash: &str,
        opts: RecallOptions<'_>,
        cwd: &Path,
    ) -> Result<String, String> {
        let mut cmd = self
            .command(cwd)
            .ok_or_else(|| "rtk is not installed".to_owned())?;
        cmd.arg("recall").args(recall_args(hash, opts));
        let out = tokio::time::timeout(RTK_CALL_TIMEOUT, cmd.output())
            .await
            .map_err(|_| "rtk recall timed out".to_owned())?
            .map_err(|e| format!("rtk recall failed: {e}"))?;
        if out.status.success() {
            let mut body = String::from_utf8_lossy(&out.stdout).into_owned();
            let note = String::from_utf8_lossy(&out.stderr);
            let note = note.trim();
            if body.is_empty() && opts.grep.is_some() {
                body = "(no lines matched)".to_owned();
            }
            if !note.is_empty() {
                if !body.is_empty() && !body.ends_with('\n') {
                    body.push('\n');
                }
                body.push_str(note);
            }
            Ok(body)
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

fn recall_args(hash: &str, opts: RecallOptions<'_>) -> Vec<String> {
    let mut args = Vec::new();
    if opts.full {
        args.push("--full".to_owned());
    } else if let Some(from) = opts.from {
        args.push("--from".to_owned());
        args.push(from.to_string());
    } else if let Some(lines) = opts.lines {
        args.push("--lines".to_owned());
        args.push(lines.to_string());
    }
    if let Some(grep) = opts.grep.filter(|g| !g.is_empty()) {
        args.push("--grep".to_owned());
        args.push(grep.to_owned());
    }
    args.push("--".to_owned());
    args.push(hash.to_owned());
    args
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let suffix = std::env::consts::EXE_SUFFIX;
    let file_name = if !suffix.is_empty() && !name.ends_with(suffix) {
        format!("{name}{suffix}")
    } else {
        name.to_owned()
    };
    std::env::split_paths(&path)
        .map(|dir| dir.join(&file_name))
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
    fn recall_args_builds_expected_flags() {
        assert_eq!(
            recall_args("abc123", RecallOptions::default()),
            ["--", "abc123"]
        );
        assert_eq!(
            recall_args(
                "abc123",
                RecallOptions {
                    full: true,
                    from: Some(10),
                    lines: None,
                    grep: Some("error"),
                },
            ),
            ["--full", "--grep", "error", "--", "abc123"]
        );
        assert_eq!(
            recall_args(
                "abc123",
                RecallOptions {
                    full: false,
                    from: Some(25),
                    lines: None,
                    grep: Some(""),
                },
            ),
            ["--from", "25", "--", "abc123"]
        );
        assert_eq!(
            recall_args(
                "abc123",
                RecallOptions {
                    full: false,
                    from: None,
                    lines: Some(40),
                    grep: None,
                },
            ),
            ["--lines", "40", "--", "abc123"]
        );
    }

    #[test]
    fn parses_gain_summary() {
        let json = br#"{"summary":{"total_commands":1,"total_input":81,"total_output":13,
            "total_saved":68,"avg_savings_pct":83.9,"total_time_ms":2,"avg_time_ms":2,
            "oversized_excluded":0},"output_accounting":{"scope":"project","recall_events":1}}"#;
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

    fn rtk_at_least(version: &str, want: (u32, u32, u32)) -> bool {
        let raw = version
            .trim()
            .strip_prefix("rtk ")
            .unwrap_or(version.trim())
            .split_whitespace()
            .next()
            .unwrap_or_default();
        let mut parts = raw.split('.');
        let parsed = (
            parts.next().and_then(|s| s.parse::<u32>().ok()),
            parts.next().and_then(|s| s.parse::<u32>().ok()),
            parts.next().and_then(|s| s.parse::<u32>().ok()),
        );
        matches!(parsed, (Some(a), Some(b), Some(c)) if (a, b, c) >= want)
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
        // Leading `-` must not be parsed by `rtk rewrite` as its own flag (e.g. `--help`).
        assert_eq!(rtk.rewrite("--help", &dir).await, Rewrite::Unchanged);
        // v1.3.0 added infrastructure filters (terraform, opentofu, nix, ansible).
        if let Some(ver) = rtk.version().await {
            if rtk_at_least(&ver, (1, 3, 0)) {
                assert_eq!(
                    rtk.rewrite("terraform plan", &dir).await,
                    Rewrite::Rewritten("rtk terraform plan".into())
                );
            }
            // v1.4.0 excludes diff-bearing `jj log` flags and drops leading `run` on `jest`.
            if rtk_at_least(&ver, (1, 4, 0)) {
                assert_eq!(
                    rtk.rewrite("jj log", &dir).await,
                    Rewrite::Rewritten("rtk jj log".into())
                );
                assert_eq!(rtk.rewrite("jj log -p", &dir).await, Rewrite::Unchanged);
                assert_eq!(
                    rtk.rewrite("npx jest run", &dir).await,
                    Rewrite::Rewritten("rtk jest".into())
                );
            }
        }
    }

    /// The rtk this wrapper is checked against is pinned across local install, backend and
    /// runner Docker images, NOTICE and README.
    #[test]
    fn rtk_pin_is_the_same_everywhere() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap();
        let commit_after = |text: &str, key: &str| -> String {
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
        let version_in = |text: &str, file: &str| -> String {
            text.lines()
                .find_map(|l| l.trim().strip_prefix("ARG RTK_VERSION="))
                .unwrap_or_else(|| panic!("{file} must define ARG RTK_VERSION"))
                .to_owned()
        };
        let justfile_text = read("justfile");
        let backend_df = read("crates/backend/Dockerfile");
        let runner_df = read("crates/runner/Dockerfile");
        let notice_text = read("NOTICE");
        let readme_text = read("README.md");

        let justfile = commit_after(&justfile_text, "rtk_rev");
        let backend_rev = commit_after(&backend_df, "ARG RTK_REV");
        let runner_rev = commit_after(&runner_df, "ARG RTK_REV");
        assert_eq!(
            justfile, backend_rev,
            "justfile rtk_rev vs backend Dockerfile RTK_REV"
        );
        assert_eq!(
            backend_rev, runner_rev,
            "backend Dockerfile RTK_REV vs runner Dockerfile RTK_REV"
        );
        assert!(
            notice_text.contains(&backend_rev),
            "NOTICE must name pinned commit {backend_rev}"
        );
        assert!(
            notice_text.contains("crates/backend/Dockerfile")
                && notice_text.contains("crates/runner/Dockerfile"),
            "NOTICE must name both backend and runner Dockerfiles"
        );

        let tag = version_in(&backend_df, "crates/backend/Dockerfile");
        let runner_tag = version_in(&runner_df, "crates/runner/Dockerfile");
        assert_eq!(
            tag, runner_tag,
            "backend Dockerfile RTK_VERSION vs runner Dockerfile RTK_VERSION"
        );
        let semver = tag.strip_prefix('v').unwrap_or(&tag);
        assert!(
            justfile_text.contains(&format!("tag {tag}")),
            "justfile comment must name tag {tag}"
        );
        assert!(
            notice_text.contains(&format!("rtk {semver}")),
            "NOTICE must name rtk {semver}"
        );
        assert!(
            readme_text.contains(&format!("`{tag}`")),
            "README.md must name tag `{tag}`"
        );
    }
}
