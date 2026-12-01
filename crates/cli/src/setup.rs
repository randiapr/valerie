// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Getting an interactive session to the backend without ever giving up on it. When reaching
//! the backend, signing in or opening the session fails (or Ctrl-C cancels it), valerie stays on
//! its screen and shows why at a `setup>` prompt. `/backend`, `/token`, `/login` and `/model`
//! change what the next try uses (the backend and the model are saved to `config.toml`), and
//! Enter tries again. Only `/exit`, Ctrl-D or a SIGHUP/SIGTERM leave.

use std::path::PathBuf;

use anyhow::anyhow;
use tokio_util::sync::CancellationToken;
use valerie_core::Vendor;

use crate::client::Client;
use crate::complete::Mode;
use crate::config;
use crate::login::{self, Credentials, TokenSource};
use crate::render::{Printer, say};
use crate::session::{Lines, Read};

const HELP: &str = "\
valerie isn't connected yet. These change what the next try uses:
  /backend <url>  the valerie backend to use (saved to config.toml)
  /token <token>  a backend token for this session (not saved)
  /login          sign in through the browser
  /model <id>     the model for the session (saved to config.toml)
  /status         what valerie is using now
  /doctor         check the backend, the sign-in and the model gateway
  Enter, /retry   try again
  /exit, /quit    leave valerie (Ctrl-D works too)";

/// Where the session's first try starts from.
pub struct Start {
    pub backend: String,
    /// `--token` / `VALERIE_API_TOKEN`.
    pub token: Option<String>,
    pub model: String,
    pub config_dir: Option<PathBuf>,
    pub pinned: Pinned,
}

/// Settings a flag or env var gives. Those win over `config.toml` at every start, so a value
/// the prompt saves only applies once they are gone.
#[derive(Debug, Default, Clone, Copy)]
pub struct Pinned {
    pub backend: bool,
    pub model: bool,
}

/// A token that wins over any sign-in.
struct Token {
    value: String,
    from: &'static str,
}

/// What valerie connects with. The setup prompt changes it between tries.
pub struct Setup {
    backend: String,
    pub model: String,
    token: Option<Token>,
    /// This run's browser sign-in (backend base URL, token). It lasts for the run even when
    /// it couldn't be saved.
    signed_in: Option<(String, String)>,
    creds: Option<Credentials>,
    config_dir: Option<PathBuf>,
    pinned: Pinned,
}

/// Which step a try failed at, for the hint shown with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Connect,
    SignIn,
    Open,
    Cancelled,
}

#[derive(Debug)]
pub struct Failure {
    pub stage: Stage,
    pub error: anyhow::Error,
}

impl Failure {
    pub fn new(stage: Stage, error: anyhow::Error) -> Self {
        Self { stage, error }
    }
}

/// A line typed at the setup prompt.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Retry,
    Backend(Option<String>),
    Token(Option<String>),
    Login,
    Model(Option<String>),
    Status,
    Doctor,
    Help,
    Exit,
    Unknown(String),
    /// A request for the agent, which can't run yet.
    Prompt,
}

fn parse(line: &str) -> Command {
    let line = line.trim();
    if line.is_empty() {
        return Command::Retry;
    }
    let Some(rest) = line.strip_prefix('/') else {
        return Command::Prompt;
    };
    let (name, arg) = match rest.split_once(char::is_whitespace) {
        Some((name, arg)) => (name, Some(arg.trim().to_owned()).filter(|a| !a.is_empty())),
        None => (rest, None),
    };
    match name {
        "retry" | "connect" => Command::Retry,
        "backend" => Command::Backend(arg),
        "token" => Command::Token(arg),
        "login" => Command::Login,
        "model" => Command::Model(arg),
        "status" => Command::Status,
        "doctor" => Command::Doctor,
        "help" | "?" => Command::Help,
        "exit" | "quit" => Command::Exit,
        // A path such as `/etc/hosts …` is a request, not a command.
        name if name.contains('/') => Command::Prompt,
        name => Command::Unknown(format!("/{name}")),
    }
}

#[cfg(test)]
pub(crate) fn is_known_command(line: &str) -> bool {
    !matches!(parse(line), Command::Unknown(_) | Command::Prompt)
}

/// A backend URL as typed at the prompt. `host:port` means `http://host:port`; no trailing slash.
fn backend_url(input: &str) -> Result<String, String> {
    let input = input.trim();
    let full = if input.contains("://") {
        input.to_owned()
    } else {
        format!("http://{input}")
    };
    match reqwest::Url::parse(&full) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
            Ok(full.trim_end_matches('/').to_owned())
        }
        _ => Err(format!(
            "{input} isn't a backend URL; for example /backend http://127.0.0.1:8787"
        )),
    }
}

