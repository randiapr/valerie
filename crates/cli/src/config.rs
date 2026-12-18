// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The CLI's settings file, `~/.config/valerie/config.toml`. Every key is optional, and flags
//! and env vars win over it. Model selection is governed by the dashboard per Core SDLC Role, so
//! any legacy `model` key in `config.toml` is ignored with a notice.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;

use crate::fs;

pub const DEFAULT_BACKEND: &str = "http://127.0.0.1:8787";

/// `config.toml`. Unknown keys, such as the old `rtk_path`, are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub backend_url: Option<String>,
    /// Legacy key kept only so we can warn that models are governed by the dashboard.
    pub model: Option<String>,
    pub max_turns: Option<u32>,
}

impl FileConfig {
    pub fn load(dir: Option<&Path>) -> Self {
        let Some(path) = dir.map(|d| d.join("config.toml")) else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                eprintln!("warning: ignoring {}: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// Parses `dir/config.toml`, returning `Ok(None)` if the file does not exist and `Err` if it
    /// is unreadable or invalid TOML (for `valerie doctor`).
    pub fn check(dir: &Path) -> Result<Option<Self>, String> {
        let path = dir.join("config.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str::<Self>(&text)
                .map(Some)
                .map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }
}

/// `$XDG_CONFIG_HOME/valerie`, else `~/.config/valerie`.
pub fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("valerie"))
}

/// Validates and normalizes a backend URL (`host:port` implies `http://host:port`; strips trailing
/// `/`).
pub fn validate_backend_url(input: &str) -> Result<String, String> {
    let input = input.trim();
    let full = if input.contains("://") {
        input.to_owned()
    } else {
        format!("http://{input}")
    };
    match reqwest::Url::parse(&full) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
            Ok(full.trim_end_matches('/').to_owned())
        }
        _ => Err(format!(
            "{input} isn't a backend URL; for example http://127.0.0.1:8787"
        )),
    }
}

fn edit_doc(
    dir: &Path,
    mutate: impl FnOnce(&mut toml_edit::DocumentMut),
) -> anyhow::Result<PathBuf> {
    let path = dir.join("config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("{} isn't valid TOML", path.display()))?;
    mutate(&mut doc);
    fs::write_atomic(&path, doc.to_string().as_bytes(), false)?;
    Ok(path)
}

/// Sets a string `key` to `value` in `dir/config.toml` atomically, preserving comments.
pub fn save(dir: &Path, key: &str, value: &str) -> anyhow::Result<PathBuf> {
    edit_doc(dir, |doc| {
        doc[key] = toml_edit::value(value);
    })
}

/// Sets an integer `key` to `value` in `dir/config.toml` atomically, preserving comments.
pub fn save_u32(dir: &Path, key: &str, value: u32) -> anyhow::Result<PathBuf> {
    edit_doc(dir, |doc| {
        doc[key] = toml_edit::value(i64::from(value));
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_creates_the_file_and_keeps_what_else_is_in_it() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("valerie");

        let path = save(&dir, "backend_url", "http://a:8787").unwrap();
        assert_eq!(
            FileConfig::load(Some(&dir)).backend_url.as_deref(),
            Some("http://a:8787")
        );

        std::fs::write(
            &path,
            "# my settings\nbackend_url = \"http://a:8787\" # the old one\nmax_turns = 40\nrtk_path = \"x\"\n",
        )
        .unwrap();
        save(&dir, "backend_url", "http://b:8787").unwrap();
        save_u32(&dir, "max_turns", 50).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my settings"), "{text}");
        assert!(text.contains("rtk_path"), "{text}");
        let file = FileConfig::load(Some(&dir));
        assert_eq!(file.backend_url.as_deref(), Some("http://b:8787"));
        assert_eq!(file.max_turns, Some(50));
    }

    #[test]
    fn save_leaves_a_broken_file_alone() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        std::fs::write(&path, "backend_url = \n").unwrap();
        assert!(save(home.path(), "backend_url", "http://127.0.0.1:8787").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "backend_url = \n");
    }

    #[test]
    fn validates_backend_urls() {
        assert_eq!(
            validate_backend_url("http://127.0.0.1:8787/").as_deref(),
            Ok("http://127.0.0.1:8787")
        );
        assert_eq!(
            validate_backend_url("localhost:8787").as_deref(),
            Ok("http://localhost:8787")
        );
        assert!(validate_backend_url("ftp://h").is_err());
        assert!(validate_backend_url("http://").is_err());
        assert!(validate_backend_url("not a url").is_err());
    }
}
