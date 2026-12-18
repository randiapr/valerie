// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Terminal lifecycle and wide-cell cleanup backend for the `ratatui` TUI.
//!
//! `WideCellCleanupBackend` wraps `CrosstermBackend` so CJK wide glyphs and emoji VS16
//! presentation sequences (e.g. `⏳`, `⚠️`) never overwrite or misposition trailing cells in
//! Ratatui 0.30.
//!
//! `TuiTerminal` owns raw mode, alternate screen, bracketed paste, mouse capture, OSC teardown,
//! panic hook restoration, and clean suspend/resume around `$VISUAL` / `$EDITOR`.

use std::io::{self, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use unicode_width::UnicodeWidthStr;

use crate::osc;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static MOUSE_ENABLED: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK: Once = Once::new();

/// Wraps [`CrosstermBackend`] to suppress stale continuation cells after ordinary wide glyphs
/// and force an absolute `MoveTo` after emoji VS16 (`U+FE0F`) sequences.
pub struct WideCellCleanupBackend<W: Write> {
    inner: CrosstermBackend<W>,
}

impl<W: Write> WideCellCleanupBackend<W> {
    pub fn new(writer: W) -> Self {
        Self {
            inner: CrosstermBackend::new(writer),
        }
    }
}

fn cell_width_u16(cell: &Cell) -> u16 {
    u16::try_from(UnicodeWidthStr::width(cell.symbol())).unwrap_or(u16::MAX)
}

fn contains_vs16(cell: &Cell) -> bool {
    cell.symbol().chars().any(|c| c == '\u{FE0F}')
}

impl<W: Write> Write for WideCellCleanupBackend<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Write::flush(&mut self.inner)
    }
}

impl<W: Write> Backend for WideCellCleanupBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut batch: Vec<(u16, u16, &'a Cell)> = Vec::new();
        let mut suppress_until: Option<(u16, u16)> = None;
        let mut vs16_cover: Option<(u16, u16)> = None;

        for (x, y, cell) in content {
            if let Some((cover_y, cover_x_end)) = suppress_until {
                if y == cover_y && x < cover_x_end {
                    continue;
                }
                suppress_until = None;
            }
            if let Some((cover_y, cover_x_end)) = vs16_cover {
                if y == cover_y && x < cover_x_end && !batch.is_empty() {
                    self.inner.draw(batch.drain(..))?;
                }
                vs16_cover = None;
            }

            let width = cell_width_u16(cell);
            if width > 1 && contains_vs16(cell) {
                vs16_cover = Some((y, x.saturating_add(width)));
                batch.push((x, y, cell));
            } else if width > 1 {
                suppress_until = Some((y, x.saturating_add(width)));
                batch.push((x, y, cell));
            } else {
                batch.push((x, y, cell));
            }
        }

        if !batch.is_empty() {
            self.inner.draw(batch.drain(..))?;
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.inner)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n)
    }
}

pub type AppTerminal = Terminal<WideCellCleanupBackend<io::Stdout>>;

/// Owns the active alternate screen & raw terminal state and restores everything cleanly on drop.
pub struct TuiTerminal {
    terminal: AppTerminal,
    mouse_captured: bool,
}

impl TuiTerminal {
    pub fn enter() -> anyhow::Result<Self> {
        PANIC_HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                leave_terminal();
                previous(info);
            }));
        });

        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(e) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            let _ = disable_raw_mode();
            return Err(e.into());
        }
        ACTIVE.store(true, Ordering::SeqCst);
        MOUSE_ENABLED.store(true, Ordering::SeqCst);

        let backend = WideCellCleanupBackend::new(io::stdout());
        let mut terminal = Terminal::new(backend)?;
        terminal.clear()?;
        Ok(Self {
            terminal,
            mouse_captured: true,
        })
    }

    pub fn terminal_mut(&mut self) -> &mut AppTerminal {
        &mut self.terminal
    }

    pub fn mouse_captured(&self) -> bool {
        self.mouse_captured
    }

    pub fn toggle_mouse_capture(&mut self) -> bool {
        let next = !self.mouse_captured;
        let mut stdout = io::stdout();
        let res = if next {
            execute!(stdout, EnableMouseCapture)
        } else {
            execute!(stdout, DisableMouseCapture)
        };
        if res.is_ok() {
            self.mouse_captured = next;
            MOUSE_ENABLED.store(next, Ordering::SeqCst);
        }
        self.mouse_captured
    }

    /// Leaves raw mode and the alternate screen cleanly, runs `f` (e.g. `$EDITOR`), and restores
    /// the TUI with a full repaint on return.
    pub fn suspend_for_editor<T>(&mut self, f: impl FnOnce() -> T) -> anyhow::Result<T> {
        leave_terminal();
        let out = f();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
        if self.mouse_captured {
            execute!(stdout, EnableMouseCapture)?;
        }
        ACTIVE.store(true, Ordering::SeqCst);
        MOUSE_ENABLED.store(self.mouse_captured, Ordering::SeqCst);
        self.terminal.clear()?;
        Ok(out)
    }
}

impl Drop for TuiTerminal {
    fn drop(&mut self) {
        leave_terminal();
    }
}

/// Idempotently restores OSC title/progress, disables mouse & bracketed paste, leaves the
/// alternate screen, and exits raw mode.
pub fn leave_terminal() {
    osc::release();
    if ACTIVE.swap(false, Ordering::SeqCst) {
        let mut stdout = io::stdout();
        if MOUSE_ENABLED.swap(false, Ordering::SeqCst) {
            let _ = execute!(stdout, DisableMouseCapture);
        }
        let _ = execute!(stdout, DisableBracketedPaste, LeaveAlternateScreen);
        let _ = disable_raw_mode();
        let _ = stdout.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(sym: &str) -> Cell {
        let mut c = Cell::default();
        c.set_symbol(sym);
        c
    }

    #[test]
    fn suppresses_covered_cjk_continuation_and_moves_cursor_after_vs16() {
        let cjk = cell("界");
        let covered = cell(" ");
        let after = cell("x");
        let mut sink = Vec::new();
        {
            let mut backend = WideCellCleanupBackend::new(&mut sink);
            backend
                .draw([(0, 0, &cjk), (1, 0, &covered), (2, 0, &after)].into_iter())
                .unwrap();
        }
        let s = String::from_utf8(sink).unwrap();
        assert!(s.contains("界"));
        assert!(s.contains("x"));
        assert!(
            !s.contains("界 "),
            "covered continuation cell should be suppressed"
        );

        let warn = cell("\u{26A0}\u{FE0F}");
        let trail = cell(" ");
        let mut sink2 = Vec::new();
        {
            let mut backend = WideCellCleanupBackend::new(&mut sink2);
            backend
                .draw([(0, 0, &warn), (1, 0, &trail)].into_iter())
                .unwrap();
        }
        let s2 = String::from_utf8(sink2).unwrap();
        // Second cell begins a fresh batch with an explicit absolute MoveTo(row 1, col 2).
        assert!(
            s2.contains("\x1b[1;2H"),
            "expected absolute MoveTo in {s2:?}"
        );
    }
}
