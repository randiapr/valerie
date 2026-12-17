// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Multi-line TUI input bar with cursor editing, bracketed paste, prompt history, masked secret
//! entry (for `/token`), and live slash-command popup navigation.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthStr;

use crate::complete::{self, Entry, Mode, Target};

const SECRET_MASK_MAX: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    /// Echoes bounded `•` dots instead of characters; never stored in history.
    Secret,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    None,
    Submit(String),
    SubmitSecret(String),
    CancelSecret,
    OpenEditor,
    Eof,
}

pub struct InputBox {
    text: String,
    /// Byte index into `text` (always on a valid UTF-8 char boundary).
    cursor: usize,
    mode: InputMode,
    history: Vec<String>,
    /// `None` when editing fresh input; `Some(i)` when browsing `history[i]`.
    history_idx: Option<usize>,
    draft_before_history: String,
    /// Slash-command popup state.
    popup_selected: usize,
    popup_navigated: bool,
    popup_dismissed: bool,
}

impl Default for InputBox {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl InputBox {
    pub fn new(history: Vec<String>) -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            mode: InputMode::Normal,
            history,
            history_idx: None,
            draft_before_history: String::new(),
            popup_selected: 0,
            popup_navigated: false,
            popup_dismissed: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn input_mode(&self) -> InputMode {
        self.mode
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    pub fn enter_secret_mode(&mut self) {
        self.clear();
        self.mode = InputMode::Secret;
    }

    pub fn exit_secret_mode(&mut self) {
        self.clear();
        self.mode = InputMode::Normal;
    }

    pub fn set_text(&mut self, value: String) {
        self.cursor = value.len();
        self.text = value;
        self.history_idx = None;
        self.reset_popup();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.history_idx = None;
        self.reset_popup();
    }

    pub fn push_history(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(trimmed) {
            self.history.push(trimmed.to_owned());
        }
        self.history_idx = None;
    }

    pub fn paste(&mut self, pasted: &str) {
        let clean: String = if self.mode == InputMode::Secret {
            pasted.chars().filter(|c| !c.is_control()).collect()
        } else {
            pasted.replace("\r\n", "\n").replace('\r', "\n")
        };
        if clean.is_empty() {
            return;
        }
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.reset_popup();
    }

    /// Masked visual representation for [`InputMode::Secret`].
    pub fn masked_display(&self) -> String {
        let count = self.text.chars().count();
        if count == 0 {
            return String::new();
        }
        let shown = count.min(SECRET_MASK_MAX);
        if shown == count {
            "•".repeat(count)
        } else {
            format!("{} (+{})", "•".repeat(shown), count - shown)
        }
    }

    /// Current slash-command popup entries (if open and not dismissed).
    pub fn popup(&self, prompt_mode: Mode) -> Option<(Target, usize)> {
        if self.mode == InputMode::Secret || self.popup_dismissed {
            return None;
        }
        let target = complete::analyze(prompt_mode, &self.text)?;
        let idx = match &target {
            Target::Command { entries, .. } => {
                self.popup_selected.min(entries.len().saturating_sub(1))
            }
            Target::ArgHint(_) => 0,
        };
        Some((target, idx))
    }

    /// Cursor `(row, col_cells)` relative to the input content area (0-based).
    pub fn cursor_row_col(&self) -> (usize, usize) {
        if self.mode == InputMode::Secret {
            return (0, UnicodeWidthStr::width(self.masked_display().as_str()));
        }
        let before = &self.text[..self.cursor];
        let row = before.bytes().filter(|&b| b == b'\n').count();
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let col = UnicodeWidthStr::width(&before[line_start..]);
        (row, col)
    }

    pub fn line_count(&self) -> usize {
        if self.mode == InputMode::Secret {
            return 1;
        }
        self.text.bytes().filter(|&b| b == b'\n').count() + 1
    }

    pub fn handle_key(&mut self, key: KeyEvent, prompt_mode: Mode) -> InputAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        if self.mode == InputMode::Secret {
            return self.handle_secret_key(key, ctrl);
        }

        // Ctrl-D on an empty buffer exits the session (EOF).
        if ctrl
            && matches!(key.code, KeyCode::Char('d') | KeyCode::Char('D'))
            && self.text.is_empty()
        {
            return InputAction::Eof;
        }

        // Ctrl-G launches $VISUAL / $EDITOR in Session mode.
        if ctrl
            && matches!(key.code, KeyCode::Char('g') | KeyCode::Char('G'))
            && prompt_mode == Mode::Session
        {
            return InputAction::OpenEditor;
        }

        // Popup navigation when active.
        if let Some((Target::Command { entries, exact }, selected)) = self.popup(prompt_mode) {
            match key.code {
                KeyCode::Esc => {
                    self.popup_dismissed = true;
                    return InputAction::None;
                }
                KeyCode::Down => {
                    if !entries.is_empty() {
                        self.popup_selected = (selected + 1) % entries.len();
                        self.popup_navigated = true;
                    }
                    return InputAction::None;
                }
                KeyCode::Up | KeyCode::BackTab => {
                    if !entries.is_empty() {
                        self.popup_selected = (selected + entries.len() - 1) % entries.len();
                        self.popup_navigated = true;
                    }
                    return InputAction::None;
                }
                KeyCode::Tab => {
                    if let Some(entry) = entries.get(selected) {
                        self.apply_completion(entry);
                    }
                    return InputAction::None;
                }
                KeyCode::Enter if !shift && !alt => {
                    if (self.popup_navigated || !exact)
                        && let Some(entry) = entries.get(selected)
                    {
                        let complete_only = entry.replacement.ends_with(' ')
                            || self.text.trim() != entry.replacement.trim();
                        if complete_only {
                            self.apply_completion(entry);
                            return InputAction::None;
                        }
                    }
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Enter => {
                if shift || alt {
                    self.insert_char('\n');
                    return InputAction::None;
                }
                // Trailing backslash continuation inserts a newline.
                if self.cursor == self.text.len() && self.text.ends_with('\\') {
                    self.text.pop();
                    self.cursor = self.text.len();
                    self.insert_char('\n');
                    return InputAction::None;
                }
                let submitted = std::mem::take(&mut self.text);
                self.cursor = 0;
                self.history_idx = None;
                self.reset_popup();
                InputAction::Submit(submitted)
            }
            KeyCode::Char('j') if ctrl => {
                self.insert_char('\n');
                InputAction::None
            }
            KeyCode::Char('a') if ctrl => {
                self.move_line_start();
                InputAction::None
            }
            KeyCode::Char('e') if ctrl => {
                self.move_line_end();
                InputAction::None
            }
            KeyCode::Char('u') if ctrl => {
                let start = self.line_start_of(self.cursor);
                self.text.drain(start..self.cursor);
                self.cursor = start;
                self.reset_popup();
                InputAction::None
            }
            KeyCode::Char('k') if ctrl => {
                let end = self.line_end_of(self.cursor);
                self.text.drain(self.cursor..end);
                self.reset_popup();
                InputAction::None
            }
            KeyCode::Char('w') if ctrl => {
                self.delete_word_back();
                InputAction::None
            }
            KeyCode::Backspace if alt => {
                self.delete_word_back();
                InputAction::None
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.text, self.cursor);
                    self.text.drain(prev..self.cursor);
                    self.cursor = prev;
                    self.reset_popup();
                }
                InputAction::None
            }
            KeyCode::Delete => {
                if self.cursor < self.text.len() {
                    let next = next_char_boundary(&self.text, self.cursor);
                    self.text.drain(self.cursor..next);
                    self.reset_popup();
                }
                InputAction::None
            }
            KeyCode::Left if ctrl || alt => {
                self.move_word_left();
                InputAction::None
            }
            KeyCode::Right if ctrl || alt => {
                self.move_word_right();
                InputAction::None
            }
            KeyCode::Left => {
                if self.cursor > 0 {
                    self.cursor = prev_char_boundary(&self.text, self.cursor);
                }
                InputAction::None
            }
            KeyCode::Right => {
                if self.cursor < self.text.len() {
                    self.cursor = next_char_boundary(&self.text, self.cursor);
                }
                InputAction::None
            }
            KeyCode::Home => {
                self.move_line_start();
                InputAction::None
            }
            KeyCode::End => {
                self.move_line_end();
                InputAction::None
            }
            KeyCode::Up => {
                if self.cursor_row_col().0 > 0 {
                    self.move_vertical(-1);
                } else {
                    self.history_prev();
                }
                InputAction::None
            }
            KeyCode::Down => {
                if self.cursor_row_col().0 + 1 < self.line_count() {
                    self.move_vertical(1);
                } else {
                    self.history_next();
                }
                InputAction::None
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert_char(c);
                InputAction::None
            }
            _ => InputAction::None,
        }
    }

