// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! `valerie` with no subcommand: an interactive session in the current folder.
//!
//! 1. The folder must be trusted (asked once, remembered in `trusted.json`).
//! 2. A session is opened on the backend; it is the run the dashboard and usage show. When
//!    reaching the backend, signing in or opening the session fails, valerie doesn't exit: it
//!    asks at the setup prompt (see [`crate::setup`]) and tries again.
//! 3. Each line is one agent turn. The loop runs here, with tools on this folder; model
//!    calls go through the backend's gateway, which holds the provider key and shortens long
//!    tool output (the `retrieve` tool gets it back). History is kept across turns.
//! 4. Ctrl-C cancels the running turn; Ctrl-D, `/exit` or `/quit` ends the session.
//! 5. A heartbeat tells the backend the session is alive; without it the backend closes the
//!    session as abandoned. Closing the terminal (SIGHUP) or SIGTERM cancels the running turn,
//!    finishes the session and restores the terminal before exiting.
//! 6. With project memory (see [`crate::memory`]), notes from earlier sessions are recalled
//!    before each turn and each turn is stored after it.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use rustyline::error::ReadlineError;
use tokio_util::sync::CancellationToken;
use valerie_core::{AgentError, AgentSettings, EventSink, Provider, Rtk, Services, Session};
use valerie_types::{AgentEvent, CreateSessionRequest, FinishSessionRequest, RunId, RunStatus};

use crate::client::Client;
use crate::complete::{self, LineEditor, MenuHandle, Mode};
use crate::memory::{Memory, project_for};
use crate::outputs::Outputs;
use crate::render::{Printer, say};
use crate::screen::Screen;
use crate::setup::{self, Failure, Setup, Stage};
use crate::trust::TrustStore;
use crate::upload::{Tee, Uploader};

const HELP: &str = "\
Type a request in plain English and press Enter. The agent works in this folder.
  /help         this help
  /exit, /quit  end the session (Ctrl-D works too)
  Ctrl-C        cancel the running request";

#[derive(Debug, PartialEq, Eq)]
pub enum Input {
    Empty,
    Exit,
    Help,
    Unknown(String),
    Prompt(String),
}

/// What a line typed at the prompt means.
pub fn parse_line(line: &str) -> Input {
    let line = line.trim();
    match line {
        "" => Input::Empty,
        "/exit" | "/quit" => Input::Exit,
        "/help" | "/?" => Input::Help,
        cmd if cmd.starts_with('/') && !cmd.contains(char::is_whitespace) => {
            Input::Unknown(cmd.to_owned())
        }
        prompt => Input::Prompt(prompt.to_owned()),
    }
}

pub struct Options {
    pub setup: Setup,
    pub max_turns: Option<u32>,
    /// `None` without HOME/XDG_CONFIG_HOME: nothing is remembered (trust, sign-in, history).
    pub config_dir: Option<PathBuf>,
    pub verbose: bool,
}

/// A session open on the backend, with its agent.
struct Live {
    client: Client,
    run_id: RunId,
    memory: Option<Memory>,
    session: Session,
}

