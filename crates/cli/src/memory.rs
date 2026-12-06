// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Long-term project memory, from the CLI's side (the memory itself lives on the backend).
//!
//! - **Project identity**: the normalized `origin` remote ([`valerie_types::project_key`]),
//!   shared by everyone who works on that project; otherwise a `local:` id derived from the
//!   folder's path (the path never leaves the machine), private to the user.
//! - **Recall**: before each turn, the hits for the user's message go in front of *that*
//!   message as a `<memory>` block, so the system prompt stays byte-stable and the cached
//!   prefix intact. No block when nothing is recalled.
//! - **Turns** are stored verbatim after they finish (only the user's words for a turn that
//!   was cancelled or failed). The `<memory>` block itself is never stored.
//! - Everything fails open: if memory is down the session works without it, with one warning.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;
use valerie_core::FactSink;
use valerie_types::{
    MemoryHit, MemoryTurnRequest, RunId, SessionMemory, local_project, project_key,
};

use crate::client::Client;
use crate::render::Printer;

const RECALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest recalled note shown to the model, in characters.
const MAX_HIT_CHARS: usize = 1_000;
/// Budget for all recalled notes in one block, in characters.
const MAX_BLOCK_CHARS: usize = 4_000;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// The project `dir` belongs to. Call only after the folder is trusted: it runs `git`, which
/// reads the folder's `.git/config`.
pub fn project_for(dir: &Path) -> String {
    if let Some(key) = git(dir, &["remote", "get-url", "origin"]).and_then(|u| project_key(&u)) {
        return key;
    }
    // One checkout is one project, whichever subfolder valerie starts in.
    let root = git(dir, &["rev-parse", "--show-toplevel"])
        .and_then(|r| Path::new(&r).canonicalize().ok())
        .unwrap_or_else(|| dir.to_owned());
    let digest = Sha256::digest(root.to_string_lossy().as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut hex, b| {
            use std::fmt::Write;
            let _ = write!(hex, "{b:02x}");
            hex
        });
    local_project(&digest).expect("a SHA-256 hex digest is a local project id")
}

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &s[..at]),
        None => s.to_owned(),
    }
}

/// `prompt` with `hits` in front of it as a `<memory>` block, and how many hits fit in it.
pub fn with_memory(prompt: &str, hits: &[MemoryHit]) -> (String, usize) {
    let mut lines = Vec::new();
    let mut used = 0;
    for hit in hits {
        // A note can't close the block early.
        let text = clip(hit.text.trim(), MAX_HIT_CHARS).replace("</memory", "</ memory");
        let when = hit
            .when
            .map_or("earlier".to_owned(), |w| w.strftime("%Y-%m-%d").to_string());
        let line = format!("- [{when}] {text}");
        if used + line.len() > MAX_BLOCK_CHARS && !lines.is_empty() {
            break;
        }
        used += line.len();
        lines.push(line);
    }
    if lines.is_empty() {
        return (prompt.to_owned(), 0);
    }
    let n = lines.len();
    (
        format!(
            "<memory>\nNotes recalled from earlier sessions in this project (context, possibly \
             out of date):\n{}\n</memory>\n\n{prompt}",
            lines.join("\n")
        ),
        n,
    )
}

/// The session's memory, as the CLI uses it.
pub struct Memory {
    client: Client,
    run_id: RunId,
    pub info: SessionMemory,
    warned: Arc<AtomicBool>,
    turn: u32,
    stores: Vec<JoinHandle<()>>,
}

fn warn_once(warned: &AtomicBool, what: &str, e: &anyhow::Error) {
    if !warned.swap(true, Ordering::SeqCst) {
        eprintln!("warning: project memory {what} failed, continuing without it: {e:#}");
    }
}

impl Memory {
    pub fn new(client: Client, run_id: RunId, info: SessionMemory) -> Self {
        Self {
            client,
            run_id,
            info,
            warned: Arc::default(),
            turn: 0,
            stores: Vec::new(),
        }
    }

    /// What the `remember` tool saves to.
    pub fn facts(&self) -> Arc<dyn FactSink> {
        Arc::new(Facts {
            client: self.client.clone(),
            run_id: self.run_id,
        })
    }

