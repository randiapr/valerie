// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Folders the user has said valerie may read, edit and run commands in
//! (`~/.config/valerie/trusted.json`). Trusting a folder trusts everything under it.
//! Paths are stored canonicalized, so symlinks and `..` can't reach outside a trusted one.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fs;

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

    /// All currently trusted canonical folder paths.
    pub fn list(&self) -> &[PathBuf] {
        &self.file.trusted
    }

    /// Whether `dir` (canonical) is a trusted folder or inside one.
    pub fn is_trusted(&self, dir: &Path) -> bool {
        self.file.trusted.iter().any(|t| dir.starts_with(t))
    }

    /// Adds `dir` (canonical) and saves atomically.
    pub fn trust(&mut self, dir: &Path) -> io::Result<()> {
        if !self.is_trusted(dir) {
            self.file.trusted.push(dir.to_owned());
        }
        self.save()
    }

    /// Revokes trust for `dir` (canonical). Removes exact entries and any ancestor entries that
    /// granted trust to `dir`? Only removes exact match to avoid silently untrusting unrelated
    /// siblings; returns `true` when an entry was removed.
    pub fn revoke(&mut self, dir: &Path) -> io::Result<bool> {
        let before = self.file.trusted.len();
        self.file.trusted.retain(|t| t != dir);
        let removed = self.file.trusted.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    /// Revokes every trusted folder and returns how many entries were removed.
    pub fn revoke_all(&mut self) -> io::Result<usize> {
        let n = self.file.trusted.len();
        if n > 0 {
            self.file.trusted.clear();
            self.save()?;
        }
        Ok(n)
    }

    fn save(&self) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(&self.file).map_err(io::Error::other)?;
        fs::write_atomic(&self.path, &json, false).map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusts_lists_and_revokes_folders() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(root.join("project-other")).unwrap();
        let store_path = root.join("config/trusted.json");

        let mut store = TrustStore::load(store_path.clone());
        assert!(!store.is_trusted(&project));
        store.trust(&project).unwrap();

        let mut store = TrustStore::load(store_path.clone());
        assert_eq!(store.list(), std::slice::from_ref(&project));
        assert!(store.is_trusted(&project));
        assert!(store.is_trusted(&project.join("src")));
        // A sibling that only shares a name prefix is not inside it.
        assert!(!store.is_trusted(&root.join("project-other")));
        assert!(!store.is_trusted(&root));

        assert!(store.revoke(&project).unwrap());
        assert!(!store.revoke(&project).unwrap());
        assert!(!TrustStore::load(store_path).is_trusted(&project));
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
