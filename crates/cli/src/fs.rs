// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Durable, atomic, symlink-safe file persistence for CLI credentials, settings, trust store, and
//! prompt history.
//!
//! Writes stage bytes into a PID-scoped sibling opened with `create_new(true)` (refusing existing
//! files and symlinks), `fsync` the staged file, publish it with `std::fs::rename`, tighten
//! owner-only permissions when `private` is set (`0600` file, `0700` directory on Unix), and
//! `fsync` the parent directory on Unix.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

/// Maximum number of prompt history entries persisted across sessions.
const MAX_HISTORY_ENTRIES: usize = 1_000;

/// Atomically replaces `path` with `bytes`. When `private` is `true`, the file is created mode
/// `0600` and its parent directory is tightened to `0700` on Unix.
pub fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> anyhow::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let staged = write_staged(path, bytes, private)?;
    if let Err(e) = std::fs::rename(&staged, path) {
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| format!("publishing {}", path.display()));
    }
    if private {
        restrict_to_owner(path, parent)?;
    }
    sync_dir_where_supported(parent)
}

fn write_staged(path: &Path, bytes: &[u8], private: bool) -> anyhow::Result<PathBuf> {
    let file_name = path.file_name().unwrap_or_default();
    let pid = std::process::id();
    for attempt in 0u32..64 {
        let mut name = OsString::from(".");
        name.push(file_name);
        name.push(format!(".{pid}.{attempt}.tmp"));
        let staged = path.with_file_name(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut file = match options.open(&staged) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating {}", staged.display())),
        };
        if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&staged);
            return Err(e).with_context(|| format!("writing {}", staged.display()));
        }
        return Ok(staged);
    }
    bail!("no free staging file name next to {}", path.display())
}

fn restrict_to_owner(path: &Path, dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("restricting {}", path.display()))?;
        }
        if dir.exists() {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("restricting {}", dir.display()))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (path, dir);
    Ok(())
}

fn sync_dir_where_supported(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let handle = std::fs::File::open(dir)
            .with_context(|| format!("opening {} to sync it", dir.display()))?;
        handle
            .sync_all()
            .with_context(|| format!("syncing {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Loads prompt history entries (newest last). Multi-line entries are stored as JSON lines, with
/// fallback support for legacy plain-text rustyline history files.
pub fn load_history(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "#V2" {
            continue;
        }
        if let Ok(decoded) = serde_json::from_str::<String>(trimmed) {
            if !decoded.trim().is_empty() {
                entries.push(decoded);
            }
        } else {
            entries.push(line.replace("\\n", "\n"));
        }
    }
    if entries.len() > MAX_HISTORY_ENTRIES {
        entries.drain(..entries.len() - MAX_HISTORY_ENTRIES);
    }
    entries
}

/// Persists prompt history entries atomically, bounded to [`MAX_HISTORY_ENTRIES`].
pub fn save_history(path: &Path, entries: &[String]) -> anyhow::Result<()> {
    let start = entries.len().saturating_sub(MAX_HISTORY_ENTRIES);
    let mut out = String::new();
    for entry in &entries[start..] {
        if entry.trim().is_empty() {
            continue;
        }
        out.push_str(&serde_json::to_string(entry)?);
        out.push('\n');
    }
    write_atomic(path, out.as_bytes(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_replaces_without_leaving_staging_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("valerie");
        let path = dir.join("config.toml");

        write_atomic(&path, b"first = 1\n", false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first = 1\n");

        write_atomic(&path, b"second = 2\n", true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second = 2\n");

        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml"]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_staged_skips_preexisting_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("credentials.json");
        let decoy = tmp.path().join("decoy");
        std::fs::write(&decoy, b"untouched").unwrap();
        let first_stage = tmp
            .path()
            .join(format!(".credentials.json.{}.0.tmp", std::process::id()));
        std::os::unix::fs::symlink(&decoy, &first_stage).unwrap();

        write_atomic(&target, b"{\"ok\":true}", true).unwrap();
        assert_eq!(std::fs::read_to_string(&decoy).unwrap(), "untouched");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"ok\":true}");
    }

    #[test]
    fn history_round_trips_multiline_and_caps_size() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("history");

        let mut items: Vec<String> = (0..1_050).map(|i| format!("prompt {i}")).collect();
        items.push("line one\nline two".into());
        save_history(&path, &items).unwrap();

        let loaded = load_history(&path);
        assert_eq!(loaded.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(
            loaded.last().map(String::as_str),
            Some("line one\nline two")
        );
    }
}
