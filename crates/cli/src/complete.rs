// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Slash-command autocomplete for the interactive CLI (`setup> ` and `> ` prompts).
//!
//! Typing `/` opens a live menu below the prompt (via rustyline's [`Hinter`]) that narrows as
//! you type:
//! - `Up` / `Down` (or `Shift-Tab`) moves the selection when multiple entries match.
//! - `Tab`, `Right` (at end of line) or `Enter` (while a prefix is incomplete or selected)
//!   fills in the highlighted command or `/model` id.
//! - `Esc` dismisses the menu for the current line; `Tab` still completes through [`Completer`].

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use rustyline::completion::{Completer, Pair};
use rustyline::config::BellStyle;
use rustyline::highlight::Highlighter;
use rustyline::hint::{Hint, Hinter};
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{
    Cmd, CompletionType, ConditionalEventHandler, Config, Context, Editor, Event, EventContext,
    EventHandler, Helper, KeyCode, KeyEvent, Modifiers, RepeatCount,
};
use valerie_core::pricing::known_models;

/// Maximum rows shown in the live menu below the prompt (fits every setup command at once and
/// stays well within a 24-row terminal).
const MAX_VISIBLE: usize = 9;

/// Which prompt is currently reading a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Before a session is open (`setup> `).
    Setup,
    /// Inside an open session (`> `).
    Session,
}

#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    /// Slash command name including the leading `/` (e.g. `"/backend"`).
    pub name: &'static str,
    /// Optional argument placeholder (e.g. `Some("<url>")`). Commands with an argument complete
    /// with a trailing space so the user can type the value straight away.
    pub arg: Option<&'static str>,
    /// Short one-line description shown in the menu.
    pub description: &'static str,
    /// Aliases stay out of the bare `/` list so it doesn't repeat actions, and match once the
    /// user types a prefix after `/` (such as `/q` for `/quit` or `/c` for `/connect`).
    pub alias: bool,
}

pub const SETUP_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "/backend",
        arg: Some("<url>"),
        description: "set the backend URL (saved)",
        alias: false,
    },
    CommandSpec {
        name: "/token",
        arg: Some("<token>"),
        description: "use a backend token for this session",
        alias: false,
    },
    CommandSpec {
        name: "/login",
        arg: None,
        description: "sign in through the browser",
        alias: false,
    },
    CommandSpec {
        name: "/model",
        arg: Some("<id>"),
        description: "set the model (saved)",
        alias: false,
    },
    CommandSpec {
        name: "/status",
        arg: None,
        description: "show current backend, sign-in and model",
        alias: false,
    },
    CommandSpec {
        name: "/doctor",
        arg: None,
        description: "check backend, sign-in and model gateway",
        alias: false,
    },
    CommandSpec {
        name: "/retry",
        arg: None,
        description: "try connecting again",
        alias: false,
    },
    CommandSpec {
        name: "/help",
        arg: None,
        description: "list setup commands",
        alias: false,
    },
    CommandSpec {
        name: "/exit",
        arg: None,
        description: "leave valerie",
        alias: false,
    },
    CommandSpec {
        name: "/connect",
        arg: None,
        description: "try connecting again",
        alias: true,
    },
    CommandSpec {
        name: "/quit",
        arg: None,
        description: "leave valerie",
        alias: true,
    },
    CommandSpec {
        name: "/?",
        arg: None,
        description: "list setup commands",
        alias: true,
    },
];

pub const SESSION_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "/help",
        arg: None,
        description: "show commands",
        alias: false,
    },
    CommandSpec {
        name: "/exit",
        arg: None,
        description: "end the session",
        alias: false,
    },
    CommandSpec {
        name: "/quit",
        arg: None,
        description: "end the session",
        alias: true,
    },
    CommandSpec {
        name: "/?",
        arg: None,
        description: "show commands",
        alias: true,
    },
];