/// Opens the backend session and builds its agent. If the agent can't be built, the backend
/// session is closed as failed rather than left for the reaper.
async fn open(
    client: Client,
    model: &str,
    max_turns: Option<u32>,
    dir: &Path,
) -> anyhow::Result<Live> {
    let opened = client
        .create_session(&CreateSessionRequest {
            model: model.to_owned(),
            workspace: dir.file_name().map(|n| n.to_string_lossy().into_owned()),
            project: Some(project_for(dir)),
        })
        .await
        .context("opening a session on the backend")?;
    let run_id = opened.run_id;
    let memory = opened
        .memory
        .map(|info| Memory::new(client.clone(), run_id, info));
    let mut settings = AgentSettings {
        model: model.to_owned(),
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
        Ok(session) => Ok(Live {
            client,
            run_id,
            memory,
            session,
        }),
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

/// Runs on `screen` (see [`crate::screen`]) and switches back before printing what should stay
/// in the shell: the trust refusal, or the session's totals.
pub async fn run(opts: Options, mut screen: Screen) -> anyhow::Result<()> {
    let Options {
        mut setup,
        max_turns,
        config_dir,
        verbose,
    } = opts;
    if !std::io::stdin().is_terminal() {
        bail!("valerie is interactive: run it in a terminal");
    }
    let dir = std::env::current_dir()?
        .canonicalize()
        .context("reading the current folder")?;
    if !confirm_trust(&dir, config_dir.as_deref())? {
        drop(screen);
        println!("Not trusted; nothing was read. Run valerie again to change your answer.");
        return Ok(());
    }

    let printer = Printer::new(verbose);
    let shutdown = Shutdown::listen();
    let tty = Tty::save();
    // From here Ctrl-C cancels what is running (a try to connect, a turn) instead of exiting.
    screen.hand_off_signals();
    let mut lines = Lines::open(config_dir.as_deref().map(|d| d.join("history")))?;

    // Until a session is open, every failure goes to the setup prompt, never out of valerie.
    let live = loop {
        let attempt = async {
            let client = setup.connect().await?;
            open(client, &setup.model, max_turns, &dir)
                .await
                .map_err(|e| Failure::new(Stage::Open, e))
        };
        let failure = match setup::interruptible(attempt, &shutdown.token).await {
            Some(Ok(live)) => break Some(live),
            Some(Err(failure)) => failure,
            None => break None,
        };
        if !setup
            .prompt(&failure, &mut lines, &printer, &shutdown.token)
            .await?
        {
            break None;
        }
    };
    let Some(Live {
        client,
        run_id,
        mut memory,
        session,
    }) = live
    else {
        if let Some(signal) = shutdown.signal() {
            tty.restore();
            drop(screen);
            std::process::exit(128 + signal);
        }
        drop(screen);
        println!("No session was started.");
        return Ok(());
    };
    let client = &client;

    printer.heading(&format!("valerie · {} · {}", setup.model, dir.display()));
    println!(
        "session {run_id} on {} · /help for commands, /exit to quit",
        client.base()
    );
    printer.note(&match &memory {
        Some(m) if m.info.shared => format!(
            "memory: {} · shared with everyone who works on it here",
            m.info.project
        ),
        Some(_) => {
            "memory: this folder (not a git checkout with an origin) · private to you".to_owned()
        }
        None => "memory: off on this backend".to_owned(),
    });
    say("");

    let heartbeat = tokio::spawn(heartbeat(client.clone(), run_id));
    let uploader = Uploader::start(client.clone(), run_id);
    let sink = Tee {
        printer: &printer,
        uploader: &uploader,
    };

    let mut last = (RunStatus::Succeeded, None);
    loop {
        let line = match lines.read("> ", Mode::Session, &shutdown.token).await? {
            Read::Line(line) => line,
            // Ctrl-C at the prompt: nothing is running, so just offer a fresh line.
            Read::Interrupted => continue,
            // Ctrl-D, or a signal (the process exits below).
            Read::Eof | Read::Shutdown => break,
            // The terminal went away (or broke): end the session rather than leave it open.
            Read::Broken(e) => {
                last = (RunStatus::Cancelled, Some(format!("terminal error: {e}")));
                break;
            }
        };
        match parse_line(&line) {
            Input::Empty => continue,
            Input::Exit => break,
            Input::Help => say(HELP),
            Input::Unknown(cmd) => say(format!("unknown command {cmd}; /help lists them")),
            Input::Prompt(prompt) => {
                lines.remember(&prompt);
                let sent = match &memory {
                    Some(m) => m.recall(&prompt, &printer).await,
                    None => prompt.clone(),
                };
                // What the user typed, without the recalled notes.
                uploader.send(AgentEvent::UserMessage {
                    text: prompt.clone(),
                });
                let reply;
                (last, reply) = turn(&session, &sent, &sink, &shutdown.token).await;
                if shutdown.token.is_cancelled() {
                    break;
                }
                // Printed here already; the timeline gets it too.
                if let Some(message) = turn_note(&last) {
                    uploader.send(AgentEvent::Error { message });
                }
                if let Some(m) = memory.as_mut() {
                    m.store_turn(&prompt, reply);
                }
            }
        }
    }
    heartbeat.abort();

    if let Some(signal) = shutdown.signal() {
        // Close the session quietly (the terminal may be gone), put the terminal back the way
        // it was if it is still there, and exit without waiting for a blocked readline.
        let error = Some(format!("terminal closed ({})", signal_name(signal)));
        uploader.flush(Duration::from_secs(2)).await;
        let _ = client
            .finish_session(
                run_id,
                &FinishSessionRequest {
                    status: RunStatus::Cancelled,
                    error,
                },
            )
            .await;
        tty.restore();
        drop(screen);
        std::process::exit(128 + signal);
    }
    lines.save();

    if let Some(m) = memory.as_mut() {
        m.flush().await;
    }
    // Everything the session did reaches the backend before its final status.
    uploader.flush(Duration::from_secs(10)).await;
    let (status, error) = last;
    let finished = client
        .finish_session(run_id, &FinishSessionRequest { status, error })
        .await;
    // The conversation goes with valerie's screen; the summary stays in the shell.
    drop(screen);
    printer.note(&format!(
        "session {run_id} ended · `valerie runs show {run_id}` replays it"
    ));
    printer.print_totals();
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

/// How often the CLI tells the backend it is still there. The backend closes sessions unheard
/// from for its idle timeout (600 s by default). `VALERIE_HEARTBEAT_SECS` overrides it.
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
    tick.tick().await; // the session was just opened
    let mut warned = false;
    loop {
        tick.tick().await;
        if let Err(e) = client.heartbeat(run_id).await
            && !warned
        {
            warned = true;
            let _ = writeln!(
                std::io::stderr(),
                "\nwarning: session heartbeat failed: {e:#}"
            );
        }
    }
}

/// SIGHUP (the terminal closed) and SIGTERM: cancel what is running and end the session.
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

/// The terminal's settings before the line editor touched them, to put back if the session
/// ends while the editor has it in raw mode.
struct Tty {
    #[cfg(unix)]
    saved: Option<libc::termios>,
}

impl Tty {
    fn save() -> Self {
        #[cfg(unix)]
        {
            // SAFETY: tcgetattr only writes the struct it is given.
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            let ok = unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut t) } == 0;
            Self {
                saved: ok.then_some(t),
            }
        }
        #[cfg(not(unix))]
        Self {}
    }

    fn restore(&self) {
        #[cfg(unix)]
        if let Some(t) = &self.saved {
            // SAFETY: restores settings read from the same descriptor.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, t) };
            // The editor turns bracketed paste on while it reads; turn it off again.
            let _ = std::io::stdout().write_all(b"\x1b[?2004l");
            let _ = std::io::stdout().flush();
        }
    }
}