/// Runs `attempt` until it ends or Ctrl-C cancels it. `None` when a SIGHUP/SIGTERM arrives
/// first.
pub async fn interruptible<T>(
    attempt: impl Future<Output = Result<T, Failure>>,
    shutdown: &CancellationToken,
) -> Option<Result<T, Failure>> {
    tokio::select! {
        result = attempt => Some(result),
        _ = tokio::signal::ctrl_c() => {
            Some(Err(Failure::new(Stage::Cancelled, anyhow!("cancelled (Ctrl-C)"))))
        }
        () = shutdown.cancelled() => None,
    }
}

impl Setup {
    pub fn new(start: Start) -> Self {
        Self {
            backend: start.backend,
            model: start.model,
            token: start.token.map(|value| Token {
                value,
                from: "--token / VALERIE_API_TOKEN",
            }),
            signed_in: None,
            creds: start.config_dir.as_deref().map(Credentials::new),
            config_dir: start.config_dir,
            pinned: start.pinned,
        }
    }

    /// Reaches the backend and makes sure it takes this client: signs in through the browser
    /// when there's no token, or when a saved one has expired or been revoked. A backend with
    /// auth off needs no sign-in.
    pub async fn connect(&mut self) -> Result<Client, Failure> {
        let client = self.reach().await?;
        let (token, source) = self.token_for(client.base());
        let client = client.with_token(token);
        let me = client.me().await;
        if me.map_err(|e| Failure::new(Stage::Connect, e))?.is_some() {
            return Ok(client);
        }
        match (source, &self.token) {
            (TokenSource::Explicit, Some(t)) => {
                return Err(Failure::new(
                    Stage::SignIn,
                    anyhow!("the backend rejected the token from {}", t.from),
                ));
            }
            (TokenSource::Stored, _) => {
                self.forget(client.base());
                say("Your sign-in has expired or was revoked.");
            }
            _ => {}
        }
        self.sign_in(&client).await
    }

    /// A client for the current backend, once it answers its health check.
    async fn reach(&self) -> Result<Client, Failure> {
        let connect = |e| Failure::new(Stage::Connect, e);
        let client = Client::new(&self.backend, None).map_err(connect)?;
        client.health().await.map_err(connect)?;
        Ok(client)
    }

    async fn sign_in(&mut self, client: &Client) -> Result<Client, Failure> {
        let cred = login::sign_in(client, self.creds.as_ref())
            .await
            .map_err(|e| Failure::new(Stage::SignIn, e))?;
        self.signed_in = Some((client.base().to_owned(), cred.token.clone()));
        Ok(client.with_token(Some(cred.token)))
    }

    /// A given token, else this run's sign-in, else the saved one for `base`.
    fn token_for(&self, base: &str) -> (Option<String>, TokenSource) {
        if let Some(t) = &self.token {
            return (Some(t.value.clone()), TokenSource::Explicit);
        }
        if let Some((b, t)) = &self.signed_in
            && b == base
        {
            return (Some(t.clone()), TokenSource::Stored);
        }
        match self.creds.as_ref().and_then(|c| c.get(base)) {
            Some(cred) => (Some(cred.token), TokenSource::Stored),
            None => (None, TokenSource::None),
        }
    }

    fn forget(&mut self, base: &str) {
        if self.signed_in.as_ref().is_some_and(|(b, _)| b == base) {
            self.signed_in = None;
        }
        if let Some(creds) = &self.creds
            && let Err(e) = creds.remove(base)
        {
            say(format!("warning: couldn't forget the saved sign-in: {e:#}"));
        }
    }