pub fn commands(mode: Mode) -> &'static [CommandSpec] {
    match mode {
        Mode::Setup => SETUP_COMMANDS,
        Mode::Session => SESSION_COMMANDS,
    }
}

pub type LineEditor = Editor<CommandHelper, DefaultHistory>;

/// Builds the line editor with slash-command completion, live hints and menu navigation keys.
pub fn editor() -> rustyline::Result<(LineEditor, MenuHandle)> {
    let config = Config::builder()
        .completion_type(CompletionType::Circular)
        .bell_style(BellStyle::None)
        // Short enough that a lone Esc dismisses the menu promptly while arrow-key escape
        // sequences (\x1b[A, etc.) still arrive together without delay.
        .keyseq_timeout(Some(50))
        .build();
    let mut ed = Editor::with_config(config)?;
    let handle = MenuHandle::new();
    ed.set_helper(Some(CommandHelper::new(handle.clone())));
    bind_keys(&mut ed, &handle);
    Ok((ed, handle))
}

fn bind_keys(ed: &mut LineEditor, handle: &MenuHandle) {
    ed.bind_sequence(
        KeyEvent(KeyCode::Down, Modifiers::NONE),
        EventHandler::Conditional(Box::new(MoveHandler {
            handle: handle.clone(),
            down: true,
        })),
    );
    ed.bind_sequence(
        KeyEvent(KeyCode::Up, Modifiers::NONE),
        EventHandler::Conditional(Box::new(MoveHandler {
            handle: handle.clone(),
            down: false,
        })),
    );
    ed.bind_sequence(
        KeyEvent(KeyCode::BackTab, Modifiers::NONE),
        EventHandler::Conditional(Box::new(MoveHandler {
            handle: handle.clone(),
            down: false,
        })),
    );
    ed.bind_sequence(
        KeyEvent(KeyCode::Tab, Modifiers::NONE),
        EventHandler::Conditional(Box::new(TabHandler)),
    );
    ed.bind_sequence(
        KeyEvent(KeyCode::Enter, Modifiers::NONE),
        EventHandler::Conditional(Box::new(EnterHandler {
            handle: handle.clone(),
        })),
    );
    ed.bind_sequence(
        KeyEvent(KeyCode::Esc, Modifiers::NONE),
        EventHandler::Conditional(Box::new(EscHandler {
            handle: handle.clone(),
        })),
    );
}

#[derive(Debug)]
struct MenuState {
    mode: Mode,
    /// Input line that `selected`, `navigated` and `dismissed` belong to.
    line: String,
    selected: usize,
    navigated: bool,
    dismissed: bool,
}

impl Default for MenuState {
    fn default() -> Self {
        Self {
            mode: Mode::Session,
            line: String::new(),
            selected: 0,
            navigated: false,
            dismissed: false,
        }
    }
}

impl MenuState {
    fn sync(&mut self, line: &str, count: usize) {
        if self.line != line {
            self.line.clear();
            self.line.push_str(line);
            self.selected = 0;
            self.navigated = false;
            self.dismissed = false;
        } else if count > 0 && self.selected >= count {
            self.selected = 0;
        }
    }
}

/// Shared state between `Lines` (which switches prompt mode), [`CommandHelper`] and the menu
/// key handlers.
#[derive(Clone, Default)]
pub struct MenuHandle {
    state: Arc<Mutex<MenuState>>,
}