/// What reading a line at a prompt came to.
pub enum Read {
    Line(String),
    /// Ctrl-C at the prompt.
    Interrupted,
    /// Ctrl-D.
    Eof,
    /// The terminal went away or broke.
    Broken(String),
    /// SIGHUP/SIGTERM. The editor stays with the blocked readline, so nothing reads again.
    Shutdown,
}

/// The line editor behind the setup prompt and the session prompt. Lines are read on a
/// blocking thread so a SIGHUP/SIGTERM isn't stuck behind a readline.
pub struct Lines {
    /// `None` while a readline abandoned on shutdown still holds it.
    editor: Option<LineEditor>,
    menu: MenuHandle,
    history: Option<PathBuf>,
}

impl Lines {
    fn open(history: Option<PathBuf>) -> anyhow::Result<Self> {
        let (mut editor, menu) = complete::editor()?;
        if let Some(h) = &history {
            let _ = editor.load_history(h);
        }
        Ok(Self {
            editor: Some(editor),
            menu,
            history,
        })
    }

    pub async fn read(
        &mut self,
        prompt: &'static str,
        mode: Mode,
        shutdown: &CancellationToken,
    ) -> anyhow::Result<Read> {
        let Some(mut ed) = self.editor.take() else {
            return Ok(Read::Shutdown);
        };
        self.menu.reset(mode);
        let read = tokio::task::spawn_blocking(move || {
            let line = ed.readline(prompt);
            (ed, line)
        });
        let line = tokio::select! {
            joined = read => {
                let (ed, line) = joined?;
                self.editor = Some(ed);
                line
            }
            () = shutdown.cancelled() => return Ok(Read::Shutdown),
        };
        Ok(match line {
            Ok(line) => Read::Line(line),
            Err(ReadlineError::Interrupted) => Read::Interrupted,
            Err(ReadlineError::Eof) => Read::Eof,
            Err(e) => Read::Broken(e.to_string()),
        })
    }

