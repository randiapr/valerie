// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! `valerie`: type `valerie` in a project folder and press Enter to start an interactive
//! session. The agent loop runs in this terminal on this folder; everything else (model
//! access, rtk compression, usage, run history) goes through the valerie backend, so the
//! CLI never holds a provider key or needs rtk.
//!
//! The first `valerie` signs in through the browser (built-in accounts on the backend). The
//! subcommands only manage that sign-in or inspect the backend: `login`, `logout`, `runs`,
//! `usage`, `doctor`.

mod client;
mod complete;
mod config;
mod login;
mod memory;
mod outputs;
mod render;
mod screen;
mod session;
mod setup;
mod trust;
mod upload;

use clap::{Parser, Subcommand};
use valerie_types::{AgentEvent, RunId, RunStatus, format_usd};

use crate::client::Client;
use crate::config::FileConfig;
use crate::login::{Credentials, TokenSource};
use crate::render::Printer;

#[derive(Debug, Parser)]
#[command(
    name = "valerie",
    version,
    about = "valerie: run `valerie` in a project folder to start an interactive session"
)]
struct Cli {
    /// Backend base URL.
    #[arg(long, global = true, env = "VALERIE_BACKEND_URL")]
    backend: Option<String>,
    /// Backend token; overrides the stored sign-in (for the admin token, or scripts).
    #[arg(long, global = true, env = "VALERIE_API_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Show full tool output.
    #[arg(long, short, global = true)]
    verbose: bool,
    /// Model for the session (must be allowed by the backend).
    #[arg(long, short)]
    model: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Sign in through the browser (`valerie` does this by itself when needed).
    Login,
    /// Sign out: revoke this machine's token and forget it.
    Logout,
    /// Inspect runs and sessions on the backend.
    Runs {
        #[command(subcommand)]
        command: RunsCommand,
    },
    /// Token, cost and rtk savings over the last N days.
    Usage {
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// Check the backend connection, token and model gateway.
    Doctor,
}

#[derive(Debug, Subcommand)]
enum RunsCommand {
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        status: Option<String>,
    },
    Show {
        id: RunId,
    },
    Follow {
        id: RunId,
    },
    Cancel {
        id: RunId,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("VALERIE_LOG")
                .unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let config_dir = config::config_dir();
    let file = FileConfig::load(config_dir.as_deref());
    let backend = cli
        .backend
        .clone()
        .or(file.backend_url.clone())
        .unwrap_or_else(|| config::DEFAULT_BACKEND.to_owned());
    let token = cli.token.clone().filter(|t| !t.is_empty());

    let Some(command) = cli.command else {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            anyhow::bail!("valerie is interactive: run it in a terminal");
        }
        // Like vi: valerie's own screen until it exits, then the shell's screen as it was.
        // An error below drops it first, so the message stays visible.
        let screen = screen::Screen::enter();
        Printer::new(cli.verbose).greeting();
        let setup = setup::Setup::new(setup::Start {
            backend,
            token,
            model: cli
                .model
                .clone()
                .or(file.model)
                .unwrap_or_else(|| valerie_core::DEFAULT_MODEL.to_owned()),
            config_dir: config_dir.clone(),
            pinned: setup::Pinned {
                backend: cli.backend.is_some(),
                model: cli.model.is_some(),
            },
        });
        let opts = session::Options {
            setup,
            max_turns: file.max_turns,
            config_dir,
            verbose: cli.verbose,
        };
        return session::run(opts, screen).await;
    };

    let client = Client::new(&backend, None)?;
    let creds = config_dir.as_deref().map(Credentials::new);
    let (token, source) = match (token, &creds) {
        (Some(t), _) => (Some(t), TokenSource::Explicit),
        (None, Some(c)) => match c.get(client.base()) {
            Some(cred) => (Some(cred.token), TokenSource::Stored),
            None => (None, TokenSource::None),
        },
        (None, None) => (None, TokenSource::None),
    };
    let client = client.with_token(token);
    let printer = Printer::new(cli.verbose);
    let need_creds = || {
        creds.as_ref().ok_or_else(|| {
            anyhow::anyhow!("set HOME or XDG_CONFIG_HOME so valerie can store its settings")
        })
    };

    match command {
        Command::Login => {
            let creds = need_creds()?;
            if source == TokenSource::Explicit {
                eprintln!(
                    "note: --token / VALERIE_API_TOKEN is set and takes precedence over this sign-in"
                );
            }
            login::login(&client, creds).await.map(drop)
        }
        Command::Logout => {
            let creds = need_creds()?;
            let Some(cred) = creds.remove(client.base())? else {
                println!("Not signed in to {}.", client.base());
                return Ok(());
            };
            match client.with_token(Some(cred.token)).revoke_token().await {
                Ok(()) => println!("Signed out of {} ({}).", client.base(), cred.email),
                Err(e) => println!(
                    "Forgot the sign-in for {}, but couldn't revoke it on the backend ({e:#}); \
                     it expires {}.",
                    client.base(),
                    cred.expires_at.strftime("%Y-%m-%d")
                ),
            }
            Ok(())
        }
        Command::Runs { command } => runs(&client, command, &printer).await,
        Command::Usage { days } => {
            let u = client.usage(days).await?;
            println!(
                "{:<12} {:<20} {:>6} {:>12} {:>10} {:>10}",
                "day", "model", "calls", "input", "output", "cost"
            );
            for r in &u.rows {
                println!(
                    "{:<12} {:<20} {:>6} {:>12} {:>10} {:>10}",
                    r.day,
                    r.model,
                    r.calls,
                    r.input_tokens,
                    r.output_tokens,
                    format_usd(r.cost_micros)
                );
            }
            println!(
                "\ntotal {} · saved {} tokens over {} compressed commands and calls",
                format_usd(u.total_cost_micros),
                u.rtk_saved_tokens,
                u.rtk_commands
            );
            Ok(())
        }
        Command::Doctor => {
            if doctor(&client).await {
                Ok(())
            } else {
                std::process::exit(1)
            }
        }
    }
}

