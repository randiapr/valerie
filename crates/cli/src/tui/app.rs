// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Async `ratatui` + `crossterm` event loop for interactive `valerie` sessions.
//!
//! Multiplexes terminal input (`EventStream`), live `AgentEvent` streams from spawned turn tasks,
//! async connect/login/doctor results, animation ticks, and `SIGHUP`/`SIGTERM` shutdown signals.
//! The LLM model is governed exclusively by the dashboard per Core SDLC Role and returned by
//! `POST /api/sessions`.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use valerie_core::{AgentError, AgentSettings, Provider, Rtk, Services, Session};
use valerie_types::{
    AgentEvent, CreateSessionRequest, FinishSessionRequest, RunId, RunStatus, SdlcRole, Usage,
    format_usd,
};

use crate::client::Client;
use crate::complete::{self, CommandId, Mode, ParsedLine};
use crate::doctor::{self, DiagReport};
use crate::editor;
use crate::fs;
use crate::memory::{Memory, project_for};
use crate::osc::{self, TurnPhase};
use crate::outputs::Outputs;
use crate::redact;
use crate::render::Printer;
use crate::setup::{Failure, Setup, Stage};
use crate::trust::TrustStore;
use crate::tui::input::{InputAction, InputBox};
use crate::tui::terminal::TuiTerminal;
use crate::tui::transcript::{Transcript, TranscriptEntry};
use crate::tui::ui::{self, Overlay, UiActivity, ViewState};
use crate::upload::{TuiSink, Uploader};

pub struct Options {
    pub setup: Setup,
    pub max_turns: Option<u32>,
    pub config_dir: Option<PathBuf>,
    pub verbose: bool,
    pub legacy_model_warning: Option<String>,
}

/// Active backend session + local `rig` agent.
struct Live {
    client: Client,
    run_id: RunId,
    model: String,
    sdlc_role: SdlcRole,
    memory: Option<Memory>,
    session: Arc<Session>,
    heartbeat: JoinHandle<()>,
    uploader: Uploader,
    turns: u32,
    usage: Usage,
    last: (RunStatus, Option<String>),
}

enum BgEvent {
    Agent(AgentEvent),
    TurnDone {
        prompt: String,
        status: RunStatus,
        error: Option<String>,
        reply: Option<String>,
    },
    Note(String),
    Doctor(DiagReport),
}

/// Opens a backend session (never sending a client-chosen model) and initializes `Session` with
/// the dashboard-governed model returned by the backend.
async fn open_live(client: Client, max_turns: Option<u32>, dir: &Path) -> anyhow::Result<Live> {
    let opened = client
        .create_session(&CreateSessionRequest {
            model: None,
            workspace: dir.file_name().map(|n| n.to_string_lossy().into_owned()),
            project: Some(project_for(dir)),
        })
        .await
        .context("opening a session on the backend")?;
    let run_id = opened.run_id;
    let model = opened.model;
    let sdlc_role = opened.sdlc_role;
    let memory = opened
        .memory
        .map(|info| Memory::new(client.clone(), run_id, info));

    let mut settings = AgentSettings {
        model: model.clone(),
        provider: Provider::Gateway {
            base_url: client.gateway_url(run_id),
            token: client.token().unwrap_or_default().to_owned(),
        },
        ..AgentSettings::default()
    };
    if let Some(t) = max_turns {
        settings.max_turns = t as usize;
    }

    let built = Session::with_services(
        &settings,
        dir,
        &Rtk::disabled(),
        Services {
            facts: memory.as_ref().map(Memory::facts),
            outputs: Some(Arc::new(Outputs {
                client: client.clone(),
                run_id,
            })),
        },
    );
    match built {
        Ok(session) => {
            let heartbeat = tokio::spawn(heartbeat(client.clone(), run_id));
            let uploader = Uploader::start(client.clone(), run_id);
            Ok(Live {
                client,
                run_id,
                model: model.clone(),
                sdlc_role,
                memory,
                session: Arc::new(session),
                heartbeat,
                uploader,
                turns: 0,
                usage: Usage {
                    model,
                    ..Usage::default()
                },
                last: (RunStatus::Succeeded, None),
            })
        }
        Err(e) => {
            let _ = client
                .finish_session(
                    run_id,
                    &FinishSessionRequest {
                        status: RunStatus::Failed,
                        error: Some(e.to_string()),
                    },
                )
                .await;
            Err(anyhow::Error::new(e).context("starting the agent"))
        }
    }
}

