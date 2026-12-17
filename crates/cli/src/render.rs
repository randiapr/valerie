// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Prints agent events to the terminal for non-interactive subcommands (`runs show`, `runs follow`)
//! and post-session summaries after leaving the TUI alternate screen.

use std::io::{IsTerminal, Write};
use std::sync::Mutex;

use valerie_core::EventSink;
use valerie_types::{AgentEvent, RunStatus, Usage, format_usd};

use crate::diff::{self, DiffKind};
use crate::redact;

const COMPACT_HEAD_LINES: usize = 5;
const COMPACT_TAIL_LINES: usize = 7;
const COMPACT_DIFF_LINES: usize = 24;

/// The banner printed at the top of an interactive session.
pub const GREETING: &str = include_str!("greeting art");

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
                    Some(e) => writeln!(out, "● {label}: {}", s.red(&redact::scrub_secrets(e))),
                    None => writeln!(out, "● {label}"),
                }
            }
            AgentEvent::UserMessage { text } => {
                writeln!(out, "\n{} {}", s.cyan(">"), s.bold(text.trim()))
            }
            AgentEvent::AssistantMessage { text } => writeln!(out, "\n{}\n", text.trim()),
            AgentEvent::ToolCall { name, args, .. } => {
                let summary = match (name.as_str(), args) {
                    ("shell", a) => format!("$ {}", a["command"].as_str().unwrap_or("?")),
                    ("write_file", a) => {
                        let path = a["path"].as_str().unwrap_or("");
                        let lines = a["content"].as_str().map_or(0, |c| c.lines().count());
                        format!("write_file {path} ({lines} lines)")
                    }
                    (_, a) => {
                        let path = a["path"].as_str().or_else(|| a["hash"].as_str());
                        format!("{name} {}", path.unwrap_or(""))
                    }
                };
                let _ = writeln!(out, "{}", s.cyan(&summary));
                if name == "edit_file"
                    && let Some(diff_lines) = diff::edit_file_diff(args)
                {
                    let limit = if self.verbose {
                        usize::MAX
                    } else {
                        COMPACT_DIFF_LINES
                    };
                    for dl in diff_lines.iter().take(limit) {
                        let line = match dl.kind {
                            DiffKind::Delete => s.red(&format!("  - {}", dl.text)),
                            DiffKind::Insert => s.green(&format!("  + {}", dl.text)),
                            DiffKind::Context => s.dim(&format!("    {}", dl.text)),
                            DiffKind::Separator => s.dim("  ···"),
                        };
                        let _ = writeln!(out, "{line}");
                    }
                    if diff_lines.len() > limit {
                        let _ = writeln!(
                            out,
                            "  {}",
                            s.dim(&format!(
                                "… {} more diff lines (--verbose)",
                                diff_lines.len() - limit
                            ))
                        );
                    }
                }
                Ok(())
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
                let body = output
                    .split_once("\n---\n")
                    .map_or(output.as_str(), |(_, b)| b);
                let lines: Vec<&str> = body.lines().collect();
                if self.verbose {
                    for line in &lines {
                        let _ = writeln!(out, "  {}", s.dim(line));
                    }
                } else {
                    let ht = diff::head_tail_lines(&lines, COMPACT_HEAD_LINES, COMPACT_TAIL_LINES);
                    for line in ht.head {
                        let _ = writeln!(out, "  {}", s.dim(line));
                    }
                    if ht.omitted > 0 {
                        let _ = writeln!(
                            out,
                            "  {}",
                            s.dim(&format!("… {} lines omitted (--verbose)", ht.omitted))
                        );
                    }
                    for line in ht.tail {
                        let _ = writeln!(out, "  {}", s.dim(line));
                    }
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
            AgentEvent::Error { message } => {
                writeln!(out, "{}", s.red(&redact::scrub_secrets(message)))
            }
        };
    }

    pub fn print_totals(&self) {
        let t = self.totals.lock().unwrap_or_else(|e| e.into_inner());
        print_usage_line(&self.style, &t);
    }

    pub fn print_usage(&self, usage: &Usage) {
        print_usage_line(&self.style, usage);
    }

    pub fn heading(&self, s: &str) {
        println!("{}", self.style.bold(s));
    }

    /// A quiet status line. Never panics on a closed terminal.
    pub fn note(&self, s: &str) {
        let _ = writeln!(std::io::stdout(), "{}", self.style.dim(s));
    }
}

fn print_usage_line(style: &Style, t: &Usage) {
    if t.input_tokens + t.output_tokens == 0 {
        return;
    }
    println!(
        "{}",
        style.dim(&format!(
            "{} · {} in ({} cached) / {} out · {}",
            t.model,
            t.input_tokens,
            t.cache_read_tokens,
            t.output_tokens,
            format_usd(t.cost_micros)
        ))
    );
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
