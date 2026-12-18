// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Turn state reported to the terminal itself over two standard OSC channels:
//!
//! - **OSC 2** (window/tab title): human-facing leading glyph + workspace + verb.
//! - **OSC 9;4** (ConEmu progress convention used by Ghostty, WezTerm, Windows Terminal):
//!   machine-facing busy (`3;0`), warning (`4;0`), or cleared (`0;0`) indicator.
//!
//! Cleanup obligations are tracked atomically so exit paths (normal exit, `SIGHUP`/`SIGTERM`,
//! panic hook, or `$EDITOR` suspend) always clear progress, neutralize the title, and pop the
//! saved title stack in order.

use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

const MAX_TITLE_CHARS: usize = 120;

const CLEANUP_NEUTRALIZE: u8 = 1 << 0;
const CLEANUP_POP: u8 = 1 << 1;
const CLEANUP_TITLE_ALL: u8 = CLEANUP_NEUTRALIZE | CLEANUP_POP;
const CLEANUP_PROGRESS: u8 = 1 << 2;

const PROGRESS_CLEARED: &str = "0;0";
const PROGRESS_WORKING: &str = "3;0";
const PROGRESS_WARNING: &str = "4;0";

/// High-level phase surfaced in the terminal tab title and progress bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnPhase {
    Idle,
    Setup,
    Working,
    CallingTool(String),
    Cancelling,
}

#[derive(Default)]
struct Reporter {
    last_title: Option<String>,
    last_progress: Option<&'static str>,
}

static REPORTER: Mutex<Reporter> = Mutex::new(Reporter {
    last_title: None,
    last_progress: None,
});
static CLEANUP_NEEDED: AtomicU8 = AtomicU8::new(0);

fn enabled() -> bool {
    if !std::io::stdout().is_terminal() {
        return false;
    }
    if std::env::var_os("TERM").is_some_and(|t| t == "dumb") {
        return false;
    }
    if std::env::var_os("VALERIE_OSC_STATUS").is_some_and(|v| v == "0" || v == "false") {
        return false;
    }
    true
}

fn sanitize_title(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_TITLE_CHARS));
    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        if out.chars().count() >= MAX_TITLE_CHARS {
            break;
        }
        out.push(ch);
    }
    out
}

pub fn title_for(phase: &TurnPhase, workspace: Option<&str>) -> String {
    let label = workspace
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|w| format!("valerie · {w}"))
        .unwrap_or_else(|| "valerie".to_owned());
    let raw = match phase {
        TurnPhase::Idle => format!("✓ {label}"),
        TurnPhase::Setup => format!("⚠ {label} — setup"),
        TurnPhase::Working => format!("⏳ {label} — working"),
        TurnPhase::CallingTool(tool) => format!("⏳ {label} — {tool}"),
        TurnPhase::Cancelling => format!("⏳ {label} — cancelling"),
    };
    sanitize_title(&raw)
}

pub fn progress_for(phase: &TurnPhase) -> &'static str {
    match phase {
        TurnPhase::Idle => PROGRESS_CLEARED,
        TurnPhase::Setup => PROGRESS_WARNING,
        TurnPhase::Working | TurnPhase::CallingTool(_) | TurnPhase::Cancelling => PROGRESS_WORKING,
    }
}

/// Publishes the current `phase` to stdout if enabled and changed since the last write.
pub fn sync(phase: &TurnPhase, workspace: Option<&str>) {
    if !enabled() {
        return;
    }
    let mut out = std::io::stdout().lock();
    if let Ok(mut rep) = REPORTER.lock() {
        rep.sync_to(&mut out, &CLEANUP_NEEDED, phase, workspace);
    }
}

/// Releases terminal title and progress obligations once (idempotent). Safe to call from Drop,
/// signal handlers, panic hooks, and before spawning `$EDITOR`.
pub fn release() {
    let mut out = std::io::stdout().lock();
    if let Ok(mut rep) = REPORTER.try_lock() {
        rep.release_to(&mut out, &CLEANUP_NEEDED);
    } else {
        // Panic/signal path if another thread held the lock: still emit cleanup best-effort.
        let mut fallback = Reporter::default();
        fallback.release_to(&mut out, &CLEANUP_NEEDED);
    }
}

