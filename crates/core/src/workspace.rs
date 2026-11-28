// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! A run's working directory. File tools may only touch paths inside it.

use std::path::{Component, Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum PathError {
    #[error("path `{0}` is outside the workspace")]
    Escapes(String),
    #[error("workspace root `{0}`: {1}")]
    Root(PathBuf, std::io::Error),
}

#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, PathError> {
        let root = root.as_ref();
        let root = root
            .canonicalize()
            .map_err(|e| PathError::Root(root.to_owned(), e))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves `path` (relative to the root, or absolute inside it) to an absolute path,
    /// rejecting `..` escapes and symlinks that point outside the workspace.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, PathError> {
        let escapes = || PathError::Escapes(path.to_owned());
        let joined = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.root.join(path)
        };

        // Lexical normalization first, so `a/../../etc` can't slip through.
        let mut normal = PathBuf::new();
        for comp in joined.components() {
            match comp {
                Component::ParentDir => {
                    if !normal.pop() {
                        return Err(escapes());
                    }
                }
                Component::CurDir => {}
                other => normal.push(other),
            }
        }
        if !normal.starts_with(&self.root) {
            return Err(escapes());
        }

        // Then resolve symlinks on the longest existing prefix.
        let mut existing = normal.as_path();
        let mut rest = Vec::new();
        while !existing.exists() {
            match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name.to_owned());
                    existing = parent;
                }
                _ => return Err(escapes()),
            }
        }
        let mut real = existing.canonicalize().map_err(|_| escapes())?;
        if !real.starts_with(&self.root) {
            return Err(escapes());
        }
        for name in rest.into_iter().rev() {
            real.push(name);
        }
        Ok(real)
    }

    /// `abs` as a path relative to the root, for display.
    pub fn display_path(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.root)
            .unwrap_or(abs)
            .display()
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confines_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let ws = Workspace::new(dir.path()).unwrap();

        assert!(ws.resolve("src/main.rs").unwrap().ends_with("src/main.rs"));
        assert!(ws.resolve("./src/../README.md").is_ok());
        assert!(ws.resolve("new/dir/file.txt").is_ok());
        assert!(ws.resolve("../outside").is_err());
        assert!(ws.resolve("src/../../outside").is_err());
        assert!(ws.resolve("/etc/passwd").is_err());
        let inside = ws.root().join("src").display().to_string();
        assert!(ws.resolve(&inside).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        assert!(ws.resolve("link/secret").is_err());
    }
}
