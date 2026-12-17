// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Scrollable conversation transcript for the `ratatui` TUI.
//!
//! Renders the ASCII greeting banner, user prompts, `pulldown-cmark` Markdown assistant replies,
//! live paired tool/diff cards (`ToolCall` updated in-place when `ToolResult` arrives), notes,
//! redacted errors, and structured `DiagReport` doctor output.

use std::time::{Duration, Instant};

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use valerie_types::AgentEvent;

use crate::diff::{self, DiffKind, DiffLine};
use crate::doctor::{DiagReport, Severity};
use crate::redact;
use crate::render::GREETING;

const COMPACT_HEAD_LINES: usize = 5;
const COMPACT_TAIL_LINES: usize = 7;
const COMPACT_DIFF_LINES: usize = 24;

#[derive(Debug, Clone)]
pub struct ToolCard {
    pub call_id: String,
    pub summary: String,
    pub edit_diff: Option<Vec<DiffLine>>,
    pub output: Option<String>,
    pub is_error: bool,
    pub exit_code: Option<i32>,
    pub rewritten: Option<String>,
    pub started_at: Instant,
    pub elapsed: Option<Duration>,
}

#[derive(Debug, Clone)]
pub enum TranscriptEntry {
    Banner,
    UserMessage(String),
    AssistantMessage(String),
    Tool(ToolCard),
    Note(String),
    Heading(String),
    Error(String),
    Doctor(DiagReport),
}

pub struct Transcript {
    entries: Vec<TranscriptEntry>,
    /// Scroll offset from the top in wrapped rows; `None` means pinned to the bottom.
    scroll_offset: Option<usize>,
    /// Total wrapped visual rows at the last render width.
    last_total_rows: usize,
    last_viewport_rows: usize,
    cached_lines: Vec<Line<'static>>,
    cached_verbose: bool,
    dirty: bool,
}

impl Default for Transcript {
    fn default() -> Self {
        Self::new()
    }
}

impl Transcript {
    pub fn new() -> Self {
        Self {
            entries: vec![TranscriptEntry::Banner],
            scroll_offset: None,
            last_total_rows: 0,
            last_viewport_rows: 1,
            cached_lines: Vec::new(),
            cached_verbose: false,
            dirty: true,
        }
    }

    pub fn clear_with_banner(&mut self) {
        self.entries.clear();
        self.entries.push(TranscriptEntry::Banner);
        self.scroll_offset = None;
        self.dirty = true;
    }

    pub fn push(&mut self, entry: TranscriptEntry) {
        self.entries.push(entry);
        self.dirty = true;
    }

    pub fn push_note(&mut self, text: impl Into<String>) {
        self.push(TranscriptEntry::Note(text.into()));
    }

    pub fn push_heading(&mut self, text: impl Into<String>) {
        self.push(TranscriptEntry::Heading(text.into()));
    }

    pub fn push_error(&mut self, text: impl Into<String>) {
        self.push(TranscriptEntry::Error(redact::scrub_secrets(&text.into())));
    }

