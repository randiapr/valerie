// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Running shell commands for the agent: workspace cwd, scrubbed environment, timeout,
//! and an output cap.
//!
//! This is not a sandbox. The command can still read and write anything the user running
//! valerie can. Server-side runs need container isolation before untrusted use.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// Environment variables passed through to commands. Everything else is dropped, so API keys
/// and storage credentials never reach model-chosen commands.
const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "SHELL",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOPATH",
    "GOROOT",
    "JAVA_HOME",
    "NVM_DIR",
    "PYENV_ROOT",
    "VIRTUAL_ENV",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
];

#[derive(Debug, Clone)]
pub struct ExecLimits {
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    /// Captured bytes kept (head + tail) across stdout and stderr.
    pub max_output_bytes: usize,
}

impl Default for ExecLimits {
    fn default() -> Self {
        Self {
            default_timeout: Duration::from_secs(120),
            max_timeout: Duration::from_secs(600),
            max_output_bytes: 64 * 1024,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecOutput {
    /// `None` when killed by a signal or the timeout.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

pub async fn run_shell(
    command: &str,
    cwd: &Path,
    timeout: Duration,
    limits: &ExecLimits,
) -> std::io::Result<ExecOutput> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in ENV_ALLOWLIST {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd.env("TERM", "dumb")
        .env("NO_COLOR", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("RTK_TELEMETRY_DISABLED", "1");
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn()?;
    let pid = child.id();
    let half = limits.max_output_bytes / 2;
    let stdout = tokio::spawn(read_capped(child.stdout.take(), half));
    let stderr = tokio::spawn(read_capped(child.stderr.take(), half));

    let (exit_code, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => (status?.code(), false),
        Err(_) => {
            kill_group(pid);
            let _ = child.kill().await;
            (None, true)
        }
    };
    let (out, out_trunc) = stdout.await.unwrap_or_default();
    let (err, err_trunc) = stderr.await.unwrap_or_default();
    Ok(ExecOutput {
        exit_code,
        timed_out,
        stdout: out,
        stderr: err,
        truncated: out_trunc || err_trunc,
    })
}

/// Kills the whole process group so `sh -c 'a | b'` children die too.
fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        // SAFETY: plain syscall; a stale pgid at worst returns ESRCH.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Reads a stream fully, keeping the first and last `cap / 2` bytes.
async fn read_capped<R: AsyncRead + Unpin>(reader: Option<R>, cap: usize) -> (String, bool) {
    let Some(mut reader) = reader else {
        return (String::new(), false);
    };
    let keep = cap.max(2) / 2;
    let mut head = Vec::new();
    let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
    let mut dropped = 0usize;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &chunk[..n] {
                    if head.len() < keep {
                        head.push(b);
                    } else {
                        tail.push_back(b);
                        if tail.len() > keep {
                            tail.pop_front();
                            dropped += 1;
                        }
                    }
                }
            }
        }
    }
    let mut text = String::from_utf8_lossy(&head).into_owned();
    if dropped > 0 {
        text.push_str(&format!("\n… [{dropped} bytes omitted] …\n"));
    }
    text.push_str(&String::from_utf8_lossy(tail.make_contiguous()));
    (text, dropped > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_exit_code_and_output() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_shell(
            "echo out; echo err >&2; exit 3",
            dir.path(),
            Duration::from_secs(5),
            &ExecLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, Some(3));
        assert_eq!(out.stdout.trim(), "out");
        assert_eq!(out.stderr.trim(), "err");
        assert!(!out.timed_out);
    }

    #[tokio::test]
    async fn scrubs_secrets_from_env() {
        // SAFETY: test-local env var; no other test reads it.
        unsafe { std::env::set_var("VALERIE_TEST_SECRET", "hunter2") };
        let dir = tempfile::tempdir().unwrap();
        let out = run_shell(
            "echo \"[$VALERIE_TEST_SECRET]\"",
            dir.path(),
            Duration::from_secs(5),
            &ExecLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(out.stdout.trim(), "[]");
    }

    #[tokio::test]
    async fn disables_rtk_telemetry_in_shell_env() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_shell(
            "echo \"$RTK_TELEMETRY_DISABLED\"",
            dir.path(),
            Duration::from_secs(5),
            &ExecLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(out.stdout.trim(), "1");
    }

    #[tokio::test]
    async fn times_out() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_shell(
            "sleep 5",
            dir.path(),
            Duration::from_millis(200),
            &ExecLimits::default(),
        )
        .await
        .unwrap();
        assert!(out.timed_out);
        assert_eq!(out.exit_code, None);
    }

    #[tokio::test]
    async fn caps_output() {
        let dir = tempfile::tempdir().unwrap();
        let limits = ExecLimits {
            max_output_bytes: 200,
            ..ExecLimits::default()
        };
        let out = run_shell("seq 1 10000", dir.path(), Duration::from_secs(5), &limits)
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(out.stdout.len() < 400);
        assert!(out.stdout.starts_with("1\n"));
        assert!(out.stdout.trim_end().ends_with("10000"));
    }
}
