// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Single-source-of-truth slash-command registry for the interactive TUI (`Setup` and `Session`
//! modes). Drives command parsing, generated `/help` output, and the live autocomplete popup so
//! they can never drift apart.
//!
//! Model and SDLC role selection are governed exclusively by the dashboard, so neither `/model`
//! nor `/role` exists here.

/// Maximum rows shown at once in the floating autocomplete popup.
pub const MAX_VISIBLE: usize = 9;

/// Which prompt mode is currently active in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Before a session is open (`setup>`).
    Setup,
    /// Inside an open session (`>`).
    Session,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandId {
    // Setup-only
    Backend,
    Token,
    Login,
    Retry,
    // Shared
    Status,
    Doctor,
    Help,
    Exit,
    // Session-only
    Verbose,
    Clear,
    Edit,
    Mouse,
}

#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub id: CommandId,
    /// Canonical slash command name including leading `/`.
    pub name: &'static str,
    /// Optional argument placeholder (e.g. `Some("<url>")`).
    pub arg: Option<&'static str>,
    /// Short one-line description shown in both `/help` and the autocomplete popup.
    pub description: &'static str,
    /// Aliases stay hidden from the bare `/` list so actions aren't repeated, and match once the
    /// user types a prefix after `/` (e.g. `/q` for `/quit`).
    pub alias: bool,
}

pub const SETUP_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: CommandId::Backend,
        name: "/backend",
        arg: Some("<url>"),
        description: "set the backend URL (saved to config.toml)",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Token,
        name: "/token",
        arg: Some("[token]"),
        description: "enter a backend token (masked when omitted; not saved)",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Login,
        name: "/login",
        arg: None,
        description: "sign in through the browser",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Status,
        name: "/status",
        arg: None,
        description: "show current backend, sign-in and config path",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Doctor,
        name: "/doctor",
        arg: None,
        description: "check local config, backend, sign-in and model gateway",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Retry,
        name: "/retry",
        arg: None,
        description: "try connecting again (Enter on empty line)",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Help,
        name: "/help",
        arg: None,
        description: "list setup commands",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Exit,
        name: "/exit",
        arg: None,
        description: "leave valerie",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Retry,
        name: "/connect",
        arg: None,
        description: "try connecting again",
        alias: true,
    },
    CommandSpec {
        id: CommandId::Exit,
        name: "/quit",
        arg: None,
        description: "leave valerie",
        alias: true,
    },
    CommandSpec {
        id: CommandId::Help,
        name: "/?",
        arg: None,
        description: "list setup commands",
        alias: true,
    },
];

pub const SESSION_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: CommandId::Status,
        name: "/status",
        arg: None,
        description: "show session id, SDLC role, governed model, usage & cost",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Verbose,
        name: "/verbose",
        arg: None,
        description: "toggle full tool output and unified diffs",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Clear,
        name: "/clear",
        arg: None,
        description: "finish this session and open a fresh one",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Doctor,
        name: "/doctor",
        arg: None,
        description: "check local config, backend, sign-in and model gateway",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Edit,
        name: "/edit",
        arg: None,
        description: "compose a multi-line prompt in $VISUAL / $EDITOR (Ctrl+G)",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Mouse,
        name: "/mouse",
        arg: None,
        description: "toggle mouse wheel capture for native drag selection (Alt+M)",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Help,
        name: "/help",
        arg: None,
        description: "show commands and keybindings",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Exit,
        name: "/exit",
        arg: None,
        description: "end the session (Ctrl-D)",
        alias: false,
    },
    CommandSpec {
        id: CommandId::Status,
        name: "/cost",
        arg: None,
        description: "show session usage and cost",
        alias: true,
    },
    CommandSpec {
        id: CommandId::Clear,
        name: "/new",
        arg: None,
        description: "finish this session and open a fresh one",
        alias: true,
    },
    CommandSpec {
        id: CommandId::Edit,
        name: "/e",
        arg: None,
        description: "compose prompt in $EDITOR",
        alias: true,
    },
    CommandSpec {
        id: CommandId::Exit,
        name: "/quit",
        arg: None,
        description: "end the session",
        alias: true,
    },
    CommandSpec {
        id: CommandId::Help,
        name: "/?",
        arg: None,
        description: "show commands and keybindings",
        alias: true,
    },
];