impl Reporter {
    fn sync_to(
        &mut self,
        out: &mut impl Write,
        cleanup: &AtomicU8,
        phase: &TurnPhase,
        workspace: Option<&str>,
    ) {
        let title = title_for(phase, workspace);
        let progress = progress_for(phase);
        let mut wrote = false;

        if self.last_title.as_deref() != Some(title.as_str()) {
            let need_push = cleanup.load(Ordering::Acquire) & CLEANUP_TITLE_ALL == 0;
            if need_push {
                cleanup.fetch_or(CLEANUP_TITLE_ALL, Ordering::AcqRel);
                let _ = write!(out, "\x1b[22;2t");
            }
            if write!(out, "\x1b]2;{title}\x07").is_ok() {
                self.last_title = Some(title);
                wrote = true;
            }
        }

        if self.last_progress != Some(progress) {
            if progress != PROGRESS_CLEARED {
                cleanup.fetch_or(CLEANUP_PROGRESS, Ordering::AcqRel);
            }
            if write!(out, "\x1b]9;4;{progress}\x07").is_ok() {
                self.last_progress = Some(progress);
                if progress == PROGRESS_CLEARED {
                    cleanup.fetch_and(!CLEANUP_PROGRESS, Ordering::AcqRel);
                }
                wrote = true;
            }
        }

        if wrote {
            let _ = out.flush();
        }
    }

    fn release_to(&mut self, out: &mut impl Write, cleanup: &AtomicU8) {
        let obligations = cleanup.swap(0, Ordering::AcqRel);
        if obligations == 0 {
            self.last_title = None;
            self.last_progress = None;
            return;
        }
        let mut retry = 0u8;
        if obligations & CLEANUP_PROGRESS != 0
            && write!(out, "\x1b]9;4;{PROGRESS_CLEARED}\x07").is_err()
        {
            retry |= CLEANUP_PROGRESS;
        }
        if obligations & CLEANUP_NEUTRALIZE != 0 && write!(out, "\x1b]2;valerie\x07").is_err() {
            retry |= CLEANUP_NEUTRALIZE;
        }
        if obligations & CLEANUP_POP != 0 && write!(out, "\x1b[23;2t").is_err() {
            retry |= CLEANUP_POP;
        }
        let _ = out.flush();
        if retry != 0 {
            cleanup.fetch_or(retry, Ordering::AcqRel);
        }
        self.last_title = None;
        self.last_progress = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_controls_and_caps_title_length() {
        let long = "a".repeat(200);
        let t = title_for(
            &TurnPhase::CallingTool(format!("sh\x1b]2;evil\x07{long}")),
            Some("repo"),
        );
        assert!(!t.chars().any(char::is_control));
        assert!(t.chars().count() <= MAX_TITLE_CHARS);
    }

    #[test]
    fn deduplicates_writes_and_releases_once_in_order() {
        let mut rep = Reporter::default();
        let cleanup = AtomicU8::new(0);
        let mut buf = Vec::new();

        rep.sync_to(&mut buf, &cleanup, &TurnPhase::Working, Some("valerie"));
        let first_len = buf.len();
        assert!(first_len > 0);
        // Same state produces zero additional writes.
        rep.sync_to(&mut buf, &cleanup, &TurnPhase::Working, Some("valerie"));
        assert_eq!(buf.len(), first_len);

        let rendered = String::from_utf8(buf.clone()).unwrap();
        assert!(rendered.contains("\x1b[22;2t"));
        assert!(rendered.contains("\x1b]2;⏳ valerie · valerie — working\x07"));
        assert!(rendered.contains("\x1b]9;4;3;0\x07"));

        let mut teardown = Vec::new();
        rep.release_to(&mut teardown, &cleanup);
        let td = String::from_utf8(teardown).unwrap();
        let clear_pos = td.find("\x1b]9;4;0;0\x07").expect("clear progress");
        let neut_pos = td.find("\x1b]2;valerie\x07").expect("neutralize title");
        let pop_pos = td.find("\x1b[23;2t").expect("pop title");
        assert!(clear_pos < neut_pos && neut_pos < pop_pos);

        // Second release is a no-op.
        let mut again = Vec::new();
        rep.release_to(&mut again, &cleanup);
        assert!(again.is_empty());
    }
}