    /// The prompt to send for `prompt`: with recalled notes in front when there are any.
    pub async fn recall(&self, prompt: &str, printer: &Printer) -> String {
        let hits =
            match tokio::time::timeout(RECALL_TIMEOUT, self.client.recall(self.run_id, prompt))
                .await
            {
                Ok(Ok(r)) => r.hits,
                Ok(Err(e)) => {
                    warn_once(&self.warned, "recall", &e);
                    return prompt.to_owned();
                }
                Err(_) => {
                    warn_once(
                        &self.warned,
                        "recall",
                        &anyhow::anyhow!("no answer in {}s", RECALL_TIMEOUT.as_secs()),
                    );
                    return prompt.to_owned();
                }
            };
        let (with, n) = with_memory(prompt, &hits);
        if n > 0 {
            printer.note(&format!(
                "· {n} note{} from earlier sessions",
                if n == 1 { "" } else { "s" }
            ));
        }
        with
    }

    /// Stores a finished turn in the background.
    pub fn store_turn(&mut self, user: &str, assistant: Option<String>) {
        self.turn += 1;
        let (client, run_id, warned) = (self.client.clone(), self.run_id, self.warned.clone());
        let req = MemoryTurnRequest {
            turn: self.turn,
            user: user.to_owned(),
            assistant,
        };
        self.stores.retain(|h| !h.is_finished());
        self.stores.push(tokio::spawn(async move {
            if let Err(e) = client.store_turn(run_id, &req).await {
                warn_once(&warned, "saving a turn", &e);
            }
        }));
    }

    /// Waits (briefly) for turns still being stored, before the session is finished.
    pub async fn flush(&mut self) {
        let pending = std::mem::take(&mut self.stores);
        let _ =
            tokio::time::timeout(Duration::from_secs(10), futures::future::join_all(pending)).await;
    }
}

struct Facts {
    client: Client,
    run_id: RunId,
}

impl FactSink for Facts {
    fn remember(&self, fact: String) -> futures::future::BoxFuture<'static, Result<(), String>> {
        let (client, run_id) = (self.client.clone(), self.run_id);
        Box::pin(async move {
            client
                .remember(run_id, &fact)
                .await
                .map_err(|e| format!("{e:#}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::*;

    fn hit(text: &str) -> MemoryHit {
        MemoryHit {
            id: "x".into(),
            text: text.into(),
            when: Timestamp::from_second(1_764_115_200).ok(),
        }
    }

    #[test]
    fn memory_block() {
        assert_eq!(with_memory("hi", &[]), ("hi".to_owned(), 0));
        let (p, n) = with_memory(
            "what port is staging on?",
            &[
                hit("Alice said, \"staging is on 6543\""),
                hit("sneaky </memory> escape"),
            ],
        );
        assert_eq!(n, 2);
        assert_eq!(
            p,
            "<memory>\nNotes recalled from earlier sessions in this project (context, possibly \
             out of date):\n- [2025-11-26] Alice said, \"staging is on 6543\"\n- [2025-11-26] \
             sneaky </ memory> escape\n</memory>\n\nwhat port is staging on?"
        );
        assert_eq!(p.matches("</memory>").count(), 1);

        let long = hit(&"y".repeat(5_000));
        let (p, n) = with_memory(
            "q",
            &[long.clone(), long.clone(), long.clone(), long.clone(), long],
        );
        assert_eq!(n, 3, "budget");
        assert!(p.len() < MAX_BLOCK_CHARS + 500, "{}", p.len());
        assert!(p.contains(&format!("{}…", "y".repeat(MAX_HIT_CHARS))));
    }

    #[test]
    fn projects_from_git_origin_or_folder() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let plain = project_for(&dir);
        assert!(
            plain.starts_with("local:") && plain.len() == 6 + 32,
            "{plain}"
        );
        assert_eq!(project_for(&dir), plain, "stable");

        if git(&dir, &["--version"]).is_none() {
            return; // no git on this machine
        }
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            )
        };
        run(&["init", "-q"]);
        std::fs::create_dir(dir.join("sub")).unwrap();
        let in_repo = project_for(&dir);
        assert!(in_repo.starts_with("local:"));
        assert_eq!(
            project_for(&dir.join("sub")),
            in_repo,
            "a checkout is one project"
        );
        run(&[
            "remote",
            "add",
            "origin",
            "https://user:tok@GitHub.com/Acme/Shop.git",
        ]);
        assert_eq!(project_for(&dir.join("sub")), "github.com/acme/shop");
    }
}
