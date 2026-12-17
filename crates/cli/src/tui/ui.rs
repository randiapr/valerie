// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Pure `ratatui` rendering for the `valerie` interactive TUI.

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
};
use valerie_types::{RunId, SdlcRole, Usage, format_usd};

use crate::complete::{MAX_VISIBLE, Mode, Target};
use crate::tui::input::{InputBox, InputMode};
use crate::tui::transcript::Transcript;

const MAX_INPUT_ROWS: u16 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiActivity {
    Idle,
    Connecting(String),
    Working { label: String, started_at: Instant },
    Cancelling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    None,
    Trust { dir: String },
    ConfirmClear,
}

pub struct ViewState<'a> {
    pub workspace_name: &'a str,
    pub mode: Mode,
    pub sdlc_role: Option<SdlcRole>,
    pub model: Option<&'a str>,
    pub run_id: Option<RunId>,
    pub memory_label: &'a str,
    pub verbose: bool,
    pub mouse_captured: bool,
    pub usage: &'a Usage,
    pub activity: &'a UiActivity,
    pub overlay: &'a Overlay,
    pub transcript: &'a mut Transcript,
    pub input: &'a InputBox,
}

pub fn render(frame: &mut Frame<'_>, state: &mut ViewState<'_>) {
    let area = frame.area();
    let input_content_rows = (state.input.line_count() as u16).clamp(1, MAX_INPUT_ROWS);
    let input_height = input_content_rows + 2; // top + bottom border

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(frame, chunks[0], state);
    render_transcript(frame, chunks[1], state);
    render_input(frame, chunks[2], state);
    render_footer(frame, chunks[3], state);

    // Floating slash-command popup sits directly above the input bar.
    if *state.overlay == Overlay::None
        && matches!(state.activity, UiActivity::Idle)
        && let Some((target, selected)) = state.input.popup(state.mode)
    {
        render_popup(frame, chunks[1], &target, selected);
    }

    match state.overlay {
        Overlay::None => {}
        Overlay::Trust { dir } => render_trust_modal(frame, area, dir),
        Overlay::ConfirmClear => render_confirm_clear_modal(frame, area),
    }
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &ViewState<'_>) {
    let mut left_spans = vec![
        Span::styled(
            " valerie",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" · ", Style::default().fg(Color::DarkGray)),
    ];
    match (state.sdlc_role, state.model) {
        (Some(role), Some(model)) => {
            left_spans.push(Span::styled(
                role.as_str(),
                Style::default().fg(Color::Magenta),
            ));
            left_spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            left_spans.push(Span::styled(model, Style::default().fg(Color::White)));
        }
        _ => {
            left_spans.push(Span::styled(
                "setup (governed model)",
                Style::default().fg(Color::Yellow),
            ));
        }
    }
    left_spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
    left_spans.push(Span::styled(
        state.workspace_name,
        Style::default().fg(Color::Gray),
    ));

    let mut right_parts = vec![format!("[{}]", state.memory_label)];
    if state.verbose {
        right_parts.push("[verbose]".to_owned());
    }
    if !state.mouse_captured {
        right_parts.push("[select]".to_owned());
    }
    let right_text = format!("{} ", right_parts.join(" "));

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(10),
            Constraint::Length(right_text.chars().count() as u16),
        ])
        .split(area);

    let bg = Style::default().bg(Color::Rgb(24, 28, 36));
    frame.render_widget(Paragraph::new(Line::from(left_spans)).style(bg), cols[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            right_text,
            Style::default().fg(Color::DarkGray),
        )))
        .alignment(Alignment::Right)
        .style(bg),
        cols[1],
    );
}

