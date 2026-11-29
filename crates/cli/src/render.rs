// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Prints agent events to the terminal.

use std::io::{IsTerminal, Write};
use std::sync::Mutex;

use valerie_core::EventSink;
use valerie_types::{AgentEvent, RunStatus, Usage, format_usd};

const MAX_OUTPUT_LINES: usize = 12;

/// The banner an interactive `valerie` prints when it starts.
const GREETING: &str = include_str!("greeting art");

struct Style {
    color: bool,
}

impl Style {
    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_owned()
        }
    }
    fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }
    fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }
    fn cyan(&self, s: &str) -> String {
        self.paint("36", s)
    }
    fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }
}

/// Terminal sink. Also totals usage so a summary can be printed at the end.
pub struct Printer {
    style: Style,
    verbose: bool,
    totals: Mutex<Usage>,
}

impl Printer {
    pub fn new(verbose: bool) -> Self {
        Self {
            style: Style {
                color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
            },
            verbose,
            totals: Mutex::new(Usage::default()),
        }
    }

    pub fn print(&self, event: &AgentEvent) {
        let s = &self.style;
        let mut out = std::io::stdout().lock();
        let _ = match event {
            AgentEvent::Status { status, error } => {
                let label = match status {
                    RunStatus::Succeeded => s.green(status.as_str()),
                    RunStatus::Failed | RunStatus::Cancelled => s.red(status.as_str()),
                    _ => s.dim(status.as_str()),
                };
                match error {
                    Some(e) => writeln!(out, "● {label}: {}", s.red(e)),
                    None => writeln!(out, "● {label}"),
                }
            }
            // Shown by `runs show`/`follow`; a live session's own user just typed it.
            AgentEvent::UserMessage { text } => {
                writeln!(out, "\n{} {}", s.cyan(">"), s.bold(text.trim()))
            }
            AgentEvent::AssistantMessage { text } => writeln!(out, "\n{}\n", text.trim()),
            AgentEvent::ToolCall { name, args, .. } => {
                let summary = match (name.as_str(), args) {
                    ("shell", a) => format!("$ {}", a["command"].as_str().unwrap_or("?")),
                    (_, a) => {
                        let path = a["path"].as_str().or_else(|| a["hash"].as_str());
                        format!("{name} {}", path.unwrap_or(""))
                    }
                };
                writeln!(out, "{}", s.cyan(&summary))
            }
            AgentEvent::ToolResult {
                output,
                is_error,
                exit_code,
                rewritten,
                ..
            } => {
                if let Some(r) = rewritten {
                    let _ = writeln!(out, "  {}", s.dim(&format!("↳ via {r}")));
                }
                // Skip the shell header; show the body.
                let body = output
                    .split_once("\n---\n")
                    .map_or(output.as_str(), |(_, b)| b);
                let lines: Vec<&str> = body.lines().collect();
                let limit = if self.verbose {
                    usize::MAX
                } else {
                    MAX_OUTPUT_LINES
                };
                for line in lines.iter().take(limit) {
                    let _ = writeln!(out, "  {}", s.dim(line));
                }
                if lines.len() > limit {
                    let _ = writeln!(
                        out,
                        "  {}",
                        s.dim(&format!("… {} more lines (--verbose)", lines.len() - limit))
                    );
                }
                match (is_error, exit_code) {
                    (true, _) => writeln!(out, "  {}", s.red("tool error")),
                    (_, Some(c)) if *c != 0 => {
                        writeln!(out, "  {}", s.yellow(&format!("exit {c}")))
                    }
                    _ => Ok(()),
                }
            }
            AgentEvent::Usage(u) => {
                let mut t = self.totals.lock().unwrap_or_else(|e| e.into_inner());
                t.model.clone_from(&u.model);
                t.input_tokens += u.input_tokens;
                t.output_tokens += u.output_tokens;
                t.cache_read_tokens += u.cache_read_tokens;
                t.cost_micros += u.cost_micros;
                Ok(())
            }
            AgentEvent::RtkSavings(r) => writeln!(
                out,
                "{}",
                s.dim(&format!(
                    "saved {} tokens across {} compressed commands or calls",
                    r.saved_tokens, r.commands
                ))
            ),
            AgentEvent::Error { message } => writeln!(out, "{}", s.red(message)),
        };
    }

    pub fn print_totals(&self) {
        let t = self.totals.lock().unwrap_or_else(|e| e.into_inner());
        if t.input_tokens + t.output_tokens == 0 {
            return;
        }
        println!(
            "{}",
            self.style.dim(&format!(
                "{} · {} in ({} cached) / {} out · {}",
                t.model,
                t.input_tokens,
                t.cache_read_tokens,
                t.output_tokens,
                format_usd(t.cost_micros)
            ))
        );
    }

    pub fn heading(&self, s: &str) {
        println!("{}", self.style.bold(s));
    }

    /// A quiet status line (e.g. what memory recalled). Never panics on a closed terminal.
    pub fn note(&self, s: &str) {
        let _ = writeln!(std::io::stdout(), "{}", self.style.dim(s));
    }

    /// Something that went wrong, in red. Never panics on a closed terminal.
    pub fn error(&self, s: &str) {
        let _ = writeln!(std::io::stdout(), "{}", self.style.red(s));
    }

    /// The `valerie` banner, then a blank line. Each line is painted on its own so a wrapped
    /// or interrupted line never leaves the terminal colored.
    pub fn greeting(&self) {
        let mut out = std::io::stdout().lock();
        for line in GREETING.trim_end().lines() {
            let _ = writeln!(out, "{}", self.style.cyan(line.trim_end()));
        }
        let _ = writeln!(out);
    }
}

/// `println!` that doesn't panic when the terminal is gone.
pub fn say(s: impl std::fmt::Display) {
    let _ = writeln!(std::io::stdout(), "{s}");
}

impl EventSink for Printer {
    fn emit(&self, event: AgentEvent) {
        self.print(&event);
    }
}

#[cfg(test)]
mod tests {
    use super::GREETING;

    #[test]
    fn greeting_fits_an_80_column_terminal() {
        let lines: Vec<&str> = GREETING.trim_end().lines().collect();
        assert!(!lines.is_empty());
        for line in lines {
            assert!(line.is_ascii(), "non-ASCII greeting line: {line:?}");
            assert!(
                line.trim_end().len() <= 80,
                "greeting line too wide: {line:?}"
            );
        }
    }
}
