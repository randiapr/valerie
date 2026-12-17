// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! `valerie`: type `valerie` in a project folder and press Enter to start an interactive
//! `ratatui` TUI session. The agent loop runs in this terminal on this folder; everything else
//! (model governance by Core SDLC Role, provider keys, tool-output compression, usage, run
//! history, long-term memory) goes through the valerie backend.
//!
//! Subcommands manage sign-in, configuration, folder trust, shell completions, or inspect the
//! backend: `login`, `logout`, `runs`, `usage`, `doctor`, `config`, `trust`, `completions`.

mod client;
mod complete;
mod config;
mod diff;
mod doctor;
mod editor;
mod fs;
mod login;
mod memory;
mod osc;
mod outputs;
mod redact;
mod render;
mod session;
mod setup;
mod trust;
mod tui;
mod upload;
mod utf8_erase;

use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::{CommandFactory, Parser, Subcommand};
use serde::Serialize;
use valerie_types::{AgentEvent, RunId, RunStatus, format_usd};

use crate::client::Client;
use crate::config::FileConfig;
use crate::login::{Credentials, TokenSource};
use crate::render::Printer;
use crate::trust::TrustStore;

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
    /// Show full tool output and unified diffs.
    #[arg(long, short, global = true)]
    verbose: bool,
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
    /// Token, cost and compression savings over the last N days.
    Usage {
        #[arg(long, default_value_t = 30)]
        days: u32,
        /// Emit machine-readable JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Check local setup, backend connection, sign-in, governed SDLC role model, and upstreams.
    Doctor {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
        /// Run offline local checks only (skip backend network probes).
        #[arg(long)]
        local: bool,
    },
    /// Inspect or update CLI settings in `~/.config/valerie/config.toml`.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// List or revoke trusted project folders in `~/.config/valerie/trusted.json`.
    Trust {
        #[command(subcommand)]
        command: TrustCommand,
    },
    /// Generate shell completion script to stdout (bash, zsh, fish, powershell, elvish).
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

#[derive(Debug, Subcommand)]
enum RunsCommand {
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Show {
        id: RunId,
        #[arg(long)]
        json: bool,
    },
    Follow {
        id: RunId,
    },
    Cancel {
        id: RunId,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Display effective CLI settings and their source.
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Read a single setting (`backend_url` or `max_turns`).
    Get { key: String },
    /// Persist a CLI setting (`backend_url` or `max_turns`). Model selection is dashboard-governed.
    Set { key: String, value: String },
}

#[derive(Debug, Subcommand)]
enum TrustCommand {
    /// List all trusted canonical folder paths.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Revoke trust for a folder (defaults to the current directory) or `--all`.
    Revoke {
        path: Option<PathBuf>,
        #[arg(long)]
        all: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // Shell completions must stay strictly stdout-only without logging or config warnings.
    if let Some(Command::Completions { shell }) = cli.command {
        let mut cmd = Cli::command();
        clap_complete::generate(shell, &mut cmd, "valerie", &mut std::io::stdout());
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("VALERIE_LOG")
                .unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let _utf8_guard = utf8_erase::ensure_terminal_utf8_erase();

    let config_dir = config::config_dir();
    let file = FileConfig::load(config_dir.as_deref());
    let backend_source = if cli.backend.is_some() {
        "flag/env"
    } else if file.backend_url.is_some() {
        "config.toml"
    } else {
        "default"
    };
    let backend = cli
        .backend
        .clone()
        .or(file.backend_url.clone())
        .unwrap_or_else(|| config::DEFAULT_BACKEND.to_owned());
    let token = cli.token.clone().filter(|t| !t.is_empty());

    let legacy_model_warning = file.model.as_deref().map(|m| {
        format!(
            "note: legacy `model = {m:?}` in config.toml is ignored; models are governed by the dashboard per Core SDLC Role"
        )
    });

    let Some(command) = cli.command else {
        let setup = setup::Setup::new(setup::Start {
            backend,
            token,
            config_dir: config_dir.clone(),
            backend_pinned: cli.backend.is_some(),
        });
        let opts = session::Options {
            setup,
            max_turns: file.max_turns,
            config_dir,
            verbose: cli.verbose,
            legacy_model_warning,
        };
        return session::run(opts).await;
    };

    // Offline local-only subcommands that don't require a backend client.
    match command {
        Command::Completions { .. } => unreachable!(),
        Command::Config { command } => {
            return run_config(
                command,
                &backend,
                backend_source,
                &file,
                config_dir.as_deref(),
            );
        }
        Command::Trust { command } => {
            return run_trust(command, config_dir.as_deref());
        }
        other => {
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

            match other {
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
                Command::Usage { days, json } => {
                    let u = client.usage(days).await?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&u)?);
                        return Ok(());
                    }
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
                Command::Doctor { json, local } => {
                    let cwd = std::env::current_dir().ok();
                    let report =
                        doctor::run(&client, config_dir.as_deref(), cwd.as_deref(), local).await;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        report.print_plain();
                    }
                    if report.ok {
                        Ok(())
                    } else {
                        std::process::exit(1)
                    }
                }
                Command::Config { .. } | Command::Trust { .. } | Command::Completions { .. } => {
                    unreachable!()
                }
            }
        }
    }
}

#[derive(Serialize)]
struct ConfigShowView<'a> {
    config_path: Option<String>,
    backend_url: &'a str,
    backend_source: &'a str,
    max_turns: Option<u32>,
    model_governance: &'static str,
}