impl MenuHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Switches prompt mode and clears any menu state from the previous line.
    pub fn reset(&self, mode: Mode) {
        let mut s = self.lock();
        s.mode = mode;
        s.line.clear();
        s.selected = 0;
        s.navigated = false;
        s.dismissed = false;
    }

    fn mode(&self) -> Mode {
        self.lock().mode
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MenuState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    /// Text substituted into the input buffer (may end with a space for commands taking an arg).
    replacement: String,
    /// Inline ghost completion target (never includes a trailing space).
    inline: String,
    /// Left column shown in the dropdown menu.
    label: String,
    /// Right column shown in the dropdown menu (empty for model ids).
    description: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    /// Completing a slash command at `start..pos`.
    Command {
        start: usize,
        typed: &'a str,
        entries: Vec<Entry>,
        /// `typed` already equals a valid command name (e.g. `/backend` or `/help`).
        exact: bool,
    },
    /// Completing a `/model <id>` argument at `start..pos`.
    ModelArg {
        start: usize,
        typed: &'a str,
        entries: Vec<Entry>,
        /// `typed` already equals a known model id (e.g. `claude-opus-5`).
        exact: bool,
    },
    /// Inline usage hint after a command that expects a free-form value (`/backend `, `/token `).
    ArgPlaceholder(&'static str),
}

impl Target<'_> {
    fn selectable_count(&self) -> Option<usize> {
        match self {
            Self::Command {
                entries,
                exact: true,
                ..
            } if entries.len() == 1 => None,
            Self::Command { entries, .. } | Self::ModelArg { entries, .. }
                if !entries.is_empty() =>
            {
                Some(entries.len())
            }
            _ => None,
        }
    }
}

fn analyze(mode: Mode, line: &str, pos: usize) -> Option<Target<'_>> {
    let prefix = line.get(..pos)?;
    let lead = prefix.len() - prefix.trim_start().len();
    let rest = &prefix[lead..];
    if !rest.starts_with('/') {
        return None;
    }

    if let Some(ws) = rest.find(char::is_whitespace) {
        if mode != Mode::Setup {
            return None;
        }
        let cmd = &rest[..ws];
        let after_cmd = &rest[ws..];
        let arg = after_cmd.trim_start();
        if arg.contains(char::is_whitespace) {
            return None;
        }
        match cmd {
            "/model" => {
                let mut entries: Vec<Entry> = known_models()
                    .filter(|id| id.starts_with(arg))
                    .map(|id| Entry {
                        replacement: id.to_owned(),
                        inline: id.to_owned(),
                        label: id.to_owned(),
                        description: "",
                    })
                    .collect();
                if entries.is_empty() {
                    return None;
                }
                // Keep an exact match (such as `claude-opus-5` before `claude-opus-5-5`) at
                // index 0 so Enter submits it unless the user arrows to a longer id.
                if let Some(idx) = entries.iter().position(|e| e.replacement == arg)
                    && idx > 0
                {
                    let exact = entries.remove(idx);
                    entries.insert(0, exact);
                }
                let exact = entries.first().is_some_and(|e| e.replacement == arg);
                if exact && entries.len() == 1 {
                    return None;
                }
                Some(Target::ModelArg {
                    start: pos - arg.len(),
                    typed: arg,
                    entries,
                    exact,
                })
            }
            "/backend" if arg.is_empty() => Some(Target::ArgPlaceholder(
                "<url>  (e.g. http://127.0.0.1:8787)",
            )),
            "/token" if arg.is_empty() => Some(Target::ArgPlaceholder("<token>")),
            _ => None,
        }
    } else {
        // Paths like `/etc/hosts` are prompts, never commands.
        if rest[1..].contains('/') {
            return None;
        }
        let show_aliases = rest.len() > 1;
        let entries: Vec<Entry> = commands(mode)
            .iter()
            .filter(|spec| spec.name.starts_with(rest) && (!spec.alias || show_aliases))
            .map(|spec| {
                let replacement = match spec.arg {
                    Some(_) => format!("{} ", spec.name),
                    None => spec.name.to_owned(),
                };
                let label = match spec.arg {
                    Some(arg) => format!("{} {arg}", spec.name),
                    None => spec.name.to_owned(),
                };
                Entry {
                    replacement,
                    inline: spec.name.to_owned(),
                    label,
                    description: spec.description,
                }
            })
            .collect();
        if entries.is_empty() {
            return None;
        }
        let exact = entries.iter().any(|e| e.inline == rest);
        Some(Target::Command {
            start: lead,
            typed: rest,
            entries,
            exact,
        })
    }
}

