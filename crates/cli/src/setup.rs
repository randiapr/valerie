// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Connection & sign-in state for interactive sessions.
//!
//! When reaching the backend, signing in, or opening the session fails (or Ctrl-C cancels it),
//! the TUI switches into `Setup` mode and reports the failure + hint without ever exiting. Model
//! selection is governed exclusively by the dashboard per Core SDLC Role, so `Setup` manages only
//! the backend URL and credential.

use std::path::PathBuf;

use anyhow::anyhow;

use crate::client::Client;
use crate::config;
use crate::login::{self, Credentials, TokenSource};
use crate::redact;

/// Where the session's first try starts from.
pub struct Start {
    pub backend: String,
    /// `--token` / `VALERIE_API_TOKEN`.
    pub token: Option<String>,
    pub config_dir: Option<PathBuf>,
    pub backend_pinned: bool,
}

/// A token that wins over any saved browser sign-in.
struct Token {
    value: String,
    from: &'static str,
}

/// What valerie connects with. Setup commands mutate this between tries.
pub struct Setup {
    pub backend: String,
    token: Option<Token>,
    /// This run's browser sign-in `(backend_base_url, token)`. Lasts for the run even when
    /// it couldn't be saved.
    signed_in: Option<(String, String)>,
    creds: Option<Credentials>,
    config_dir: Option<PathBuf>,
    backend_pinned: bool,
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

impl Setup {
    pub fn new(start: Start) -> Self {
        Self {
            backend: start.backend,
            token: start.token.map(|value| Token {
                value,
                from: "--token / VALERIE_API_TOKEN",
            }),
            signed_in: None,
            creds: start.config_dir.as_deref().map(Credentials::new),
            config_dir: start.config_dir,
            backend_pinned: start.backend_pinned,
        }
    }

    /// Reaches the backend and validates or obtains a token (browser sign-in when needed).
    /// Calls `on_url` if a browser login URL is generated so the TUI can display it.
    pub async fn connect_notifying(
        &mut self,
        on_url: impl FnOnce(&str),
    ) -> Result<(Client, Vec<String>), Failure> {
        let mut notes = Vec::new();
        let client = self.reach().await?;
        let (token, source) = self.token_for(client.base());
        let client = client.with_token(token);
        let me = client.me().await;
        if me.map_err(|e| Failure::new(Stage::Connect, e))?.is_some() {
            return Ok((client, notes));
        }
        match (source, &self.token) {
            (TokenSource::Explicit, Some(t)) => {
                return Err(Failure::new(
                    Stage::SignIn,
                    anyhow!("the backend rejected the token from {}", t.from),
                ));
            }
            (TokenSource::Stored, _) => {
                if let Some(warn) = self.forget(client.base()) {
                    notes.push(warn);
                }
                notes.push("Your sign-in has expired or was revoked.".to_owned());
            }
            _ => {}
        }
        let signed = self.sign_in_notifying(&client, on_url).await?;
        Ok((signed, notes))
    }

    #[cfg(test)]
    pub async fn connect(&mut self) -> Result<(Client, Vec<String>), Failure> {
        self.connect_notifying(|_| {}).await
    }

    /// Builds a client for the current backend and verifies `/healthz`.
    pub async fn reach(&self) -> Result<Client, Failure> {
        let connect = |e| Failure::new(Stage::Connect, e);
        let client = Client::new(&self.backend, None).map_err(connect)?;
        client.health().await.map_err(connect)?;
        Ok(client)
    }

    /// Performs browser login and caches the token for this run.
    pub async fn sign_in_notifying(
        &mut self,
        client: &Client,
        on_url: impl FnOnce(&str),
    ) -> Result<Client, Failure> {
        let cred = login::sign_in_notifying(client, self.creds.as_ref(), on_url)
            .await
            .map_err(|e| Failure::new(Stage::SignIn, e))?;
        self.signed_in = Some((client.base().to_owned(), cred.token.clone()));
        Ok(client.with_token(Some(cred.token)))
    }