pub fn commands(mode: Mode) -> &'static [CommandSpec] {
    match mode {
        Mode::Setup => SETUP_COMMANDS,
        Mode::Session => SESSION_COMMANDS,
    }
}

/// Parsed user input line for either [`Mode::Setup`] or [`Mode::Session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedLine {
    Empty,
    Command { id: CommandId, arg: Option<String> },
    Unknown(String),
    Prompt(String),
}

/// Parses a submitted line using the single-source command registry for `mode`.
pub fn parse_line(mode: Mode, line: &str) -> ParsedLine {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return ParsedLine::Empty;
    }
    let Some(rest) = trimmed.strip_prefix('/') else {
        return ParsedLine::Prompt(trimmed.to_owned());
    };
    let (token, arg) = match rest.split_once(char::is_whitespace) {
        Some((name, raw_arg)) => {
            let cleaned = raw_arg.trim();
            (name, (!cleaned.is_empty()).then(|| cleaned.to_owned()))
        }
        None => (rest, None),
    };
    // Paths like `/etc/hosts` are prompts, never commands.
    if token.is_empty() || token.contains('/') {
        return ParsedLine::Prompt(trimmed.to_owned());
    }
    let needle = format!("/{token}");
    if let Some(spec) = commands(mode).iter().find(|spec| spec.name == needle) {
        return ParsedLine::Command { id: spec.id, arg };
    }
    // In session mode, a multi-word line starting with an unknown `/word ...` is only treated as
    // an unknown command when single-word, matching existing path/sentence ergonomics; in setup
    // mode nothing can be sent to the agent anyway so unknown `/foo` is always reported.
    if mode == Mode::Session && arg.is_some() {
        ParsedLine::Prompt(trimmed.to_owned())
    } else {
        ParsedLine::Unknown(needle)
    }
}

/// Generates `/help` text directly from the command registry.
pub fn format_help(mode: Mode) -> String {
    let mut lines = Vec::new();
    match mode {
        Mode::Setup => {
            lines.push(
                "valerie isn't connected yet. Models are governed by the dashboard per Core SDLC Role."
                    .to_owned(),
            );
        }
        Mode::Session => {
            lines.push(
                "Type a request and press Enter (Shift+Enter or trailing \\ for newline). Models are governed by the dashboard."
                    .to_owned(),
            );
        }
    }
    let primary: Vec<&CommandSpec> = commands(mode).iter().filter(|s| !s.alias).collect();
    let width = primary
        .iter()
        .map(|s| match s.arg {
            Some(a) => s.name.len() + 1 + a.len(),
            None => s.name.len(),
        })
        .max()
        .unwrap_or(0);
    for spec in primary {
        let left = match spec.arg {
            Some(a) => format!("{} {a}", spec.name),
            None => spec.name.to_owned(),
        };
        lines.push(format!("  {left:<width$}  {}", spec.description));
    }
    match mode {
        Mode::Setup => {
            lines.push("  Enter          try connecting again".to_owned());
            lines.push("  Ctrl-D         leave valerie".to_owned());
        }
        Mode::Session => {
            lines.push("  Ctrl-C         cancel the running turn".to_owned());
            lines.push("  PgUp / PgDn    scroll transcript (End jumps to bottom)".to_owned());
            lines.push("  Ctrl-G         open $VISUAL / $EDITOR".to_owned());
            lines.push("  Alt-M          toggle mouse capture for native selection".to_owned());
        }
    }
    lines.join("\n")
}

/// One candidate entry shown in the floating slash-command popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Text placed in the input buffer when selected (includes trailing space for required args).
    pub replacement: String,
    pub label: String,
    pub description: &'static str,
}