fn format_menu(inline: &str, entries: &[Entry], selected: usize) -> String {
    let mut out = String::from(inline);
    let label_width = entries.iter().map(|e| e.label.len()).max().unwrap_or(0);
    let (start, end) = if entries.len() <= MAX_VISIBLE {
        (0, entries.len())
    } else {
        let page = MAX_VISIBLE - 1;
        let start = selected.saturating_sub(page / 2).min(entries.len() - page);
        (start, start + page)
    };
    for (i, entry) in entries.iter().enumerate().take(end).skip(start) {
        let marker = if i == selected { "› " } else { "  " };
        out.push('\n');
        out.push_str(marker);
        if entry.description.is_empty() {
            out.push_str(&entry.label);
        } else {
            out.push_str(&format!(
                "{:<label_width$}  {}",
                entry.label, entry.description
            ));
        }
    }
    if entries.len() > MAX_VISIBLE {
        out.push_str(&format!(
            "\n  {}/{} · Tab/Enter to select, type to filter",
            selected + 1,
            entries.len()
        ));
    }
    out
}

/// Hint displayed inline and/or as a menu below the prompt. Plain text only; ANSI styling is
/// applied in [`Highlighter::highlight_hint`] so rustyline's layout math stays exact.
#[derive(Debug, PartialEq, Eq)]
pub struct CommandHint {
    display: String,
    completion: Option<String>,
}

impl Hint for CommandHint {
    fn display(&self) -> &str {
        &self.display
    }

    fn completion(&self) -> Option<&str> {
        self.completion.as_deref()
    }
}

pub struct CommandHelper {
    handle: MenuHandle,
}

impl CommandHelper {
    pub fn new(handle: MenuHandle) -> Self {
        Self { handle }
    }
}

impl Helper for CommandHelper {}
impl Validator for CommandHelper {}

impl Completer for CommandHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let mode = self.handle.mode();
        let Some(target) = analyze(mode, line, pos) else {
            return Ok((pos, Vec::new()));
        };
        let (start, typed, entries) = match target {
            Target::Command {
                start,
                typed,
                entries,
                ..
            }
            | Target::ModelArg {
                start,
                typed,
                entries,
                ..
            } => (start, typed, entries),
            Target::ArgPlaceholder(_) => return Ok((pos, Vec::new())),
        };
        let followed_by_space = line.as_bytes().get(pos) == Some(&b' ');
        let mut pairs: Vec<Pair> = entries
            .into_iter()
            .map(|e| {
                let replacement = if followed_by_space {
                    e.replacement.trim_end().to_owned()
                } else {
                    e.replacement
                };
                Pair {
                    display: e.label,
                    replacement,
                }
            })
            .collect();
        // When the typed text is already an exact match and there are longer matches (e.g.
        // `/model claude-opus-5` with `claude-opus-5-5`), skip the no-op self-match so the
        // first Tab advances to the next candidate.
        if pairs.len() > 1 {
            pairs.retain(|p| p.replacement != typed);
        }
        Ok((start, pairs))
    }
}

impl Hinter for CommandHelper {
    type Hint = CommandHint;

