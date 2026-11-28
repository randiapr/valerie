// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Per-run workspace directories: `<data_dir>/workspaces/<run_id>`, optionally a shallow
//! clone of a repo.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use valerie_types::RunId;

const CLONE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("invalid repo URL `{0}`: use an https://, ssh:// or git@ URL")]
    InvalidRepo(String),
    #[error("creating workspace: {0}")]
    Io(#[from] std::io::Error),
    #[error("git clone failed: {0}")]
    Clone(String),
}

pub fn workspace_dir(data_dir: &Path, run_id: RunId) -> PathBuf {
    data_dir.join("workspaces").join(run_id.to_string())
}

/// Only network URLs; rejects local paths, `file://` and anything git could read as an option.
pub fn validate_repo(url: &str) -> Result<(), WorkspaceError> {
    let ok = (url.starts_with("https://") || url.starts_with("ssh://") || url.starts_with("git@"))
        && !url.chars().any(|c| c.is_whitespace() || c.is_control());
    if ok {
        Ok(())
    } else {
        Err(WorkspaceError::InvalidRepo(url.to_owned()))
    }
}

pub async fn prepare(dir: &Path, repo: Option<&str>) -> Result<(), WorkspaceError> {
    tokio::fs::create_dir_all(dir).await?;
    let Some(url) = repo else {
        return Ok(());
    };
    validate_repo(url)?;
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(["clone", "--depth", "1", "--", url, "."])
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(CLONE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| WorkspaceError::Clone("timed out".to_owned()))??;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(WorkspaceError::Clone(stderr.trim().to_owned()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_urls() {
        assert!(validate_repo("https://github.com/org/repo.git").is_ok());
        assert!(validate_repo("git@github.com:org/repo.git").is_ok());
        assert!(validate_repo("--upload-pack=touch /tmp/x").is_err());
        assert!(validate_repo("/etc").is_err());
        assert!(validate_repo("file:///etc").is_err());
        assert!(validate_repo("https://x.com/a b").is_err());
    }
}