fn run_config(
    cmd: ConfigCommand,
    backend: &str,
    backend_source: &str,
    file: &FileConfig,
    config_dir: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    match cmd {
        ConfigCommand::Show { json } => {
            let view = ConfigShowView {
                config_path: config_dir.map(|d| d.join("config.toml").display().to_string()),
                backend_url: backend,
                backend_source,
                max_turns: file.max_turns,
                model_governance: "dashboard (Core SDLC Role)",
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&view)?);
            } else {
                println!(
                    "config       {}",
                    view.config_path.as_deref().unwrap_or("(unset)")
                );
                println!(
                    "backend_url  {} ({})",
                    view.backend_url, view.backend_source
                );
                println!(
                    "max_turns    {}",
                    view.max_turns
                        .map_or_else(|| "default (30)".to_owned(), |n| n.to_string())
                );
                println!("model        {}", view.model_governance);
            }
            Ok(())
        }
        ConfigCommand::Get { key } => match key.as_str() {
            "backend_url" => {
                println!("{backend}");
                Ok(())
            }
            "max_turns" => {
                println!("{}", file.max_turns.unwrap_or(30));
                Ok(())
            }
            "model" => bail!(
                "CLI cannot configure `model`; LLM models are governed by the dashboard per Core SDLC Role"
            ),
            other => bail!("unknown config key `{other}` (supported: backend_url, max_turns)"),
        },
        ConfigCommand::Set { key, value } => {
            let Some(dir) = config_dir else {
                bail!("set HOME or XDG_CONFIG_HOME so valerie can store its settings");
            };
            match key.as_str() {
                "backend_url" => {
                    let normalized =
                        config::validate_backend_url(&value).map_err(|e| anyhow::anyhow!("{e}"))?;
                    let path = config::save(dir, "backend_url", &normalized)?;
                    println!("saved backend_url = {normalized:?} to {}", path.display());
                    Ok(())
                }
                "max_turns" => {
                    let parsed: u32 = value
                        .trim()
                        .parse()
                        .context("max_turns must be a positive integer")?;
                    if parsed == 0 {
                        bail!("max_turns must be at least 1");
                    }
                    let path = config::save_u32(dir, "max_turns", parsed)?;
                    println!("saved max_turns = {parsed} to {}", path.display());
                    Ok(())
                }
                "model" => bail!(
                    "CLI is forbidden from choosing a model; LLM models are governed by the dashboard per Core SDLC Role"
                ),
                other => bail!("unknown config key `{other}` (supported: backend_url, max_turns)"),
            }
        }
    }
}

fn run_trust(cmd: TrustCommand, config_dir: Option<&std::path::Path>) -> anyhow::Result<()> {
    let Some(dir) = config_dir else {
        bail!("set HOME or XDG_CONFIG_HOME so valerie can locate trusted.json");
    };
    let mut store = TrustStore::load(dir.join("trusted.json"));
    match cmd {
        TrustCommand::List { json } => {
            let paths: Vec<String> = store
                .list()
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&paths)?);
            } else if paths.is_empty() {
                println!("no trusted folders");
            } else {
                for p in paths {
                    println!("{p}");
                }
            }
            Ok(())
        }
        TrustCommand::Revoke { path, all } => {
            if all {
                let n = store.revoke_all()?;
                println!("revoked {n} trusted folder(s)");
                return Ok(());
            }
            let target = match path {
                Some(p) => p,
                None => std::env::current_dir()?,
            };
            let canon = target.canonicalize().unwrap_or(target);
            if store.revoke(&canon)? {
                println!("revoked trust for {}", canon.display());
            } else {
                println!("{} was not in the trust list", canon.display());
            }
            Ok(())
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
        RunsCommand::List {
            limit,
            status,
            json,
        } => {
            let runs = client.list_runs(limit, status.as_deref()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&runs)?);
                return Ok(());
            }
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
        RunsCommand::Show { id, json } => {
            let d = client.get_run(id).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&d)?);
                return Ok(());
            }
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

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_is_interactive_by_default_and_forbids_run_and_model_flags() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from(["valerie"]).unwrap();
        assert!(cli.command.is_none());
        // Model selection is governed exclusively by the dashboard per Core SDLC Role.
        assert!(Cli::try_parse_from(["valerie", "--model", "claude-sonnet-5-5"]).is_err());
        assert!(Cli::try_parse_from(["valerie", "-m", "claude-sonnet-5-5"]).is_err());
        // No non-interactive `run` subcommand.
        assert!(Cli::try_parse_from(["valerie", "run", "do something"]).is_err());

        assert!(Cli::try_parse_from(["valerie", "runs", "list", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["valerie", "usage", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["valerie", "doctor", "--json", "--local"]).is_ok());
        assert!(Cli::try_parse_from(["valerie", "completions", "zsh"]).is_ok());
        assert!(Cli::try_parse_from(["valerie", "config", "show", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["valerie", "trust", "list", "--json"]).is_ok());
        assert!(matches!(
            Cli::try_parse_from(["valerie", "login"]).unwrap().command,
            Some(Command::Login)
        ));
        assert!(Cli::try_parse_from(["valerie", "logout"]).is_ok());
    }

    #[test]
    fn config_set_forbids_model() {
        let dir = tempfile::tempdir().unwrap();
        let file = FileConfig::default();
        let err = run_config(
            ConfigCommand::Set {
                key: "model".into(),
                value: "claude-opus-5-5".into(),
            },
            config::DEFAULT_BACKEND,
            "default",
            &file,
            Some(dir.path()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("dashboard"));
    }
}