    fn hint(&self, line: &str, pos: usize, _ctx: &Context<'_>) -> Option<CommandHint> {
        if pos != line.len() {
            return None;
        }
        let mut state = self.handle.lock();
        let target = analyze(state.mode, line, pos)?;
        match target {
            Target::ArgPlaceholder(text) => {
                state.sync(line, 0);
                if state.dismissed {
                    return None;
                }
                Some(CommandHint {
                    display: text.to_owned(),
                    completion: None,
                })
            }
            Target::Command {
                typed,
                entries,
                exact,
                ..
            } => {
                state.sync(line, entries.len());
                if state.dismissed {
                    return None;
                }
                if exact && entries.len() == 1 {
                    let entry = &entries[0];
                    let completion = entry
                        .replacement
                        .strip_prefix(typed)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)?;
                    let display = entry.label.strip_prefix(typed).unwrap_or("").to_owned();
                    return Some(CommandHint {
                        display,
                        completion: Some(completion),
                    });
                }
                let selected = state.selected;
                let entry = &entries[selected];
                let inline = if entries.len() == 1 {
                    entry.inline.strip_prefix(typed).unwrap_or("")
                } else {
                    ""
                };
                let completion = entry
                    .replacement
                    .strip_prefix(typed)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Some(CommandHint {
                    display: format_menu(inline, &entries, selected),
                    completion,
                })
            }
            Target::ModelArg { typed, entries, .. } => {
                state.sync(line, entries.len());
                if state.dismissed {
                    return None;
                }
                let selected = state.selected;
                let entry = &entries[selected];
                let inline = if entries.len() == 1 {
                    entry.inline.strip_prefix(typed).unwrap_or("")
                } else {
                    ""
                };
                let completion = entry
                    .replacement
                    .strip_prefix(typed)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Some(CommandHint {
                    display: format_menu(inline, &entries, selected),
                    completion,
                })
            }
        }
    }
}

impl Highlighter for CommandHelper {
    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        let mut out = String::with_capacity(hint.len() + 32);
        for (idx, line) in hint.split('\n').enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            if line.is_empty() {
                continue;
            }
            if idx > 0 && line.starts_with("› ") {
                if let Some((left, right)) = line.split_once("  ") {
                    out.push_str("\x1b[1;36m");
                    out.push_str(left);
                    out.push_str("\x1b[0m  ");
                    out.push_str(right);
                } else {
                    out.push_str("\x1b[1;36m");
                    out.push_str(line);
                    out.push_str("\x1b[0m");
                }
            } else {
                out.push_str("\x1b[2m");
                out.push_str(line);
                out.push_str("\x1b[0m");
            }
        }
        Cow::Owned(out)
    }
}

struct MoveHandler {
    handle: MenuHandle,
    down: bool,
}

impl ConditionalEventHandler for MoveHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        ctx: &EventContext,
    ) -> Option<Cmd> {
        if !ctx.has_hint() || ctx.pos() != ctx.line().len() {
            return None;
        }
        let mut state = self.handle.lock();
        if state.dismissed {
            return None;
        }
        let target = analyze(state.mode, ctx.line(), ctx.pos())?;
        let count = target.selectable_count()?;
        state.sync(ctx.line(), count);
        if count <= 1 {
            return Some(Cmd::Noop);
        }
        state.selected = if self.down {
            (state.selected + 1) % count
        } else {
            (state.selected + count - 1) % count
        };
        state.navigated = true;
        Some(Cmd::Repaint)
    }
}

struct TabHandler;

impl ConditionalEventHandler for TabHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        ctx: &EventContext,
    ) -> Option<Cmd> {
        if ctx.pos() == ctx.line().len() && ctx.has_hint() && ctx.hint_text().is_some() {
            Some(Cmd::CompleteHint)
        } else {
            None
        }
    }
}

struct EnterHandler {
    handle: MenuHandle,
}

impl ConditionalEventHandler for EnterHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        ctx: &EventContext,
    ) -> Option<Cmd> {
        if ctx.pos() != ctx.line().len() || !ctx.has_hint() || ctx.hint_text().is_none() {
            return None;
        }
        let state = self.handle.lock();
        if state.dismissed {
            return None;
        }
        let target = analyze(state.mode, ctx.line(), ctx.pos())?;
        let complete = match target {
            Target::Command { exact, .. } => state.navigated || !exact,
            Target::ModelArg { typed, exact, .. } => {
                state.navigated || (!typed.is_empty() && !exact)
            }
            Target::ArgPlaceholder(_) => false,
        };
        complete.then_some(Cmd::CompleteHint)
    }
}

struct EscHandler {
    handle: MenuHandle,
}