    /// Shows why the last try failed, then takes setup commands until one calls for another
    /// try (`true`) or the user leaves (`false`, also on SIGHUP/SIGTERM).
    pub async fn prompt(
        &mut self,
        failure: &Failure,
        lines: &mut Lines,
        printer: &Printer,
        shutdown: &CancellationToken,
    ) -> anyhow::Result<bool> {
        self.report(failure, printer);
        printer.note("Enter tries again · /help lists the setup commands · /exit leaves");
        loop {
            let line = match lines.read("setup> ", Mode::Setup, shutdown).await? {
                Read::Line(line) => line,
                Read::Interrupted => continue,
                Read::Eof | Read::Shutdown => return Ok(false),
                Read::Broken(e) => {
                    printer.error(&format!("terminal error: {e}"));
                    return Ok(false);
                }
            };
            match parse(&line) {
                Command::Retry => return Ok(true),
                Command::Exit => return Ok(false),
                Command::Help => say(HELP),
                Command::Status => self.status(),
                Command::Backend(None) => say(format!("backend: {}", self.backend)),
                Command::Backend(Some(input)) => match backend_url(&input) {
                    Ok(url) => {
                        self.backend = url;
                        self.save(
                            "backend_url",
                            &self.backend,
                            self.pinned
                                .backend
                                .then_some("--backend / VALERIE_BACKEND_URL"),
                        );
                        return Ok(true);
                    }
                    Err(e) => printer.error(&e),
                },
                Command::Token(None) => say(format!("sign-in: {}", self.sign_in_status())),
                Command::Token(Some(value)) => {
                    self.token = Some(Token {
                        value,
                        from: "/token",
                    });
                    return Ok(true);
                }
                Command::Model(None) => say(format!("model: {}", self.model)),
                Command::Model(Some(model)) => {
                    if Vendor::of(&model).is_none() {
                        printer.error(&format!(
                            "{model} isn't a model valerie can run: use a claude-* or gemini-* id"
                        ));
                        continue;
                    }
                    self.model = model;
                    self.save("model", &self.model, self.pinned.model.then_some("--model"));
                    return Ok(true);
                }
                Command::Login => {
                    // A browser sign-in replaces any token given before.
                    if let Some(t) = self.token.take() {
                        printer.note(&format!("no longer using the token from {}", t.from));
                    }
                    let attempt = async {
                        let client = self.reach().await?;
                        self.sign_in(&client).await
                    };
                    match interruptible(attempt, shutdown).await {
                        Some(Ok(_)) => return Ok(true),
                        Some(Err(f)) => self.report(&f, printer),
                        None => return Ok(false),
                    }
                }
                Command::Doctor => {
                    let client = match Client::new(&self.backend, None) {
                        Ok(c) => c,
                        Err(e) => {
                            printer.error(&format!("{e:#}"));
                            continue;
                        }
                    };
                    let client = client.with_token(self.token_for(client.base()).0);
                    tokio::select! {
                        _ = crate::doctor(&client) => {}
                        _ = tokio::signal::ctrl_c() => say("(cancelled)"),
                        () = shutdown.cancelled() => return Ok(false),
                    }
                }
                Command::Prompt => printer.note(
                    "valerie isn't connected yet, so that wasn't sent. Fix the connection first \
                     (/help lists the setup commands).",
                ),
                Command::Unknown(cmd) => say(format!("unknown command {cmd}; /help lists them")),
            }
        }
    }

    fn report(&self, failure: &Failure, printer: &Printer) {
        printer.error(&format!("{:#}", failure.error));
        printer.note(&self.hint(failure.stage));
    }

    fn hint(&self, stage: Stage) -> String {
        match stage {
            Stage::Connect => format!(
                "Is valerie-backend running at {}? Start it (`just backend`), or use another one: \
                 /backend <url>",
                self.backend
            ),
            Stage::SignIn if self.token.is_some() => {
                "Use another token (/token <token>) or sign in through the browser (/login).".into()
            }
            Stage::SignIn => "Enter signs in again; /token <token> uses a token instead.".into(),
            Stage::Open => format!(
                "The backend didn't open a session for {}. /model <id> picks another model; \
                 /doctor checks the backend.",
                self.model
            ),
            Stage::Cancelled => "Nothing was changed.".into(),
        }
    }

    fn save(&self, key: &str, value: &str, pinned_by: Option<&str>) {
        let Some(dir) = &self.config_dir else {
            say(format!(
                "{key} is set for this session; set HOME or XDG_CONFIG_HOME to keep it"
            ));
            return;
        };
        match config::save(dir, key, value) {
            Ok(path) => {
                let mut note = format!("saved {key} = {value:?} to {}", path.display());
                if let Some(flag) = pinned_by {
                    note.push_str(&format!(
                        " ({flag} is set and still wins at the next start)"
                    ));
                }
                say(note);
            }
            Err(e) => say(format!(
                "warning: {key} is set for this session but wasn't saved: {e:#}"
            )),
        }
    }

    fn status(&self) {
        say(format!("backend  {}", self.backend));
        say(format!("sign-in  {}", self.sign_in_status()));
        say(format!("model    {}", self.model));
        say(format!(
            "config   {}",
            self.config_dir.as_deref().map_or_else(
                || "none (set HOME or XDG_CONFIG_HOME)".to_owned(),
                |d| d.join("config.toml").display().to_string()
            )
        ));
    }