fn render_transcript(frame: &mut Frame<'_>, area: Rect, state: &mut ViewState<'_>) {
    let inner_width = area.width.saturating_sub(2).max(1);
    let lines = state.transcript.lines(state.verbose).to_vec();
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total_rows = paragraph.line_count(inner_width);
    let viewport_rows = area.height as usize;
    let scroll = state.transcript.compute_scroll(total_rows, viewport_rows);

    let text_area = Rect {
        x: area.x + 1,
        y: area.y,
        width: inner_width,
        height: area.height,
    };
    frame.render_widget(
        paragraph.scroll((scroll.min(u16::MAX as usize) as u16, 0)),
        text_area,
    );

    if total_rows > viewport_rows {
        let mut sb_state =
            ScrollbarState::new(total_rows.saturating_sub(viewport_rows)).position(scroll);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .style(Style::default().fg(Color::DarkGray)),
            area,
            &mut sb_state,
        );
    }

    if !state.transcript.is_pinned_bottom() && area.height >= 2 && area.width >= 26 {
        let badge = " ↓ scrolled · End to jump ";
        let badge_w = badge.chars().count() as u16;
        let rect = Rect {
            x: area.x + area.width.saturating_sub(badge_w + 2),
            y: area.y + area.height - 1,
            width: badge_w,
            height: 1,
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(
            Paragraph::new(Span::styled(
                badge,
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            rect,
        );
    }
}

fn render_input(frame: &mut Frame<'_>, area: Rect, state: &ViewState<'_>) {
    let (title, border_color) = match state.activity {
        UiActivity::Connecting(msg) => (format!(" ⏳ {msg} · Ctrl-C cancel "), Color::Yellow),
        UiActivity::Working { label, started_at } => {
            let dots = match (started_at.elapsed().as_millis() / 350) % 4 {
                0 => "",
                1 => ".",
                2 => "..",
                _ => "...",
            };
            let secs = started_at.elapsed().as_secs_f32();
            (
                format!(" ⏳ {label}{dots} ({secs:.1}s) · Ctrl-C cancel "),
                Color::Cyan,
            )
        }
        UiActivity::Cancelling => (" ⏳ cancelling… ".to_owned(), Color::Yellow),
        UiActivity::Idle => match (state.mode, state.input.input_mode()) {
            (_, InputMode::Secret) => (
                " token (masked · Enter to submit, Esc to cancel) ".to_owned(),
                Color::Yellow,
            ),
            (Mode::Setup, InputMode::Normal) => {
                (" setup> Enter retries · /help ".to_owned(), Color::Yellow)
            }
            (Mode::Session, InputMode::Normal) => (
                " > Enter sends · Shift+Enter newline · /help ".to_owned(),
                Color::DarkGray,
            ),
        },
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(Span::styled(
            title,
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let (cursor_row, cursor_col) = state.input.cursor_row_col();
    let visible_rows = inner.height.max(1) as usize;
    let scroll_y = cursor_row.saturating_sub(visible_rows - 1);

    let display_text = if state.input.input_mode() == InputMode::Secret {
        state.input.masked_display()
    } else {
        state.input.text().to_owned()
    };

    let p = Paragraph::new(display_text).scroll((scroll_y as u16, 0));
    frame.render_widget(p, inner);

    if *state.overlay == Overlay::None
        && matches!(state.activity, UiActivity::Idle)
        && inner.width > 0
    {
        let cx = inner
            .x
            .saturating_add((cursor_col as u16).min(inner.width.saturating_sub(1)));
        let cy = inner
            .y
            .saturating_add((cursor_row.saturating_sub(scroll_y) as u16).min(inner.height - 1));
        frame.set_cursor_position(Position::new(cx, cy));
    }
}

fn render_popup(frame: &mut Frame<'_>, transcript_area: Rect, target: &Target, selected: usize) {
    let lines: Vec<Line<'static>> = match target {
        Target::ArgHint(hint) => vec![Line::from(Span::styled(
            format!("  {hint}"),
            Style::default().fg(Color::DarkGray),
        ))],
        Target::Command { entries, .. } => {
            let label_w = entries.iter().map(|e| e.label.len()).max().unwrap_or(0);
            let (start, end) = if entries.len() <= MAX_VISIBLE {
                (0, entries.len())
            } else {
                let page = MAX_VISIBLE - 1;
                let s = selected.saturating_sub(page / 2).min(entries.len() - page);
                (s, s + page)
            };
            let mut out = Vec::new();
            for (i, entry) in entries.iter().enumerate().take(end).skip(start) {
                let is_sel = i == selected;
                let marker = if is_sel { "› " } else { "  " };
                let left_style = if is_sel {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                let desc_style = if is_sel {
                    Style::default().fg(Color::White)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                out.push(Line::from(vec![
                    Span::styled(marker, left_style),
                    Span::styled(format!("{:<label_w$}", entry.label), left_style),
                    Span::raw("  "),
                    Span::styled(entry.description, desc_style),
                ]));
            }
            if entries.len() > MAX_VISIBLE {
                out.push(Line::from(Span::styled(
                    format!(
                        "  {}/{} · Tab/Enter select, Esc close",
                        selected + 1,
                        entries.len()
                    ),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            out
        }
    };

    let height = (lines.len() as u16 + 2).min(transcript_area.height);
    if height < 3 {
        return;
    }
    let width = transcript_area.width.saturating_sub(2).clamp(24, 86);
    let rect = Rect {
        x: transcript_area.x + 1,
        y: transcript_area.y + transcript_area.height.saturating_sub(height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(" commands ", Style::default().fg(Color::Cyan)));
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &ViewState<'_>) {
    let left = match state.run_id {
        Some(id) => {
            let short = &id.to_string()[..8];
            let u = state.usage;
            if u.input_tokens + u.output_tokens > 0 {
                format!(
                    " session {short} · {} in ({} cached) / {} out · {}",
                    u.input_tokens,
                    u.cache_read_tokens,
                    u.output_tokens,
                    format_usd(u.cost_micros)
                )
            } else {
                format!(" session {short}")
            }
        }
        None => " not connected".to_owned(),
    };
    let right = "PgUp/Dn scroll · Ctrl-G $EDITOR · Alt-M mouse · Ctrl-D quit ";
    let left_w = (left.chars().count() as u16).min(area.width);
    let right_avail = area.width.saturating_sub(left_w + 1);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(left_w), Constraint::Min(0)])
        .split(area);

    let style = Style::default().fg(Color::DarkGray);
    frame.render_widget(Paragraph::new(left).style(style), cols[0]);
    if right_avail >= 16 {
        let right_text = if right.chars().count() as u16 <= right_avail {
            right
        } else {
            "Ctrl-G edit · Ctrl-D quit "
        };
        frame.render_widget(
            Paragraph::new(right_text)
                .alignment(Alignment::Right)
                .style(style),
            cols[1],
        );
    }
}

fn centered_rect(area: Rect, max_w: u16, height: u16) -> Rect {
    let w = area.width.saturating_sub(4).min(max_w).max(20);
    let h = area.height.saturating_sub(2).min(height).max(5);
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

fn render_trust_modal(frame: &mut Frame<'_>, area: Rect, dir: &str) {
    let rect = centered_rect(area, 74, 11);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow))
        .title(Span::styled(
            " Trust workspace? ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    let lines = vec![
        Line::from(vec![
            Span::raw("Do you trust the files in "),
            Span::styled(
                dir,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("?"),
        ]),
        Line::default(),
        Line::from("valerie will be able to read and edit files and run commands there."),
        Line::from(Span::styled(
            "Conversations go into long-term memory on the backend (shared for git repos, private otherwise).",
            Style::default().fg(Color::DarkGray),
        )),
        Line::default(),
        Line::from(vec![
            Span::styled(
                "[y] Trust folder   ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("[n / Esc] Refuse and exit", Style::default().fg(Color::Red)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        rect,
    );
}

fn render_confirm_clear_modal(frame: &mut Frame<'_>, area: Rect) {
    let rect = centered_rect(area, 64, 8);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            " Start a fresh session? ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let lines = vec![
        Line::from("This finishes the current session, clears local conversation history,"),
        Line::from("and opens a new session with the latest dashboard-governed model."),
        Line::default(),
        Line::from(vec![
            Span::styled(
                "[y] Start fresh   ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("[n / Esc] Cancel", Style::default().fg(Color::DarkGray)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        rect,
    );
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    #[test]
    fn renders_header_transcript_popup_and_footer_cleanly() {
        let backend = TestBackend::new(90, 32);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut transcript = Transcript::new();
        transcript.push(crate::tui::transcript::TranscriptEntry::UserMessage(
            "inspect auth".into(),
        ));
        let mut input = InputBox::default();
        let usage = Usage {
            model: "claude-opus-5-5".into(),
            input_tokens: 1200,
            output_tokens: 300,
            cache_read_tokens: 800,
            cost_micros: 15_000,
            ..Usage::default()
        };
        let run_id = RunId::new();

        // First render without popup so the full transcript content is visible.
        terminal
            .draw(|f| {
                let mut view = ViewState {
                    workspace_name: "valerie",
                    mode: Mode::Session,
                    sdlc_role: Some(SdlcRole::Architect),
                    model: Some("claude-opus-5-5"),
                    run_id: Some(run_id),
                    memory_label: "shared memory",
                    verbose: false,
                    mouse_captured: true,
                    usage: &usage,
                    activity: &UiActivity::Idle,
                    overlay: &Overlay::None,
                    transcript: &mut transcript,
                    input: &input,
                };
                render(f, &mut view);
            })
            .unwrap();
        let plain: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(plain.contains("architect"));
        assert!(plain.contains("claude-opus-5-5"));
        assert!(plain.contains("inspect auth"));
        assert!(plain.contains(&format_usd(usage.cost_micros)));

        // Now type `/` to verify the floating slash-command popup overlays cleanly.
        input.set_text("/".into());
        terminal
            .draw(|f| {
                let mut view = ViewState {
                    workspace_name: "valerie",
                    mode: Mode::Session,
                    sdlc_role: Some(SdlcRole::Architect),
                    model: Some("claude-opus-5-5"),
                    run_id: Some(run_id),
                    memory_label: "shared memory",
                    verbose: false,
                    mouse_captured: true,
                    usage: &usage,
                    activity: &UiActivity::Idle,
                    overlay: &Overlay::None,
                    transcript: &mut transcript,
                    input: &input,
                };
                render(f, &mut view);
            })
            .unwrap();
        let with_popup: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(with_popup.contains("/status"));
        assert!(with_popup.contains("/verbose"));
        assert!(!with_popup.contains("/model"));
    }

    #[test]
    fn renders_trust_modal_and_secret_input_masking() {
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut transcript = Transcript::new();
        let mut input = InputBox::default();
        input.enter_secret_mode();
        input.paste("vlr_super_secret");
        let usage = Usage::default();

        terminal
            .draw(|f| {
                let mut view = ViewState {
                    workspace_name: "repo",
                    mode: Mode::Setup,
                    sdlc_role: None,
                    model: None,
                    run_id: None,
                    memory_label: "setup",
                    verbose: false,
                    mouse_captured: true,
                    usage: &usage,
                    activity: &UiActivity::Idle,
                    overlay: &Overlay::Trust {
                        dir: "/tmp/repo".into(),
                    },
                    transcript: &mut transcript,
                    input: &input,
                };
                render(f, &mut view);
            })
            .unwrap();

        let all: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(all.contains("Trust workspace?"));
        assert!(!all.contains("vlr_super_secret"));
        assert!(all.contains("••••"));
    }
}