    /// Applies an [`AgentEvent`] from a live turn into the transcript, pairing `ToolResult` onto
    /// its matching `ToolCall` card in-place.
    pub fn apply_event(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::AssistantMessage { text } => {
                if !text.trim().is_empty() {
                    self.push(TranscriptEntry::AssistantMessage(text.trim().to_owned()));
                }
            }
            AgentEvent::ToolCall {
                call_id,
                name,
                args,
            } => {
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
                            .trim_end()
                            .to_owned()
                    }
                };
                let edit_diff = (name == "edit_file")
                    .then(|| diff::edit_file_diff(args))
                    .flatten();
                self.push(TranscriptEntry::Tool(ToolCard {
                    call_id: call_id.clone(),
                    summary,
                    edit_diff,
                    output: None,
                    is_error: false,
                    exit_code: None,
                    rewritten: None,
                    started_at: Instant::now(),
                    elapsed: None,
                }));
            }
            AgentEvent::ToolResult {
                call_id,
                name,
                output,
                is_error,
                exit_code,
                rewritten,
            } => {
                let body = output
                    .split_once("\n---\n")
                    .map_or(output.as_str(), |(_, b)| b)
                    .to_owned();
                if let Some(TranscriptEntry::Tool(card)) = self
                    .entries
                    .iter_mut()
                    .rev()
                    .find(|e| matches!(e, TranscriptEntry::Tool(c) if c.call_id == *call_id))
                {
                    card.output = Some(body);
                    card.is_error = *is_error;
                    card.exit_code = *exit_code;
                    card.rewritten = rewritten.clone();
                    card.elapsed = Some(card.started_at.elapsed());
                } else {
                    self.push(TranscriptEntry::Tool(ToolCard {
                        call_id: call_id.clone(),
                        summary: name.clone(),
                        edit_diff: None,
                        output: Some(body),
                        is_error: *is_error,
                        exit_code: *exit_code,
                        rewritten: rewritten.clone(),
                        started_at: Instant::now(),
                        elapsed: Some(Duration::ZERO),
                    }));
                }
                self.dirty = true;
            }
            AgentEvent::Error { message } => self.push_error(message.clone()),
            AgentEvent::RtkSavings(r) => self.push_note(format!(
                "compression saved {} tokens across {} calls",
                r.saved_tokens, r.commands
            )),
            AgentEvent::Status { .. } | AgentEvent::UserMessage { .. } | AgentEvent::Usage(_) => {}
        }
    }

    pub fn is_pinned_bottom(&self) -> bool {
        self.scroll_offset.is_none()
    }

    pub fn pin_bottom(&mut self) {
        self.scroll_offset = None;
    }

    pub fn scroll_up(&mut self, rows: usize) {
        let max_scroll = self.last_total_rows.saturating_sub(self.last_viewport_rows);
        let cur = self.scroll_offset.unwrap_or(max_scroll);
        self.scroll_offset = Some(cur.saturating_sub(rows));
    }

    pub fn scroll_down(&mut self, rows: usize) {
        let max_scroll = self.last_total_rows.saturating_sub(self.last_viewport_rows);
        let Some(cur) = self.scroll_offset else {
            return;
        };
        let next = cur.saturating_add(rows);
        if next >= max_scroll {
            self.scroll_offset = None;
        } else {
            self.scroll_offset = Some(next);
        }
    }

    pub fn lines(&mut self, verbose: bool) -> &[Line<'static>] {
        if self.dirty || self.cached_verbose != verbose {
            self.cached_lines = render_entries(&self.entries, verbose);
            self.cached_verbose = verbose;
            self.dirty = false;
        }
        &self.cached_lines
    }

    /// Computes effective scroll offset (`u16`) given rendered total wrapped rows and viewport height.
    pub fn compute_scroll(&mut self, total_rows: usize, viewport_rows: usize) -> usize {
        self.last_total_rows = total_rows;
        self.last_viewport_rows = viewport_rows.max(1);
        let max_scroll = total_rows.saturating_sub(self.last_viewport_rows);
        match self.scroll_offset {
            None => max_scroll,
            Some(pos) if pos >= max_scroll => {
                self.scroll_offset = None;
                max_scroll
            }
            Some(pos) => pos,
        }
    }
}