    fn sign_in_status(&self) -> String {
        let base = self.backend.trim_end_matches('/');
        if let Some(t) = &self.token {
            return format!("the token from {}", t.from);
        }
        if self.signed_in.as_ref().is_some_and(|(b, _)| b == base) {
            return "signed in through the browser in this session".into();
        }
        match self.creds.as_ref().and_then(|c| c.get(base)) {
            Some(c) => format!(
                "signed in as {} (until {})",
                c.email,
                c.expires_at.strftime("%Y-%m-%d")
            ),
            None => "none yet; the next try signs in through the browser".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(backend: &str, token: Option<&str>, config_dir: Option<PathBuf>) -> Setup {
        Setup::new(Start {
            backend: backend.into(),
            token: token.map(Into::into),
            model: "claude-opus-5-5".into(),
            config_dir,
            pinned: Pinned::default(),
        })
    }

    #[test]
    fn parses_setup_lines() {
        assert_eq!(parse(""), Command::Retry);
        assert_eq!(parse(" /retry "), Command::Retry);
        assert_eq!(
            parse("/backend  http://h:1 "),
            Command::Backend(Some("http://h:1".into()))
        );
        assert_eq!(parse("/backend"), Command::Backend(None));
        assert_eq!(parse("/token vlr_x"), Command::Token(Some("vlr_x".into())));
        assert_eq!(parse("/model "), Command::Model(None));
        assert_eq!(parse("/login"), Command::Login);
        assert_eq!(parse("/quit"), Command::Exit);
        assert_eq!(parse("/nope"), Command::Unknown("/nope".into()));
        assert_eq!(parse("what's in here?"), Command::Prompt);
        assert_eq!(parse("/etc/hosts has a typo"), Command::Prompt);
    }

    #[test]
    fn reads_backend_urls() {
        assert_eq!(
            backend_url("http://127.0.0.1:8787/").as_deref(),
            Ok("http://127.0.0.1:8787")
        );
        assert_eq!(
            backend_url("localhost:8787").as_deref(),
            Ok("http://localhost:8787")
        );
        assert_eq!(
            backend_url("https://valerie.example.com").as_deref(),
            Ok("https://valerie.example.com")
        );
        assert!(backend_url("ftp://h").is_err());
        assert!(backend_url("http://").is_err());
        assert!(backend_url("not a url").is_err());
    }

    #[test]
    fn a_given_token_wins_then_this_runs_sign_in_then_the_saved_one() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("valerie");
        let base = "http://h:1";
        Credentials::new(&dir)
            .put(
                base,
                login::Credential {
                    token: "saved".into(),
                    email: "a@example.com".into(),
                    name: "A".into(),
                    expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24),
                },
            )
            .unwrap();

        let mut s = setup(base, None, Some(dir.clone()));
        assert_eq!(
            s.token_for(base),
            (Some("saved".into()), TokenSource::Stored)
        );
        assert_eq!(s.token_for("http://other"), (None, TokenSource::None));
        s.signed_in = Some((base.into(), "fresh".into()));
        assert_eq!(s.token_for(base).0.as_deref(), Some("fresh"));
        s.forget(base);
        assert_eq!(s.token_for(base), (None, TokenSource::None));

        let s = setup(base, Some("given"), Some(dir));
        assert_eq!(
            s.token_for(base),
            (Some("given".into()), TokenSource::Explicit)
        );
    }

    #[tokio::test]
    async fn an_unreachable_backend_is_a_connect_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let mut s = setup(&format!("http://{addr}"), None, None);
        let Err(failure) = s.connect().await else {
            panic!("connected")
        };
        assert_eq!(failure.stage, Stage::Connect);
        assert!(s.hint(failure.stage).contains("/backend"));
    }

    #[tokio::test]
    async fn a_rejected_token_is_a_sign_in_failure_without_a_browser() {
        use axum::http::StatusCode;
        use axum::routing::get;

        let app = axum::Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .route("/api/me", get(|| async { StatusCode::UNAUTHORIZED }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut s = setup(&base, Some("vlr_wrong"), None);
        let Err(failure) = s.connect().await else {
            panic!("connected")
        };
        assert_eq!(failure.stage, Stage::SignIn);
        assert!(failure.error.to_string().contains("--token"));
        assert!(s.hint(failure.stage).contains("/login"));
    }
}