/// Autocomplete target for the current single-line input buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Command { entries: Vec<Entry>, exact: bool },
    ArgHint(&'static str),
}

/// Computes slash-command completion candidates for `line` (only on single-line slash inputs).
pub fn analyze(mode: Mode, line: &str) -> Option<Target> {
    if line.contains('\n') {
        return None;
    }
    let trimmed = line.trim_start();
    if !trimmed.starts_with('/') {
        return None;
    }
    if let Some(ws) = trimmed.find(char::is_whitespace) {
        if mode != Mode::Setup {
            return None;
        }
        let cmd = &trimmed[..ws];
        let arg = trimmed[ws..].trim_start();
        if !arg.is_empty() {
            return None;
        }
        return match cmd {
            "/backend" => Some(Target::ArgHint("<url>  (e.g. http://127.0.0.1:8787)")),
            "/token" => Some(Target::ArgHint(
                "<token>  (or press Enter on `/token` for masked input)",
            )),
            _ => None,
        };
    }

    if trimmed[1..].contains('/') {
        return None;
    }
    let show_aliases = trimmed.len() > 1;
    let entries: Vec<Entry> = commands(mode)
        .iter()
        .filter(|spec| spec.name.starts_with(trimmed) && (!spec.alias || show_aliases))
        .map(|spec| {
            let replacement = match spec.arg {
                Some(a) if a.starts_with('<') => format!("{} ", spec.name),
                _ => spec.name.to_owned(),
            };
            let label = match spec.arg {
                Some(arg) => format!("{} {arg}", spec.name),
                None => spec.name.to_owned(),
            };
            Entry {
                replacement,
                label,
                description: spec.description,
            }
        })
        .collect();
    if entries.is_empty() {
        return None;
    }
    let exact = entries.iter().any(|e| e.replacement.trim_end() == trimmed);
    Some(Target::Command { entries, exact })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_model_or_role_command_exists_in_either_mode() {
        for mode in [Mode::Setup, Mode::Session] {
            for spec in commands(mode) {
                assert_ne!(spec.name, "/model");
                assert_ne!(spec.name, "/role");
            }
            assert!(matches!(parse_line(mode, "/model"), ParsedLine::Unknown(_)));
            assert!(matches!(parse_line(mode, "/role"), ParsedLine::Unknown(_)));
        }
    }

    #[test]
    fn every_registered_command_parses_and_appears_in_help() {
        for mode in [Mode::Setup, Mode::Session] {
            let help = format_help(mode);
            for spec in commands(mode) {
                assert_eq!(
                    parse_line(mode, spec.name),
                    ParsedLine::Command {
                        id: spec.id,
                        arg: None
                    }
                );
                if !spec.alias {
                    assert!(help.contains(spec.name), "missing {} in help", spec.name);
                }
            }
        }
    }

    #[test]
    fn paths_and_plain_prompts_do_not_trigger_completion() {
        for line in [
            "",
            "fix bug",
            "/etc/hosts",
            "/etc/hosts has a typo",
            "/nope",
        ] {
            assert!(analyze(Mode::Session, line).is_none(), "line: {line:?}");
        }
        assert_eq!(
            parse_line(Mode::Session, "/etc/hosts has a typo"),
            ParsedLine::Prompt("/etc/hosts has a typo".into())
        );
    }

    #[test]
    fn bare_slash_lists_primary_commands_only_and_aliases_match_on_prefix() {
        let Some(Target::Command { entries, exact }) = analyze(Mode::Session, "/") else {
            panic!("expected command list");
        };
        assert!(!exact);
        assert!(entries.iter().any(|e| e.label == "/status"));
        assert!(entries.iter().any(|e| e.label == "/verbose"));
        assert!(entries.iter().any(|e| e.label == "/clear"));
        assert!(!entries.iter().any(|e| e.label == "/quit"));
        assert!(!entries.iter().any(|e| e.label == "/new"));

        let Some(Target::Command { entries, .. }) = analyze(Mode::Session, "/n") else {
            panic!("expected /new alias");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].replacement, "/new");
    }
}