    /// Adds a request to the history (setup commands, which may hold a token, never are).
    fn remember(&mut self, line: &str) {
        if let Some(e) = self.editor.as_mut() {
            let _ = e.add_history_entry(line);
        }
    }

    fn save(&mut self) {
        if let (Some(e), Some(h)) = (self.editor.as_mut(), &self.history) {
            let _ = e.save_history(h);
        }
    }
}

/// One turn; Ctrl-C while it runs cancels it, and so does a shutdown signal. Returns the status
/// the session would end with if this were the last turn, and the reply if it finished.
async fn turn(
    session: &Session,
    prompt: &str,
    sink: &dyn EventSink,
    shutdown: &CancellationToken,
) -> ((RunStatus, Option<String>), Option<String>) {
    let cancel = shutdown.child_token();
    let on_ctrl_c = cancel.clone();
    let watcher = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });
    let result = session.turn(prompt, sink, cancel).await;
    watcher.abort();
    if shutdown.is_cancelled() {
        return ((RunStatus::Cancelled, None), None);
    }
    say("");
    match result {
        Ok(out) => ((RunStatus::Succeeded, None), Some(out.final_text)),
        Err(AgentError::Cancelled) => {
            say("(cancelled)\n");
            ((RunStatus::Cancelled, None), None)
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "error: {e}\n");
            ((RunStatus::Failed, Some(e.to_string())), None)
        }
    }
}

/// What the timeline should say about a turn that didn't finish.
fn turn_note((status, error): &(RunStatus, Option<String>)) -> Option<String> {
    match status {
        RunStatus::Cancelled => Some("turn cancelled (Ctrl-C)".to_owned()),
        RunStatus::Failed => Some(format!(
            "turn failed: {}",
            error.as_deref().unwrap_or("unknown error")
        )),
        _ => None,
    }
}

/// Asks once per folder; a yes is remembered for it and everything under it. A yes that can't
/// be saved still holds for this session.
fn confirm_trust(dir: &Path, config_dir: Option<&Path>) -> anyhow::Result<bool> {
    let path = config_dir.map(|d| d.join("trusted.json"));
    let mut store = path.clone().map(TrustStore::load);
    if store.as_ref().is_some_and(|s| s.is_trusted(dir)) {
        return Ok(true);
    }
    println!("Do you trust the files in {}?", dir.display());
    println!("valerie will be able to read and edit them and run commands there.");
    println!(
        "Your conversations here go into long-term memory on the backend: for a git project it \
         is shared with everyone who works on that project there, otherwise it is private to you."
    );
    print!("Trust this folder? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Ok(false);
    }
    match (store.as_mut(), path) {
        (Some(store), Some(path)) => {
            if let Err(e) = store.trust(dir) {
                println!(
                    "warning: couldn't save {} ({e}); valerie will ask again next time.",
                    path.display()
                );
            }
        }
        _ => println!(
            "(set HOME or XDG_CONFIG_HOME so valerie can remember this; it will ask again next time)"
        ),
    }
    println!();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_unfinished_turns() {
        assert_eq!(turn_note(&(RunStatus::Succeeded, None)), None);
        assert_eq!(
            turn_note(&(RunStatus::Failed, Some("credit balance too low".into()))).as_deref(),
            Some("turn failed: credit balance too low")
        );
        assert!(turn_note(&(RunStatus::Cancelled, None)).is_some());
    }

    #[test]
    fn parses_prompt_lines() {
        assert_eq!(parse_line("   "), Input::Empty);
        assert_eq!(parse_line("/exit"), Input::Exit);
        assert_eq!(parse_line(" /quit "), Input::Exit);
        assert_eq!(parse_line("/help"), Input::Help);
        assert_eq!(parse_line("/nope"), Input::Unknown("/nope".into()));
        assert_eq!(
            parse_line("  what files are here? "),
            Input::Prompt("what files are here?".into())
        );
        // A path-like or sentence starting with `/` is a prompt, not a command.
        assert_eq!(
            parse_line("/etc/hosts has a typo, fix it"),
            Input::Prompt("/etc/hosts has a typo, fix it".into())
        );
    }
}