    /// Clears any explicit `--token` / `/token` so a browser login takes effect.
    pub fn clear_explicit_token(&mut self) -> Option<&'static str> {
        self.token.take().map(|t| t.from)
    }

    /// Sets a session-only bearer token (never saved to disk or history).
    pub fn set_session_token(&mut self, value: String) {
        self.token = Some(Token {
            value,
            from: "/token",
        });
    }

    /// Validates, applies, and persists `backend_url` to `config.toml`. Returns a user-facing
    /// confirmation/warning line on success.
    pub fn set_backend(&mut self, input: &str) -> Result<String, String> {
        let url = config::validate_backend_url(input)?;
        self.backend = url;
        Ok(self.save_backend())
    }

    /// Builds a client with the current token for running `/doctor` from `Setup` mode.
    pub fn client_for_doctor(&self) -> anyhow::Result<Client> {
        let client = Client::new(&self.backend, None)?;
        let (tok, _) = self.token_for(client.base());
        Ok(client.with_token(tok))
    }

    /// A given token, else this run's sign-in, else the saved one for `base`.
    pub fn token_for(&self, base: &str) -> (Option<String>, TokenSource) {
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

    fn forget(&mut self, base: &str) -> Option<String> {
        if self.signed_in.as_ref().is_some_and(|(b, _)| b == base) {
            self.signed_in = None;
        }
        if let Some(creds) = &self.creds
            && let Err(e) = creds.remove(base)
        {
            return Some(format!("warning: couldn't forget the saved sign-in: {e:#}"));
        }
        None
    }

    pub fn format_failure(&self, failure: &Failure) -> (String, String) {
        let err = redact::scrub_secrets(&format!("{:#}", failure.error));
        (err, self.hint(failure.stage))
    }

    pub fn hint(&self, stage: Stage) -> String {
        match stage {
            Stage::Connect => format!(
                "Is valerie-backend running at {}? Start it (`just backend`), or use another one: \
                 /backend <url>",
                self.backend
            ),
            Stage::SignIn if self.token.is_some() => {
                "Use another token (/token for masked input) or sign in through the browser (/login)."
                    .into()
            }
            Stage::SignIn => {
                "Enter signs in again; /token lets you enter a bearer token instead.".into()
            }
            Stage::Open => {
                "The backend didn't open a session (models are governed by the dashboard per Core SDLC Role). \
                 Run /doctor to inspect provider keys and governed models."
                    .into()
            }
            Stage::Cancelled => "Nothing was changed.".into(),
        }
    }

    fn save_backend(&self) -> String {
        let Some(dir) = &self.config_dir else {
            return "backend_url is set for this session; set HOME or XDG_CONFIG_HOME to keep it"
                .to_owned();
        };
        match config::save(dir, "backend_url", &self.backend) {
            Ok(path) => {
                let mut note = format!(
                    "saved backend_url = {:?} to {}",
                    self.backend,
                    path.display()
                );
                if self.backend_pinned {
                    note.push_str(
                        " (--backend / VALERIE_BACKEND_URL is set and still wins at the next start)",
                    );
                }
                note
            }
            Err(e) => {
                format!("warning: backend_url is set for this session but wasn't saved: {e:#}")
            }
        }
    }

    pub fn status_lines(&self) -> Vec<String> {
        vec![
            format!("backend  {}", self.backend),
            format!("sign-in  {}", self.sign_in_status()),
            "model    governed by dashboard (Core SDLC Role)".to_owned(),
            format!(
                "config   {}",
                self.config_dir.as_deref().map_or_else(
                    || "none (set HOME or XDG_CONFIG_HOME)".to_owned(),
                    |d| d.join("config.toml").display().to_string()
                )
            ),
        ]
    }

    pub fn sign_in_status(&self) -> String {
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
            config_dir,
            backend_pinned: false,
        })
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