    fn handle_secret_key(&mut self, key: KeyEvent, ctrl: bool) -> InputAction {
        match key.code {
            KeyCode::Enter => {
                let value = std::mem::take(&mut self.text);
                self.cursor = 0;
                self.mode = InputMode::Normal;
                InputAction::SubmitSecret(value)
            }
            KeyCode::Esc => {
                self.exit_secret_mode();
                InputAction::CancelSecret
            }
            KeyCode::Char('c') if ctrl => {
                self.exit_secret_mode();
                InputAction::CancelSecret
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.text, self.cursor);
                    self.text.drain(prev..self.cursor);
                    self.cursor = prev;
                }
                InputAction::None
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                InputAction::None
            }
            _ => InputAction::None,
        }
    }

    fn apply_completion(&mut self, entry: &Entry) {
        self.text = entry.replacement.clone();
        self.cursor = self.text.len();
        self.reset_popup();
    }

    fn reset_popup(&mut self) {
        self.popup_selected = 0;
        self.popup_navigated = false;
        self.popup_dismissed = false;
    }

    fn insert_char(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.history_idx = None;
        self.reset_popup();
    }

    fn line_start_of(&self, pos: usize) -> usize {
        self.text[..pos].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end_of(&self, pos: usize) -> usize {
        self.text[pos..]
            .find('\n')
            .map_or(self.text.len(), |i| pos + i)
    }

    fn move_line_start(&mut self) {
        self.cursor = self.line_start_of(self.cursor);
    }

    fn move_line_end(&mut self) {
        self.cursor = self.line_end_of(self.cursor);
    }

    fn move_word_left(&mut self) {
        let mut p = self.cursor;
        while p > 0 {
            let prev = prev_char_boundary(&self.text, p);
            if !self.text[prev..p].chars().all(char::is_whitespace) {
                break;
            }
            p = prev;
        }
        while p > 0 {
            let prev = prev_char_boundary(&self.text, p);
            if self.text[prev..p].chars().all(char::is_whitespace) {
                break;
            }
            p = prev;
        }
        self.cursor = p;
    }

    fn move_word_right(&mut self) {
        let mut p = self.cursor;
        while p < self.text.len() {
            let next = next_char_boundary(&self.text, p);
            if self.text[p..next].chars().all(char::is_whitespace) {
                break;
            }
            p = next;
        }
        while p < self.text.len() {
            let next = next_char_boundary(&self.text, p);
            if !self.text[p..next].chars().all(char::is_whitespace) {
                break;
            }
            p = next;
        }
        self.cursor = p;
    }

    fn delete_word_back(&mut self) {
        let orig = self.cursor;
        self.move_word_left();
        if self.cursor < orig {
            self.text.drain(self.cursor..orig);
            self.reset_popup();
        }
    }

    fn move_vertical(&mut self, delta: isize) {
        let (row, col_target) = self.cursor_row_col();
        let target_row = row.saturating_add_signed(delta);
        let mut cur_row = 0usize;
        let mut line_start = 0usize;
        for (i, ch) in self.text.char_indices() {
            if cur_row == target_row {
                break;
            }
            if ch == '\n' {
                cur_row += 1;
                line_start = i + 1;
            }
        }
        if cur_row != target_row {
            return;
        }
        let line_end = self.line_end_of(line_start);
        let line = &self.text[line_start..line_end];
        let mut cells = 0usize;
        let mut best = line_start;
        for (rel, ch) in line.char_indices() {
            let w = UnicodeWidthStr::width(ch.encode_utf8(&mut [0u8; 4]) as &str);
            if cells + w > col_target {
                break;
            }
            cells += w;
            best = line_start + rel + ch.len_utf8();
        }
        self.cursor = best;
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_idx {
            None => {
                self.draft_before_history = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next);
        self.text = self.history[next].clone();
        self.cursor = self.text.len();
        self.reset_popup();
    }

    fn history_next(&mut self) {
        let Some(cur) = self.history_idx else {
            return;
        };
        if cur + 1 < self.history.len() {
            let next = cur + 1;
            self.history_idx = Some(next);
            self.text = self.history[next].clone();
        } else {
            self.history_idx = None;
            self.text = std::mem::take(&mut self.draft_before_history);
        }
        self.cursor = self.text.len();
        self.reset_popup();
    }
}

fn prev_char_boundary(s: &str, mut pos: usize) -> usize {
    pos = pos.saturating_sub(1);
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn next_char_boundary(s: &str, mut pos: usize) -> usize {
    if pos >= s.len() {
        return s.len();
    }
    pos += 1;
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn secret_mode_masks_output_and_clears_on_submit_or_escape() {
        let mut input = InputBox::default();
        input.enter_secret_mode();
        for ch in "vlr_secret_123456".chars() {
            input.handle_key(key(KeyCode::Char(ch)), Mode::Setup);
        }
        assert_eq!(input.masked_display(), "•".repeat(17));
        let act = input.handle_key(key(KeyCode::Enter), Mode::Setup);
        assert_eq!(act, InputAction::SubmitSecret("vlr_secret_123456".into()));
        assert_eq!(input.text(), "");
        assert_eq!(input.input_mode(), InputMode::Normal);

        input.enter_secret_mode();
        input.handle_key(key(KeyCode::Char('x')), Mode::Setup);
        assert_eq!(
            input.handle_key(key(KeyCode::Esc), Mode::Setup),
            InputAction::CancelSecret
        );
        assert_eq!(input.text(), "");
    }

    #[test]
    fn multiline_paste_and_backslash_continuation_work() {
        let mut input = InputBox::default();
        input.paste("line 1\r\nline 2");
        assert_eq!(input.text(), "line 1\nline 2");
        assert_eq!(input.line_count(), 2);

        input.handle_key(key(KeyCode::Char('\\')), Mode::Session);
        assert_eq!(
            input.handle_key(key(KeyCode::Enter), Mode::Session),
            InputAction::None
        );
        assert_eq!(input.text(), "line 1\nline 2\n");
    }

    #[test]
    fn slash_popup_navigates_and_completes() {
        let mut input = InputBox::default();
        input.handle_key(key(KeyCode::Char('/')), Mode::Session);
        assert!(input.popup(Mode::Session).is_some());
        input.handle_key(key(KeyCode::Down), Mode::Session);
        input.handle_key(key(KeyCode::Tab), Mode::Session);
        assert_eq!(input.text(), "/verbose");
    }
}
