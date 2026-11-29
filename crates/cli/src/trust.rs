// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Folders the user has said valerie may read, edit and run commands in
//! (`~/.config/valerie/trusted.json`). Trusting a folder trusts everything under it.
//! Paths are stored canonicalized, so symlinks and `..` can't reach outside a trusted one.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    trusted: Vec<PathBuf>,
}

pub struct TrustStore {
    path: PathBuf,
    file: File,
}

impl TrustStore {
    /// Loads `path`; a missing or unreadable file trusts nothing.
    pub fn load(path: PathBuf) -> Self {
        let file = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self { path, file }
    }

    /// Whether `dir` (canonical) is a trusted folder or inside one.
    pub fn is_trusted(&self, dir: &Path) -> bool {
        self.file.trusted.iter().any(|t| dir.starts_with(t))
    }

    /// Adds `dir` (canonical) and saves.
    pub fn trust(&mut self, dir: &Path) -> io::Result<()> {
        if !self.is_trusted(dir) {
            self.file.trusted.push(dir.to_owned());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_vec_pretty(&self.file).map_err(io::Error::other)?;
        std::fs::write(&self.path, json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusts_a_folder_and_what_is_under_it() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(root.join("project-other")).unwrap();
        let store_path = root.join("config/trusted.json");

        let mut store = TrustStore::load(store_path.clone());
        assert!(!store.is_trusted(&project));
        store.trust(&project).unwrap();

        let store = TrustStore::load(store_path);
        assert!(store.is_trusted(&project));
        assert!(store.is_trusted(&project.join("src")));
        // A sibling that only shares a name prefix is not inside it.
        assert!(!store.is_trusted(&root.join("project-other")));
        assert!(!store.is_trusted(&root));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_into_a_trusted_folder_is_judged_by_its_target() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let (trusted, elsewhere) = (root.join("trusted"), root.join("elsewhere"));
        std::fs::create_dir_all(&trusted).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, trusted.join("link")).unwrap();

        let mut store = TrustStore::load(root.join("trusted.json"));
        store.trust(&trusted).unwrap();
        // The caller canonicalizes the working directory, so the link resolves outside.
        let via_link = trusted.join("link").canonicalize().unwrap();
        assert!(!store.is_trusted(&via_link));
    }

    #[test]
    fn a_corrupt_file_trusts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(!TrustStore::load(path).is_trusted(Path::new("/")));
    }
}