fn render_entries(entries: &[TranscriptEntry], verbose: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for entry in entries {
        match entry {
            TranscriptEntry::Banner => {
                for line in GREETING.trim_end().lines() {
                    lines.push(Line::from(Span::styled(
                        line.trim_end().to_owned(),
                        Style::default().fg(Color::Cyan),
                    )));
                }
                lines.push(Line::default());
            }
            TranscriptEntry::Heading(text) => {
                lines.push(Line::from(Span::styled(
                    text.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                )));
            }
            TranscriptEntry::UserMessage(text) => {
                lines.push(Line::default());
                for (idx, part) in text.lines().enumerate() {
                    let prefix = if idx == 0 { "› " } else { "  " };
                    lines.push(Line::from(vec![
                        Span::styled(
                            prefix,
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            part.to_owned(),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                    ]));
                }
            }
            TranscriptEntry::AssistantMessage(md) => {
                lines.push(Line::default());
                render_markdown(md, &mut lines);
            }
            TranscriptEntry::Tool(card) => {
                render_tool_card(card, verbose, &mut lines);
            }
            TranscriptEntry::Note(text) => {
                for line in text.lines() {
                    lines.push(Line::from(Span::styled(
                        line.to_owned(),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            TranscriptEntry::Error(text) => {
                for line in text.lines() {
                    lines.push(Line::from(Span::styled(
                        line.to_owned(),
                        Style::default().fg(Color::Red),
                    )));
                }
            }
            TranscriptEntry::Doctor(report) => {
                lines.push(Line::default());
                lines.push(Line::from(Span::styled(
                    "Diagnostics",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
                for item in &report.items {
                    let (icon, color) = match item.severity {
                        Severity::Ok => ("✓", Color::Green),
                        Severity::Warn => ("!", Color::Yellow),
                        Severity::Error => ("✗", Color::Red),
                    };
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {icon} "), Style::default().fg(color)),
                        Span::styled(
                            format!("{}: ", item.category),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(item.message.clone()),
                    ]));
                }
            }
        }
    }
    lines
}

fn render_tool_card(card: &ToolCard, verbose: bool, out: &mut Vec<Line<'static>>) {
    let status_span = match (&card.output, card.is_error, card.exit_code) {
        (None, _, _) => Span::styled(" running…", Style::default().fg(Color::Yellow)),
        (Some(_), true, _) => Span::styled(" error", Style::default().fg(Color::Red)),
        (Some(_), false, Some(code)) if code != 0 => {
            Span::styled(format!(" exit {code}"), Style::default().fg(Color::Yellow))
        }
        (Some(_), false, _) => {
            let dur = card
                .elapsed
                .map(|d| format!(" {:.1}s", d.as_secs_f32()))
                .unwrap_or_default();
            Span::styled(format!(" ok{dur}"), Style::default().fg(Color::Green))
        }
    };

    out.push(Line::from(vec![
        Span::styled("┌ ", Style::default().fg(Color::DarkGray)),
        Span::styled(card.summary.clone(), Style::default().fg(Color::Cyan)),
        status_span,
    ]));

    if let Some(rewritten) = &card.rewritten {
        out.push(Line::from(vec![
            Span::styled("│ ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("↳ via {rewritten}"),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }

    if let Some(diff_lines) = &card.edit_diff {
        let limit = if verbose {
            usize::MAX
        } else {
            COMPACT_DIFF_LINES
        };
        let max_ln = diff_lines
            .iter()
            .filter_map(|d| d.old_line.max(d.new_line))
            .max()
            .unwrap_or(1);
        let width = max_ln.to_string().len();
        for dl in diff_lines.iter().take(limit) {
            let line = match dl.kind {
                DiffKind::Delete => Line::from(vec![
                    Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{:>width$} - ", dl.old_line.unwrap_or(0)),
                        Style::default().fg(Color::Red),
                    ),
                    Span::styled(dl.text.clone(), Style::default().fg(Color::Red)),
                ]),
                DiffKind::Insert => Line::from(vec![
                    Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{:>width$} + ", dl.new_line.unwrap_or(0)),
                        Style::default().fg(Color::Green),
                    ),
                    Span::styled(dl.text.clone(), Style::default().fg(Color::Green)),
                ]),
                DiffKind::Context => Line::from(vec![
                    Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("{:>width$}   {}", dl.new_line.unwrap_or(0), dl.text),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
                DiffKind::Separator => Line::from(vec![
                    Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                    Span::styled("···", Style::default().fg(Color::DarkGray)),
                ]),
            };
            out.push(line);
        }
        if diff_lines.len() > limit {
            out.push(Line::from(vec![
                Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!(
                        "… {} more diff lines (/verbose to expand)",
                        diff_lines.len() - limit
                    ),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }
    }

    if let Some(body) = &card.output {
        let lines: Vec<&str> = body.lines().collect();
        if !lines.is_empty() {
            if verbose {
                for line in &lines {
                    out.push(Line::from(vec![
                        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                        Span::styled((*line).to_owned(), Style::default().fg(Color::DarkGray)),
                    ]));
                }
            } else {
                let ht = diff::head_tail_lines(&lines, COMPACT_HEAD_LINES, COMPACT_TAIL_LINES);
                for line in ht.head {
                    out.push(Line::from(vec![
                        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                        Span::styled((*line).to_owned(), Style::default().fg(Color::DarkGray)),
                    ]));
                }
                if ht.omitted > 0 {
                    out.push(Line::from(vec![
                        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            format!("… {} lines omitted (/verbose to expand)", ht.omitted),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ]));
                }
                for line in ht.tail {
                    out.push(Line::from(vec![
                        Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                        Span::styled((*line).to_owned(), Style::default().fg(Color::DarkGray)),
                    ]));
                }
            }
        }
    }
}

fn render_markdown(input: &str, out: &mut Vec<Line<'static>>) {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);
    let parser = Parser::new_ext(input, opts);

    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = vec![Style::default()];
    let mut in_code_block = false;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut need_list_prefix = false;

    let flush_line = |spans: &mut Vec<Span<'static>>, out: &mut Vec<Line<'static>>| {
        if !spans.is_empty() {
            out.push(Line::from(std::mem::take(spans)));
        }
    };

    for event in parser {
        let cur_style = *style_stack.last().unwrap_or(&Style::default());
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    flush_line(&mut current_spans, out);
                    let color = match level {
                        HeadingLevel::H1 | HeadingLevel::H2 => Color::Cyan,
                        _ => Color::White,
                    };
                    style_stack.push(cur_style.fg(color).add_modifier(Modifier::BOLD));
                }
                Tag::Strong => style_stack.push(cur_style.add_modifier(Modifier::BOLD)),
                Tag::Emphasis => style_stack.push(cur_style.add_modifier(Modifier::ITALIC)),
                Tag::Strikethrough => {
                    style_stack.push(cur_style.add_modifier(Modifier::CROSSED_OUT))
                }
                Tag::CodeBlock(kind) => {
                    flush_line(&mut current_spans, out);
                    in_code_block = true;
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) if !l.trim().is_empty() => {
                            format!("─── {} ", l.trim())
                        }
                        _ => "─── code ".to_owned(),
                    };
                    out.push(Line::from(Span::styled(
                        lang,
                        Style::default().fg(Color::DarkGray),
                    )));
                    style_stack.push(Style::default().fg(Color::Gray));
                }
                Tag::List(start) => {
                    flush_line(&mut current_spans, out);
                    list_stack.push(start);
                }
                Tag::Item => {
                    flush_line(&mut current_spans, out);
                    need_list_prefix = true;
                }
                Tag::BlockQuote(_) => {
                    flush_line(&mut current_spans, out);
                    style_stack.push(cur_style.fg(Color::DarkGray).add_modifier(Modifier::ITALIC));
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Heading(_) => {
                    flush_line(&mut current_spans, out);
                    style_stack.pop();
                    out.push(Line::default());
                }
                TagEnd::Paragraph => {
                    flush_line(&mut current_spans, out);
                    if list_stack.is_empty() {
                        out.push(Line::default());
                    }
                }
                TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => {
                    style_stack.pop();
                }
                TagEnd::CodeBlock => {
                    flush_line(&mut current_spans, out);
                    in_code_block = false;
                    style_stack.pop();
                    out.push(Line::from(Span::styled(
                        "───",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                TagEnd::List(_) => {
                    flush_line(&mut current_spans, out);
                    list_stack.pop();
                    if list_stack.is_empty() {
                        out.push(Line::default());
                    }
                }
                TagEnd::Item => {
                    flush_line(&mut current_spans, out);
                    need_list_prefix = false;
                }
                TagEnd::BlockQuote(_) => {
                    flush_line(&mut current_spans, out);
                    style_stack.pop();
                }
                _ => {}
            },
            Event::Text(text) => {
                if in_code_block {
                    for line in text.split('\n') {
                        if !line.is_empty() || !current_spans.is_empty() {
                            out.push(Line::from(vec![
                                Span::styled("  ", Style::default().fg(Color::DarkGray)),
                                Span::styled(line.to_owned(), cur_style),
                            ]));
                        }
                    }
                } else {
                    if need_list_prefix {
                        let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                        let bullet = match list_stack.last_mut() {
                            Some(Some(n)) => {
                                let label = format!("{indent}{n}. ");
                                *n += 1;
                                label
                            }
                            _ => format!("{indent}• "),
                        };
                        current_spans.push(Span::styled(bullet, Style::default().fg(Color::Cyan)));
                        need_list_prefix = false;
                    }
                    current_spans.push(Span::styled(text.into_string(), cur_style));
                }
            }
            Event::Code(code) => {
                if need_list_prefix {
                    current_spans.push(Span::styled("• ", Style::default().fg(Color::Cyan)));
                    need_list_prefix = false;
                }
                current_spans.push(Span::styled(
                    format!("`{code}`"),
                    Style::default().fg(Color::Yellow),
                ));
            }
            Event::SoftBreak => {
                current_spans.push(Span::raw(" "));
            }
            Event::HardBreak => {
                flush_line(&mut current_spans, out);
            }
            Event::Rule => {
                flush_line(&mut current_spans, out);
                out.push(Line::from(Span::styled(
                    "────────────────────────────────",
                    Style::default().fg(Color::DarkGray),
                )));
            }
            _ => {}
        }
    }
    flush_line(&mut current_spans, out);
    // Avoid trailing blank lines stacking up.
    while out.last().is_some_and(|l| l.spans.is_empty()) {
        out.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_tool_call_and_result_with_edit_diff() {
        let mut t = Transcript::new();
        t.apply_event(&AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "edit_file".into(),
            args: serde_json::json!({
                "path": "src/main.rs",
                "old_string": "let a = 1;\n",
                "new_string": "let a = 2;\n"
            }),
        });
        t.apply_event(&AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "edit_file".into(),
            output: "edited src/main.rs".into(),
            is_error: false,
            exit_code: None,
            rewritten: None,
        });

        let rendered: String = t
            .lines(false)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("edit_file src/main.rs"));
        assert!(rendered.contains("let a = 1;"));
        assert!(rendered.contains("let a = 2;"));
        assert!(rendered.contains("edited src/main.rs"));
    }

    #[test]
    fn renders_markdown_headings_code_and_lists() {
        let mut t = Transcript::new();
        t.push(TranscriptEntry::AssistantMessage(
            "## Summary\n\n- updated `login.rs`\n\n```rust\nfn ok() {}\n```".into(),
        ));
        let text: String = t
            .lines(false)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Summary"));
        assert!(text.contains("• updated `login.rs`"));
        assert!(text.contains("─── rust"));
        assert!(text.contains("fn ok() {}"));
    }
}