/// Closes a live session cleanly, returning the optional backend response.
async fn close_live(
    mut live: Live,
    status: RunStatus,
    error: Option<String>,
    flush_timeout: Duration,
) -> (
    RunId,
    Usage,
    anyhow::Result<valerie_types::FinishSessionResponse>,
) {
    live.heartbeat.abort();
    if let Some(m) = live.memory.as_mut() {
        m.flush().await;
    }
    live.uploader.flush(flush_timeout).await;
    let finished = live
        .client
        .finish_session(live.run_id, &FinishSessionRequest { status, error })
        .await;
    (live.run_id, live.usage, finished)
}

pub async fn run(opts: Options) -> anyhow::Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("valerie is interactive: run it in a terminal");
    }
    let dir = std::env::current_dir()?
        .canonicalize()
        .context("reading the current folder")?;
    let workspace_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string());

    let shutdown = Shutdown::listen();
    let mut terminal = TuiTerminal::enter()?;
    let mut events = EventStream::new();

    let history_path = opts.config_dir.as_deref().map(|d| d.join("history"));
    let initial_history = history_path
        .as_deref()
        .map(fs::load_history)
        .unwrap_or_default();

    let mut transcript = Transcript::new();
    if let Some(warn) = opts.legacy_model_warning {
        transcript.push_note(warn);
    }
    let mut input = InputBox::new(initial_history);
    let mut setup = opts.setup;
    let max_turns = opts.max_turns;
    let config_dir = opts.config_dir;
    let mut verbose = opts.verbose;

    let trust_path = config_dir.as_deref().map(|d| d.join("trusted.json"));
    let mut trust_store = trust_path.clone().map(TrustStore::load);
    let needs_trust = !trust_store.as_ref().is_some_and(|s| s.is_trusted(&dir));

    let mut overlay = if needs_trust {
        Overlay::Trust {
            dir: dir.display().to_string(),
        }
    } else {
        Overlay::None
    };

    let mut live: Option<Live> = None;
    let mut activity = UiActivity::Idle;
    let mut active_cancel: Option<CancellationToken> = None;
    let mut active_task: Option<JoinHandle<()>> = None;
    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel::<BgEvent>();
    let mut connect_pending = !needs_trust;
    let mut trust_refused = false;
    let mut pending_login_only = false;

    let mut tick = tokio::time::interval(Duration::from_millis(125));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        // Trigger connect/open attempt when requested (outside of Trust modal).
        if connect_pending && overlay == Overlay::None && live.is_none() {
            connect_pending = false;
            let login_only = std::mem::take(&mut pending_login_only);
            activity = UiActivity::Connecting(if login_only {
                "Waiting for browser sign-in".to_owned()
            } else {
                format!("Connecting to {}", setup.backend)
            });
            osc::sync(&TurnPhase::Working, Some(&workspace_name));
            draw_frame(
                &mut terminal,
                &workspace_name,
                live.as_ref(),
                verbose,
                &activity,
                &overlay,
                &mut transcript,
                &input,
            )?;

            let attempt = async {
                let (client, notes) = if login_only {
                    let client = setup.reach().await?;
                    let signed = setup
                        .sign_in_notifying(&client, |url| {
                            let _ = bg_tx.send(BgEvent::Note(format!(
                                "Sign in to valerie in your browser:\n  {url}"
                            )));
                        })
                        .await?;
                    (signed, Vec::new())
                } else {
                    setup
                        .connect_notifying(|url| {
                            let _ = bg_tx.send(BgEvent::Note(format!(
                                "Sign in to valerie in your browser:\n  {url}"
                            )));
                        })
                        .await?
                };
                let opened = open_live(client, max_turns, &dir)
                    .await
                    .map_err(|e| Failure::new(Stage::Open, e))?;
                Ok::<(Live, Vec<String>), Failure>((opened, notes))
            };

            let outcome = run_interruptible_connect(
                attempt,
                &mut events,
                &mut bg_rx,
                &shutdown.token,
                &mut terminal,
                &workspace_name,
                verbose,
                &activity,
                &overlay,
                &mut transcript,
                &input,
            )
            .await?;

            activity = UiActivity::Idle;
            match outcome {
                ConnectOutcome::Shutdown => break,
                ConnectOutcome::Connected(opened, notes) => {
                    let opened = *opened;
                    for n in notes {
                        transcript.push_note(n);
                    }
                    announce_session(&mut transcript, &opened, &dir);
                    live = Some(opened);
                    osc::sync(&TurnPhase::Idle, Some(&workspace_name));
                }
                ConnectOutcome::Failed(failure) => {
                    let (err, hint) = setup.format_failure(&failure);
                    transcript.push_error(err);
                    transcript.push_note(hint);
                    transcript
                        .push_note("Enter tries again · /help lists setup commands · /exit leaves");
                    osc::sync(&TurnPhase::Setup, Some(&workspace_name));
                }
            }
        }

        // Sync OSC terminal status.
        let osc_phase = match &activity {
            UiActivity::Idle => {
                if live.is_some() {
                    TurnPhase::Idle
                } else {
                    TurnPhase::Setup
                }
            }
            UiActivity::Connecting(_) => TurnPhase::Working,
            UiActivity::Working { label, .. } => {
                if label == "thinking" {
                    TurnPhase::Working
                } else {
                    TurnPhase::CallingTool(label.clone())
                }
            }
            UiActivity::Cancelling => TurnPhase::Cancelling,
        };
        osc::sync(&osc_phase, Some(&workspace_name));

        draw_frame(
            &mut terminal,
            &workspace_name,
            live.as_ref(),
            verbose,
            &activity,
            &overlay,
            &mut transcript,
            &input,
        )?;

        tokio::select! {
            () = shutdown.token.cancelled() => {
                if let Some(c) = active_cancel.take() {
                    c.cancel();
                }
                break;
            }
            _ = tick.tick(), if !matches!(activity, UiActivity::Idle) => {
                // Redraws spinner dots and elapsed timer.
            }
            Some(ev) = bg_rx.recv() => {
                match ev {
                    BgEvent::Note(msg) => transcript.push_note(msg),
                    BgEvent::Doctor(report) => {
                        transcript.push(TranscriptEntry::Doctor(report));
                    }
                    BgEvent::Agent(agent_ev) => {
                        if let AgentEvent::Usage(u) = &agent_ev
                            && let Some(l) = live.as_mut()
                        {
                            l.usage.model.clone_from(&u.model);
                            l.usage.input_tokens += u.input_tokens;
                            l.usage.output_tokens += u.output_tokens;
                            l.usage.cache_read_tokens += u.cache_read_tokens;
                            l.usage.cost_micros += u.cost_micros;
                        }
                        match &agent_ev {
                            AgentEvent::ToolCall { name, .. } => {
                                if let UiActivity::Working { label, .. } = &mut activity {
                                    *label = name.clone();
                                }
                            }
                            AgentEvent::ToolResult { .. } => {
                                if let UiActivity::Working { label, .. } = &mut activity {
                                    *label = "thinking".to_owned();
                                }
                            }
                            _ => {}
                        }
                        transcript.apply_event(&agent_ev);
                    }
                    BgEvent::TurnDone { prompt, status, error, reply } => {
                        active_cancel = None;
                        active_task = None;
                        activity = UiActivity::Idle;
                        if let Some(l) = live.as_mut() {
                            l.turns += 1;
                            l.last = (status, error.clone());
                            match status {
                                RunStatus::Cancelled => {
                                    transcript.push_note("(cancelled)");
                                    l.uploader.send(AgentEvent::Error {
                                        message: "turn cancelled (Ctrl-C)".to_owned(),
                                    });
                                }
                                RunStatus::Failed => {
                                    let msg = redact::scrub_secrets(&format!(
                                        "turn failed: {}",
                                        error.as_deref().unwrap_or("unknown error")
                                    ));
                                    transcript.push_error(&msg);
                                    l.uploader.send(AgentEvent::Error { message: msg });
                                }
                                _ => {}
                            }
                            if let Some(m) = l.memory.as_mut() {
                                m.store_turn(&prompt, reply);
                            }
                        }
                    }
                }
            }
            maybe_term_ev = events.next() => {
                let Some(Ok(term_ev)) = maybe_term_ev else {
                    if let Some(l) = live.as_mut() {
                        l.last = (RunStatus::Cancelled, Some("terminal stream ended".into()));
                    }
                    break;
                };
                match term_ev {
                    Event::Resize(_, _) => {}
                    Event::Mouse(m) => match m.kind {
                        MouseEventKind::ScrollUp => transcript.scroll_up(3),
                        MouseEventKind::ScrollDown => transcript.scroll_down(3),
                        _ => {}
                    },
                    Event::Paste(text) => {
                        if overlay == Overlay::None && matches!(activity, UiActivity::Idle) {
                            input.paste(&text);
                        }
                    }
                    Event::Key(key) if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat => {
                        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                        let alt = key.modifiers.contains(KeyModifiers::ALT);

                        // Alt-M toggles mouse capture for native selection anywhere.
                        if alt && matches!(key.code, KeyCode::Char('m') | KeyCode::Char('M')) {
                            let on = terminal.toggle_mouse_capture();
                            transcript.push_note(if on {
                                "mouse capture: on (scroll wheel enabled; Hold Shift to drag-select)"
                            } else {
                                "mouse capture: off (native terminal drag-select enabled)"
                            });
                            continue;
                        }

                        // Transcript scrolling works even while the agent is working!
                        match key.code {
                            KeyCode::PageUp => {
                                transcript.scroll_up(10);
                                continue;
                            }
                            KeyCode::PageDown => {
                                transcript.scroll_down(10);
                                continue;
                            }
                            KeyCode::End if ctrl || !matches!(activity, UiActivity::Idle) => {
                                transcript.pin_bottom();
                                continue;
                            }
                            _ => {}
                        }

                        // Handle modal overlays first.
                        match &overlay {
                            Overlay::Trust { .. } => {
                                match key.code {
                                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                                        if let (Some(store), Some(path)) = (trust_store.as_mut(), trust_path.as_ref()) {
                                            if let Err(e) = store.trust(&dir) {
                                                transcript.push_note(format!(
                                                    "warning: couldn't save {} ({e}); valerie will ask again next time.",
                                                    path.display()
                                                ));
                                            }
                                        } else {
                                            transcript.push_note(
                                                "(set HOME or XDG_CONFIG_HOME so valerie can remember this; it will ask again next time)",
                                            );
                                        }
                                        overlay = Overlay::None;
                                        connect_pending = true;
                                    }
                                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                                        trust_refused = true;
                                        break;
                                    }
                                    KeyCode::Char('c') if ctrl => {
                                        trust_refused = true;
                                        break;
                                    }
                                    _ => {}
                                }
                                continue;
                            }
                            Overlay::ConfirmClear => {
                                match key.code {
                                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                                        overlay = Overlay::None;
                                        if let Some(old) = live.take() {
                                            let (old_id, _, _) = close_live(
                                                old,
                                                RunStatus::Succeeded,
                                                None,
                                                Duration::from_secs(5),
                                            )
                                            .await;
                                            transcript.clear_with_banner();
                                            transcript.push_note(format!(
                                                "finished previous session {old_id}; opening a fresh session…"
                                            ));
                                            connect_pending = true;
                                        }
                                    }
                                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                                        overlay = Overlay::None;
                                        transcript.push_note("kept current session.");
                                    }
                                    KeyCode::Char('c') if ctrl => {
                                        overlay = Overlay::None;
                                    }
                                    _ => {}
                                }
                                continue;
                            }
                            Overlay::None => {}
                        }

                        // Ctrl-C while working cancels the active turn; while idle clears input.
                        if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
                            if let Some(cancel) = active_cancel.as_ref() {
                                cancel.cancel();
                                activity = UiActivity::Cancelling;
                            } else if input.input_mode() == crate::tui::input::InputMode::Secret {
                                input.exit_secret_mode();
                                transcript.push_note("token entry cancelled.");
                            } else if !input.text().is_empty() {
                                input.clear();
                            } else {
                                transcript.push_note("use /exit or Ctrl-D to quit.");
                            }
                            continue;
                        }

                        if !matches!(activity, UiActivity::Idle) {
                            continue;
                        }

                        let prompt_mode = if live.is_some() {
                            Mode::Session
                        } else {
                            Mode::Setup
                        };

                        match input.handle_key(key, prompt_mode) {
                            InputAction::None => {}
                            InputAction::Eof => break,
                            InputAction::CancelSecret => {
                                transcript.push_note("token entry cancelled.");
                            }
                            InputAction::SubmitSecret(secret) => {
                                let trimmed = secret.trim();
                                if trimmed.is_empty() {
                                    transcript.push_note("empty token ignored.");
                                } else {
                                    setup.set_session_token(trimmed.to_owned());
                                    transcript.push_note(
                                        "token set for this session (not saved to disk or history); connecting…",
                                    );
                                    connect_pending = true;
                                }
                            }
                            InputAction::OpenEditor => {
                                let seed = input.text().to_owned();
                                match terminal.suspend_for_editor(|| editor::compose_prompt(&seed))? {
                                    Ok(Some(composed)) => {
                                        input.set_text(composed);
                                        transcript.push_note(
                                            "loaded prompt from editor (press Enter to send).",
                                        );
                                    }
                                    Ok(None) => {
                                        transcript.push_note("editor buffer was empty.");
                                    }
                                    Err(e) => {
                                        transcript.push_error(format!("{e:#}"));
                                    }
                                }
                            }
                            InputAction::Submit(line) => {
                                if prompt_mode == Mode::Setup {
                                    match complete::parse_line(Mode::Setup, &line) {
                                        ParsedLine::Empty
                                        | ParsedLine::Command {
                                            id: CommandId::Retry,
                                            ..
                                        } => {
                                            connect_pending = true;
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Exit,
                                            ..
                                        } => break,
                                        ParsedLine::Command {
                                            id: CommandId::Help,
                                            ..
                                        } => transcript.push_note(complete::format_help(Mode::Setup)),
                                        ParsedLine::Command {
                                            id: CommandId::Status,
                                            ..
                                        } => {
                                            for l in setup.status_lines() {
                                                transcript.push_note(l);
                                            }
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Backend,
                                            arg: None,
                                        } => {
                                            transcript.push_note(format!("backend: {}", setup.backend));
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Backend,
                                            arg: Some(url),
                                        } => match setup.set_backend(&url) {
                                            Ok(note) => {
                                                transcript.push_note(note);
                                                connect_pending = true;
                                            }
                                            Err(e) => transcript.push_error(e),
                                        },
                                        ParsedLine::Command {
                                            id: CommandId::Token,
                                            arg: None,
                                        } => {
                                            input.enter_secret_mode();
                                            transcript.push_note(
                                                "enter backend token below (masked; Esc cancels):",
                                            );
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Token,
                                            arg: Some(val),
                                        } => {
                                            setup.set_session_token(val);
                                            transcript.push_note(
                                                "token set for this session (not saved; tip: `/token` without an arg masks input).",
                                            );
                                            connect_pending = true;
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Login,
                                            ..
                                        } => {
                                            if let Some(from) = setup.clear_explicit_token() {
                                                transcript.push_note(format!(
                                                    "no longer using the token from {from}"
                                                ));
                                            }
                                            pending_login_only = true;
                                            connect_pending = true;
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Doctor,
                                            ..
                                        } => match setup.client_for_doctor() {
                                            Ok(client) => {
                                                let tx = bg_tx.clone();
                                                let cfg_dir = config_dir.clone();
                                                let cwd = dir.clone();
                                                transcript.push_note("running diagnostics…");
                                                tokio::spawn(async move {
                                                    let rep = doctor::run(
                                                        &client,
                                                        cfg_dir.as_deref(),
                                                        Some(cwd.as_path()),
                                                        false,
                                                    )
                                                    .await;
                                                    let _ = tx.send(BgEvent::Doctor(rep));
                                                });
                                            }
                                            Err(e) => transcript.push_error(format!("{e:#}")),
                                        },
                                        ParsedLine::Command { .. } => {}
                                        ParsedLine::Prompt(_) => transcript.push_note(
                                            "valerie isn't connected yet, so that wasn't sent. Fix the connection first (/help lists setup commands).",
                                        ),
                                        ParsedLine::Unknown(cmd) => transcript.push_note(format!(
                                            "unknown command {cmd}; /help lists setup commands"
                                        )),
                                    }
                                } else {
                                    // Mode::Session
                                    match complete::parse_line(Mode::Session, &line) {
                                        ParsedLine::Empty => {}
                                        ParsedLine::Command {
                                            id: CommandId::Exit,
                                            ..
                                        } => break,
                                        ParsedLine::Command {
                                            id: CommandId::Help,
                                            ..
                                        } => transcript.push_note(complete::format_help(Mode::Session)),
                                        ParsedLine::Command {
                                            id: CommandId::Verbose,
                                            ..
                                        } => {
                                            verbose = !verbose;
                                            transcript.push_note(format!(
                                                "verbose output: {}",
                                                if verbose { "on" } else { "off" }
                                            ));
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Mouse,
                                            ..
                                        } => {
                                            let on = terminal.toggle_mouse_capture();
                                            transcript.push_note(format!(
                                                "mouse capture: {}",
                                                if on { "on" } else { "off (native drag-select)" }
                                            ));
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Status,
                                            ..
                                        } => {
                                            if let Some(l) = live.as_ref() {
                                                let mem = memory_summary(l.memory.as_ref());
                                                transcript.push_note(format!(
                                                    "session   {}\nbackend   {}\nsdlc role {}\nmodel     {} (dashboard-governed)\nworkspace {}\nmemory    {mem}\nturns     {}\nusage     {} in ({} cached) / {} out · {}\nverbose   {} · mouse capture {}",
                                                    l.run_id,
                                                    l.client.base(),
                                                    l.sdlc_role,
                                                    l.model,
                                                    dir.display(),
                                                    l.turns,
                                                    l.usage.input_tokens,
                                                    l.usage.cache_read_tokens,
                                                    l.usage.output_tokens,
                                                    format_usd(l.usage.cost_micros),
                                                    if verbose { "on" } else { "off" },
                                                    if terminal.mouse_captured() { "on" } else { "off" },
                                                ));
                                            }
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Clear,
                                            ..
                                        } => {
                                            if live.as_ref().is_some_and(|l| l.turns > 0) {
                                                overlay = Overlay::ConfirmClear;
                                            } else if let Some(old) = live.take() {
                                                let (old_id, _, _) = close_live(
                                                    old,
                                                    RunStatus::Succeeded,
                                                    None,
                                                    Duration::from_secs(5),
                                                )
                                                .await;
                                                transcript.clear_with_banner();
                                                transcript.push_note(format!(
                                                    "finished session {old_id}; opening a fresh session…"
                                                ));
                                                connect_pending = true;
                                            }
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Doctor,
                                            ..
                                        } => {
                                            if let Some(l) = live.as_ref() {
                                                let client = l.client.clone();
                                                let tx = bg_tx.clone();
                                                let cfg_dir = config_dir.clone();
                                                let cwd = dir.clone();
                                                transcript.push_note("running diagnostics…");
                                                tokio::spawn(async move {
                                                    let rep = doctor::run(
                                                        &client,
                                                        cfg_dir.as_deref(),
                                                        Some(cwd.as_path()),
                                                        false,
                                                    )
                                                    .await;
                                                    let _ = tx.send(BgEvent::Doctor(rep));
                                                });
                                            }
                                        }
                                        ParsedLine::Command {
                                            id: CommandId::Edit,
                                            ..
                                        } => {
                                            match terminal.suspend_for_editor(|| editor::compose_prompt(""))? {
                                                Ok(Some(composed)) => {
                                                    input.set_text(composed);
                                                    transcript.push_note(
                                                        "loaded prompt from editor (press Enter to send).",
                                                    );
                                                }
                                                Ok(None) => transcript.push_note("editor buffer was empty."),
                                                Err(e) => transcript.push_error(format!("{e:#}")),
                                            }
                                        }
                                        ParsedLine::Command { .. } => {}
                                        ParsedLine::Unknown(cmd) => {
                                            transcript.push_note(format!(
                                                "unknown command {cmd}; /help lists them"
                                            ));
                                        }
                                        ParsedLine::Prompt(prompt) => {
                                            input.push_history(&prompt);
                                            transcript.push(TranscriptEntry::UserMessage(prompt.clone()));
                                            transcript.pin_bottom();

                                            if let Some(l) = live.as_ref() {
                                                let sent = match &l.memory {
                                                    Some(m) => {
                                                        let (with_mem, n, warn) = m.recall(&prompt).await;
                                                        if let Some(w) = warn {
                                                            transcript.push_note(w);
                                                        }
                                                        if n > 0 {
                                                            transcript.push_note(format!(
                                                                "· {n} note{} from earlier sessions",
                                                                if n == 1 { "" } else { "s" }
                                                            ));
                                                        }
                                                        with_mem
                                                    }
                                                    None => prompt.clone(),
                                                };
                                                l.uploader.send(AgentEvent::UserMessage {
                                                    text: prompt.clone(),
                                                });
                                                let cancel = shutdown.token.child_token();
                                                let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
                                                let sink = TuiSink {
                                                    tx: ev_tx,
                                                    uploader: l.uploader.sender(),
                                                };
                                                let fwd_tx = bg_tx.clone();
                                                tokio::spawn(async move {
                                                    while let Some(e) = ev_rx.recv().await {
                                                        if fwd_tx.send(BgEvent::Agent(e)).is_err() {
                                                            break;
                                                        }
                                                    }
                                                });
                                                let session = l.session.clone();
                                                let done_tx = bg_tx.clone();
                                                let turn_cancel = cancel.clone();
                                                let handle = tokio::spawn(async move {
                                                    let res = session.turn(&sent, &sink, turn_cancel).await;
                                                    let (status, error, reply) = match res {
                                                        Ok(out) => (RunStatus::Succeeded, None, Some(out.final_text)),
                                                        Err(AgentError::Cancelled) => (RunStatus::Cancelled, None, None),
                                                        Err(e) => (RunStatus::Failed, Some(e.to_string()), None),
                                                    };
                                                    let _ = done_tx.send(BgEvent::TurnDone {
                                                        prompt,
                                                        status,
                                                        error,
                                                        reply,
                                                    });
                                                });
                                                active_cancel = Some(cancel);
                                                active_task = Some(handle);
                                                activity = UiActivity::Working {
                                                    label: "thinking".to_owned(),
                                                    started_at: Instant::now(),
                                                };
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Event::Key(_) | Event::FocusGained | Event::FocusLost => {}
                }
            }
        }
    }

    if let Some(cancel) = active_cancel.take() {
        cancel.cancel();
    }
    if let Some(task) = active_task.take() {
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    if let Some(signal) = shutdown.signal() {
        if let Some(l) = live.take() {
            let error = Some(format!("terminal closed ({})", signal_name(signal)));
            let _ = close_live(l, RunStatus::Cancelled, error, Duration::from_secs(2)).await;
        }
        drop(terminal);
        std::process::exit(128 + signal);
    }

    if let Some(path) = history_path.as_deref() {
        let _ = fs::save_history(path, input.history());
    }

    if trust_refused {
        drop(terminal);
        println!("Not trusted; nothing was read. Run valerie again to change your answer.");
        return Ok(());
    }

    let Some(l) = live.take() else {
        drop(terminal);
        println!("No session was started.");
        return Ok(());
    };

    let (status, error) = l.last.clone();
    let (run_id, usage, finished) = close_live(l, status, error, Duration::from_secs(10)).await;
    drop(terminal);

    let printer = Printer::new(verbose);
    printer.note(&format!(
        "session {run_id} ended · `valerie runs show {run_id}` replays it"
    ));
    printer.print_usage(&usage);
    match finished {
        Ok(f) => {
            if let Some(s) = f.rtk {
                println!(
                    "compression saved ~{} of ~{} tokens on {} calls",
                    s.saved_tokens, s.input_tokens, s.commands
                );
            }
        }
        Err(e) => eprintln!("warning: closing the session failed: {e:#}"),
    }
    Ok(())
}

enum ConnectOutcome {
    Connected(Box<Live>, Vec<String>),
    Failed(Failure),
    Shutdown,
}

#[allow(clippy::too_many_arguments)]
async fn run_interruptible_connect(
    attempt: impl Future<Output = Result<(Live, Vec<String>), Failure>>,
    events: &mut EventStream,
    bg_rx: &mut mpsc::UnboundedReceiver<BgEvent>,
    shutdown: &CancellationToken,
    terminal: &mut TuiTerminal,
    workspace_name: &str,
    verbose: bool,
    activity: &UiActivity,
    overlay: &Overlay,
    transcript: &mut Transcript,
    input: &InputBox,
) -> anyhow::Result<ConnectOutcome> {
    tokio::pin!(attempt);
    loop {
        tokio::select! {
            res = &mut attempt => {
                return Ok(match res {
                    Ok((live, notes)) => ConnectOutcome::Connected(Box::new(live), notes),
                    Err(f) => ConnectOutcome::Failed(f),
                });
            }
            () = shutdown.cancelled() => return Ok(ConnectOutcome::Shutdown),
            Some(BgEvent::Note(note)) = bg_rx.recv() => {
                transcript.push_note(note);
                draw_frame(terminal, workspace_name, None, verbose, activity, overlay, transcript, input)?;
            }
            maybe_ev = events.next() => {
                match maybe_ev {
                    Some(Ok(Event::Key(k)))
                        if (k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat)
                            && k.modifiers.contains(KeyModifiers::CONTROL)
                            && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('C')) =>
                    {
                        return Ok(ConnectOutcome::Failed(Failure::new(
                            Stage::Cancelled,
                            anyhow::anyhow!("cancelled (Ctrl-C)"),
                        )));
                    }
                    Some(Ok(Event::Resize(_, _))) => {
                        draw_frame(terminal, workspace_name, None, verbose, activity, overlay, transcript, input)?;
                    }
                    None => return Ok(ConnectOutcome::Shutdown),
                    _ => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_frame(
    terminal: &mut TuiTerminal,
    workspace_name: &str,
    live: Option<&Live>,
    verbose: bool,
    activity: &UiActivity,
    overlay: &Overlay,
    transcript: &mut Transcript,
    input: &InputBox,
) -> anyhow::Result<()> {
    let mode = if live.is_some() {
        Mode::Session
    } else {
        Mode::Setup
    };
    let memory_label = match live {
        None => "setup",
        Some(l) => match &l.memory {
            Some(m) if m.info.shared => "shared memory",
            Some(_) => "private memory",
            None => "memory off",
        },
    };
    let empty_usage = Usage::default();
    let mouse_captured = terminal.mouse_captured();
    terminal.terminal_mut().draw(|frame| {
        let mut view = ViewState {
            workspace_name,
            mode,
            sdlc_role: live.map(|l| l.sdlc_role),
            model: live.map(|l| l.model.as_str()),
            run_id: live.map(|l| l.run_id),
            memory_label,
            verbose,
            mouse_captured,
            usage: live.map_or(&empty_usage, |l| &l.usage),
            activity,
            overlay,
            transcript,
            input,
        };
        ui::render(frame, &mut view);
    })?;
    Ok(())
}

fn announce_session(transcript: &mut Transcript, live: &Live, dir: &Path) {
    transcript.push_heading(format!(
        "valerie · {} · {} · {}",
        live.sdlc_role,
        live.model,
        dir.display()
    ));
    transcript.push_note(format!(
        "session {} on {} · /help for commands, /exit to quit",
        live.run_id,
        live.client.base()
    ));
    transcript.push_note(memory_summary(live.memory.as_ref()));
}

fn memory_summary(memory: Option<&Memory>) -> String {
    match memory {
        Some(m) if m.info.shared => format!(
            "memory: {} · shared with everyone who works on it here",
            m.info.project
        ),
        Some(_) => {
            "memory: this folder (not a git checkout with an origin) · private to you".to_owned()
        }
        None => "memory: off on this backend".to_owned(),
    }
}

fn heartbeat_interval() -> Duration {
    let secs = std::env::var("VALERIE_HEARTBEAT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|s| *s > 0)
        .unwrap_or(60);
    Duration::from_secs(secs)
}

async fn heartbeat(client: Client, run_id: RunId) {
    let mut tick = tokio::time::interval(heartbeat_interval());
    tick.tick().await;
    let mut warned = false;
    loop {
        tick.tick().await;
        if let Err(e) = client.heartbeat(run_id).await
            && !warned
        {
            warned = true;
            tracing::warn!(
                "session heartbeat failed: {}",
                redact::scrub_secrets(&format!("{e:#}"))
            );
        }
    }
}

struct Shutdown {
    token: CancellationToken,
    signal: Arc<AtomicI32>,
}

impl Shutdown {
    fn listen() -> Self {
        let token = CancellationToken::new();
        let signal = Arc::new(AtomicI32::new(0));
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal as unix_signal};
            let (t, s) = (token.clone(), signal.clone());
            if let (Ok(mut hup), Ok(mut term)) = (
                unix_signal(SignalKind::hangup()),
                unix_signal(SignalKind::terminate()),
            ) {
                tokio::spawn(async move {
                    let n = tokio::select! {
                        _ = hup.recv() => libc::SIGHUP,
                        _ = term.recv() => libc::SIGTERM,
                    };
                    s.store(n, Ordering::SeqCst);
                    t.cancel();
                });
            }
        }
        Self { token, signal }
    }

    fn signal(&self) -> Option<i32> {
        Some(self.signal.load(Ordering::SeqCst)).filter(|n| *n != 0)
    }
}

fn signal_name(n: i32) -> &'static str {
    #[cfg(unix)]
    {
        match n {
            libc::SIGHUP => "SIGHUP",
            libc::SIGTERM => "SIGTERM",
            _ => "signal",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = n;
        "signal"
    }
}
