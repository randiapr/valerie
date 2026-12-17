// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! External editor support (`$VISUAL` / `$EDITOR`) for composing multi-line prompts via `/edit` or
//! `Ctrl+G`.

use std::io::Write;
use std::process::Command;

use anyhow::{Context, bail};

/// Resolves the user's preferred editor from `$VISUAL`, `$EDITOR`, or a platform fallback on PATH.
pub fn resolve_editor() -> Option<String> {
    std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            fallback_editors()
                .iter()
                .copied()
                .find(|candidate| executable_on_path(candidate))
                .map(str::to_owned)
        })
}

fn fallback_editors() -> &'static [&'static str] {
    if cfg!(windows) {
        &["notepad.exe", "nano", "vim"]
    } else {
        &["nano", "vi", "vim", "editor"]
    }
}

fn executable_on_path(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
}

/// Splits a simple editor command string like `code --wait` or `"my editor" --wait`.
fn split_command(spec: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in spec.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => current.push(ch),
            None if matches!(ch, '"' | '\'') => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Opens a temporary `.md` file seeded with `initial` in the resolved editor and returns the
/// edited text (or `Ok(None)` if left empty).
pub fn compose_prompt(initial: &str) -> anyhow::Result<Option<String>> {
    let Some(editor_spec) = resolve_editor() else {
        bail!("no editor found; set $VISUAL or $EDITOR");
    };
    let parts = split_command(&editor_spec);
    let Some((program, args)) = parts.split_first() else {
        bail!("empty $VISUAL / $EDITOR command");
    };

    let mut tmp = std::env::temp_dir();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    tmp.push(format!("valerie-prompt-{}-{stamp}.md", std::process::id()));

    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(initial.as_bytes())?;
    }

    let status = Command::new(program)
        .args(args)
        .arg(&tmp)
        .status()
        .with_context(|| format!("launching editor `{program}`"))?;

    let content = std::fs::read_to_string(&tmp).ok();
    let _ = std::fs::remove_file(&tmp);

    if !status.success() {
        bail!("editor `{program}` exited with {status}");
    }
    Ok(content.filter(|s| !s.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_editor_command_with_flags_and_quotes() {
        assert_eq!(split_command("code --wait"), vec!["code", "--wait"]);
        assert_eq!(
            split_command("\"/usr/local/bin/my editor\" -f"),
            vec!["/usr/local/bin/my editor", "-f"]
        );
    }
}