impl ConditionalEventHandler for EscHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        ctx: &EventContext,
    ) -> Option<Cmd> {
        if !ctx.has_hint() {
            return None;
        }
        let mut state = self.handle.lock();
        state.line.clear();
        state.line.push_str(ctx.line());
        state.dismissed = true;
        Some(Cmd::Repaint)
    }
}

#[cfg(test)]
mod tests {
    use rustyline::completion::Candidate;

    use super::*;

    fn helper(mode: Mode) -> (CommandHelper, MenuHandle) {
        let handle = MenuHandle::new();
        handle.reset(mode);
        (CommandHelper::new(handle.clone()), handle)
    }

    fn empty_ctx() -> DefaultHistory {
        DefaultHistory::new()
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.next() == Some('[') {
                for ch in chars.by_ref() {
                    if ch == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn setup_bare_slash_lists_primary_commands_only() {
        let (h, _) = helper(Mode::Setup);
        let hist = empty_ctx();
        let ctx = Context::new(&hist);

        let hint = h.hint("/", 1, &ctx).expect("hint on /");
        assert_eq!(hint.completion(), Some("backend "));
        assert!(hint.display().contains("› /backend <url>"));
        assert!(hint.display().contains("  /model <id>"));
        assert!(hint.display().contains("  /exit"));
        assert!(!hint.display().contains("/quit"));
        assert!(!hint.display().contains("/connect"));

        let (start, pairs) = h.complete("/", 1, &ctx).unwrap();
        assert_eq!(start, 0);
        let replacements: Vec<&str> = pairs.iter().map(Candidate::replacement).collect();
        assert_eq!(
            replacements,
            vec![
                "/backend ",
                "/token ",
                "/login",
                "/model ",
                "/status",
                "/doctor",
                "/retry",
                "/help",
                "/exit",
            ]
        );
    }

    #[test]
    fn session_bare_slash_lists_session_commands() {
        let (h, _) = helper(Mode::Session);
        let hist = empty_ctx();
        let ctx = Context::new(&hist);

        let hint = h.hint("/", 1, &ctx).expect("hint on /");
        assert_eq!(hint.completion(), Some("help"));
        assert!(hint.display().contains("› /help"));
        assert!(hint.display().contains("  /exit"));
        assert!(!hint.display().contains("/backend"));

        // Aliases still complete once typed.
        let hint = h.hint("/q", 2, &ctx).expect("hint on /q");
        assert_eq!(hint.completion(), Some("uit"));
        assert!(hint.display().starts_with("uit\n› /quit"));
    }

    #[test]
    fn prefix_narrows_and_completes_with_trailing_space_for_arg_commands() {
        let (h, _) = helper(Mode::Setup);
        let hist = empty_ctx();
        let ctx = Context::new(&hist);

        let hint = h.hint("/b", 2, &ctx).expect("hint on /b");
        assert_eq!(hint.completion(), Some("ackend "));
        assert!(hint.display().starts_with("ackend\n› /backend <url>"));

        let hint = h.hint("/c", 2, &ctx).expect("alias /connect");
        assert_eq!(hint.completion(), Some("onnect"));

        // Exact no-arg command has no hint left.
        assert!(h.hint("/login", 6, &ctx).is_none());

        // Exact arg command shows inline placeholder and completes the space.
        let hint = h.hint("/backend", 8, &ctx).expect("placeholder hint");
        assert_eq!(hint.display(), " <url>");
        assert_eq!(hint.completion(), Some(" "));

        // After the space, shows usage hint without completing.
        let hint = h.hint("/backend ", 9, &ctx).expect("usage hint");
        assert!(hint.display().contains("<url>"));
        assert_eq!(hint.completion(), None);
        assert!(h.hint("/backend http://", 16, &ctx).is_none());
    }

    #[test]
    fn paths_and_plain_prompts_do_not_complete() {
        let (h, _) = helper(Mode::Session);
        let hist = empty_ctx();
        let ctx = Context::new(&hist);

        for line in [
            "",
            "fix the bug",
            "/etc/hosts",
            "/etc/hosts has a typo",
            "/nope",
        ] {
            assert!(h.hint(line, line.len(), &ctx).is_none(), "line: {line:?}");
            let (_, pairs) = h.complete(line, line.len(), &ctx).unwrap();
            assert!(pairs.is_empty(), "line: {line:?}");
        }
    }

    #[test]
    fn model_argument_completes_known_models_and_prioritizes_exact_match() {
        let (h, handle) = helper(Mode::Setup);
        let hist = empty_ctx();
        let ctx = Context::new(&hist);

        let hint = h.hint("/model ", 7, &ctx).expect("model list");
        assert_eq!(hint.completion(), Some("claude-opus-5-5"));
        assert!(hint.display().contains("› claude-opus-5-5"));
        // Fits within MAX_VISIBLE rows plus inline prefix.
        assert_eq!(hint.display().lines().count(), MAX_VISIBLE + 1);

        let hint = h.hint("/model gem", 10, &ctx).expect("gemini filter");
        assert!(hint.completion().unwrap().starts_with("ini-"));
        assert!(!hint.display().contains("claude-"));

        // Exact prefix match (`claude-opus-5` vs `claude-opus-5-5`) sits at index 0 with no
        // completion suffix so Enter submits it; Tab advances to `claude-opus-5-5`.
        let line = "/model claude-opus-5";
        let hint = h.hint(line, line.len(), &ctx).expect("exact + longer");
        assert_eq!(hint.completion(), None);
        let (start, pairs) = h.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(start, 7);
        let replacements: Vec<&str> = pairs.iter().map(Candidate::replacement).collect();
        assert_eq!(replacements, vec!["claude-opus-5-5"]);

        // Navigating down selects `claude-opus-5-5` with completion `-5`.
        handle.lock().selected = 1;
        handle.lock().navigated = true;
        let hint = h.hint(line, line.len(), &ctx).expect("selected longer");
        assert_eq!(hint.completion(), Some("-5"));

        // Fully unique model has no hint left.
        let full = "/model claude-opus-5-5";
        assert!(h.hint(full, full.len(), &ctx).is_none());
    }

    #[test]
    fn leading_spaces_and_mid_line_completion_work() {
        let (h, _) = helper(Mode::Setup);
        let hist = empty_ctx();
        let ctx = Context::new(&hist);

        let hint = h.hint("  /lo", 5, &ctx).expect("leading space");
        assert_eq!(hint.completion(), Some("gin"));

        let (start, pairs) = h.complete("  /b http://h:1", 4, &ctx).unwrap();
        assert_eq!(start, 2);
        // Existing space after cursor avoids inserting a double space.
        assert_eq!(pairs[0].replacement(), "/backend");
    }

    #[test]
    fn menu_rows_fit_80_columns_and_highlight_preserves_text() {
        for mode in [Mode::Setup, Mode::Session] {
            let (h, _) = helper(mode);
            let hist = empty_ctx();
            let ctx = Context::new(&hist);

            let hint = h.hint("/", 1, &ctx).unwrap();
            assert!(
                !hint.display().contains('\x1b'),
                "raw hint display must not contain ANSI escapes"
            );
            for line in hint.display().lines() {
                assert!(line.chars().count() <= 80, "menu line too wide: {line:?}");
            }
            let styled = h.highlight_hint(hint.display());
            assert_eq!(strip_ansi(&styled), hint.display());
        }
    }

    #[test]
    fn all_commands_match_their_parsers() {
        for spec in SESSION_COMMANDS {
            assert!(
                !matches!(
                    crate::session::parse_line(spec.name),
                    crate::session::Input::Unknown(_) | crate::session::Input::Prompt(_)
                ),
                "session parser rejected {}",
                spec.name
            );
        }
        for spec in SETUP_COMMANDS {
            assert!(
                crate::setup::is_known_command(spec.name),
                "setup parser rejected {}",
                spec.name
            );
        }
    }
}
