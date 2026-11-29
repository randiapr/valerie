// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The CLI's settings file, `~/.config/valerie/config.toml`. Every key is optional, and flags
//! and env vars win over it. The setup prompt writes `backend_url` and `model` back to it.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;

pub const DEFAULT_BACKEND: &str = "http://127.0.0.1:8787";

/// `config.toml`. Unknown keys, such as the old `rtk_path`, are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub backend_url: Option<String>,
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
}

/// `$XDG_CONFIG_HOME/valerie`, else `~/.config/valerie`.
pub fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("valerie"))
}

/// Sets `key` to `value` in `dir/config.toml` and returns the file's path. The rest of the file,
/// comments included, stays as it was.
pub fn save(dir: &Path, key: &str, value: &str) -> anyhow::Result<PathBuf> {
    let path = dir.join("config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("{} isn't valid TOML", path.display()))?;
    doc[key] = toml_edit::value(value);
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    std::fs::write(&path, doc.to_string())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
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
        save(&dir, "model", "gemini-3.5-flash-lite").unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my settings"), "{text}");
        assert!(text.contains("rtk_path"), "{text}");
        let file = FileConfig::load(Some(&dir));
        assert_eq!(file.backend_url.as_deref(), Some("http://b:8787"));
        assert_eq!(file.model.as_deref(), Some("gemini-3.5-flash-lite"));
        assert_eq!(file.max_turns, Some(40));
    }

    #[test]
    fn save_leaves_a_broken_file_alone() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        std::fs::write(&path, "backend_url = \n").unwrap();
        assert!(save(home.path(), "model", "claude-opus-5-5").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "backend_url = \n");
    }
}
