// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The interactive session's own screen, like vi: `valerie` switches the terminal to its
//! alternate screen when it starts (cleared, cursor at the top) and back when it exits, so the
//! shell's screen and scrollback come back as they were. What should outlast the session (the
//! totals, an error) is printed after switching back.
//!
//! Every way out switches back exactly once: dropping [`Screen`] (a normal end or an error),
//! the session's SIGHUP/SIGTERM path (which drops it before exiting), a panic (a hook), and,
//! before the session loop handles Ctrl-C itself, Ctrl-C or SIGTERM (a listener that exits).

use std::io::{IsTerminal, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

/// Switch to the alternate screen, then clear it and home the cursor (not every terminal
/// clears it on the switch).
const ENTER: &[u8] = b"\x1b[?1049h\x1b[H\x1b[2J";
/// Back to the main screen, and the cursor saved on the way in.
const LEAVE: &[u8] = b"\x1b[?1049l";

/// Whether the terminal is on valerie's screen.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK: Once = Once::new();

pub struct Screen {
    /// Exits on Ctrl-C/SIGTERM until [`Screen::hand_off_signals`].
    early_exit: Option<tokio::task::AbortHandle>,
}

impl Screen {
    /// Switches to valerie's screen when stdout is a terminal; otherwise does nothing. Must be
    /// called inside the Tokio runtime.
    pub fn enter() -> Self {
        // Not built up front: dropping a spare `Screen` would switch straight back.
        let dumb = std::env::var_os("TERM").is_some_and(|t| t == "dumb");
        if !std::io::stdout().is_terminal() || dumb {
            return Self { early_exit: None };
        }
        let mut out = std::io::stdout().lock();
        if out.write_all(ENTER).and_then(|()| out.flush()).is_err() {
            return Self { early_exit: None };
        }
        ACTIVE.store(true, Ordering::SeqCst);
        // The default hook prints the message; switch back first, or it is gone with the screen.
        PANIC_HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                leave();
                previous(info);
            }));
        });
        Self {
            early_exit: exit_on_interrupt().map(|task| tokio::spawn(task).abort_handle()),
        }
    }

    /// From here the session loop handles Ctrl-C (it cancels the running turn) and
    /// SIGHUP/SIGTERM itself.
    pub fn hand_off_signals(&mut self) {
        if let Some(task) = self.early_exit.take() {
            task.abort();
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.hand_off_signals();
        leave();
    }
}

/// Back to the shell's screen, once.
fn leave() {
    if ACTIVE.swap(false, Ordering::SeqCst) {
        let mut out = std::io::stdout();
        let _ = out.write_all(LEAVE);
        let _ = out.flush();
    }
}

/// Until the session loop starts, nothing else handles Ctrl-C (at the trust prompt, while
/// signing in or opening the session) or SIGTERM, and either would kill valerie with the shell
/// left on its screen. The handlers are registered here, before the task first runs.
fn exit_on_interrupt() -> Option<impl Future<Output = ()> + Send + 'static> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut int = signal(SignalKind::interrupt()).ok()?;
        let mut term = signal(SignalKind::terminate()).ok()?;
        Some(async move {
            let code = tokio::select! {
                _ = int.recv() => 128 + libc::SIGINT,
                _ = term.recv() => 128 + libc::SIGTERM,
            };
            leave();
            std::process::exit(code);
        })
    }
    #[cfg(not(unix))]
    {
        Some(async {
            if tokio::signal::ctrl_c().await.is_ok() {
                leave();
                std::process::exit(130);
            }
        })
    }
}