/// Streams a run to the terminal; errors if it didn't succeed (so the exit code reflects it).
async fn follow(client: &Client, id: RunId, printer: &Printer) -> anyhow::Result<()> {
    let mut last = None;
    client
        .follow(id, |ev| {
            if let AgentEvent::Status { status, .. } = &ev.event {
                last = Some(*status);
            }
            printer.print(&ev.event);
        })
        .await?;
    printer.print_totals();
    match last {
        Some(RunStatus::Succeeded) => Ok(()),
        Some(other) => anyhow::bail!("run {id} {other}"),
        None => anyhow::bail!("run {id}: stream ended without a status"),
    }
}

async fn runs(client: &Client, cmd: RunsCommand, printer: &Printer) -> anyhow::Result<()> {
    match cmd {
        RunsCommand::List { limit, status } => {
            let runs = client.list_runs(limit, status.as_deref()).await?;
            if runs.is_empty() {
                println!("no runs");
            }
            for r in runs {
                let prompt: String = r.prompt.chars().take(60).collect();
                println!(
                    "{}  {:<9}  {:<7}  {}  {:<24}  {:>8}  {}",
                    r.run_id,
                    r.status.as_str(),
                    r.source.as_str(),
                    r.created_at.strftime("%Y-%m-%d %H:%M"),
                    r.actor.as_deref().unwrap_or("-"),
                    format_usd(r.cost_micros),
                    prompt.replace('\n', " ")
                );
            }
            Ok(())
        }
        RunsCommand::Show { id } => {
            let d = client.get_run(id).await?;
            printer.heading(&format!(
                "run {} · {} · {}",
                d.run.run_id, d.run.status, d.run.model
            ));
            println!("{}\n", d.run.prompt);
            for ev in &d.events {
                printer.print(&ev.event);
            }
            printer.print_totals();
            Ok(())
        }
        RunsCommand::Follow { id } => follow(client, id, printer).await,
        RunsCommand::Cancel { id } => {
            client.cancel_run(id).await?;
            println!("cancel requested for {id}");
            Ok(())
        }
    }
}

/// Checks the backend, the sign-in and the model gateway, a line each; `true` when all pass.
/// The setup prompt runs it too.
async fn doctor(client: &Client) -> bool {
    let mut ok = true;
    let mut check = |pass: bool, label: &str, detail: String| {
        ok &= pass;
        println!("{} {label}: {detail}", if pass { "✓" } else { "✗" });
    };

    match client.health().await {
        Ok(()) => check(true, "backend", format!("{} reachable", client.base())),
        Err(e) => {
            check(false, "backend", format!("{e:#}"));
            return false;
        }
    }
    match client.me().await {
        Ok(Some(me)) => check(
            true,
            "sign-in",
            match (me.email, me.admin) {
                (Some(email), _) => format!("signed in as {email}"),
                (None, true) => "admin token".into(),
                (None, false) => "auth is off on this backend (dev mode)".into(),
            },
        ),
        Ok(None) => check(
            false,
            "sign-in",
            "not signed in: run `valerie login`".into(),
        ),
        Err(e) => check(false, "sign-in", format!("{e:#}")),
    }
    match client.llm_status().await {
        Ok(s) => {
            check(
                s.configured,
                "model gateway",
                if s.configured {
                    format!("the backend has keys for {}", s.providers.join(", "))
                } else {
                    "the backend has no provider key (ANTHROPIC_API_KEY, GEMINI_API_KEY)".into()
                },
            );
            check(
                s.upstream_ok,
                "upstream",
                format!(
                    "{} {}",
                    s.upstream,
                    match (s.upstream_ok, s.compressed) {
                        (true, true) => "(reachable; the gateway compresses tool output)",
                        (true, false) => "(reachable; compression is off)",
                        (false, _) => "unreachable from the backend",
                    }
                ),
            );
        }
        Err(e) => check(false, "model gateway", format!("{e:#}")),
    }
    ok
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_is_interactive_by_default_and_has_no_run_command() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from(["valerie"]).unwrap();
        assert!(cli.command.is_none());
        let cli = Cli::try_parse_from(["valerie", "--model", "claude-sonnet-5-5"]).unwrap();
        assert_eq!(cli.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(Cli::try_parse_from(["valerie", "run", "do something"]).is_err());
        assert!(Cli::try_parse_from(["valerie", "runs", "list"]).is_ok());
        assert!(matches!(
            Cli::try_parse_from(["valerie", "login"]).unwrap().command,
            Some(Command::Login)
        ));
        assert!(Cli::try_parse_from(["valerie", "logout"]).is_ok());
    }
}
