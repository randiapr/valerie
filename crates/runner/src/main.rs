// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! `valerie-runner`: ephemeral compute worker for decoupled server-side agent runs.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use tracing_subscriber::EnvFilter;
use valerie_core::Rtk;
use valerie_runner::api::{AppState, RigWorkerExecutor, router};

const ENV_RUNNER_TOKEN: &str = "VALERIE_RUNNER_TOKEN";

#[derive(Debug, Parser)]
#[command(
    name = "valerie-runner",
    version,
    about = "Ephemeral valerie compute worker for server-side agent execution"
)]
struct Args {
    #[arg(long, env = "VALERIE_RUNNER_LISTEN", default_value = "127.0.0.1:8791")]
    listen: SocketAddr,
    /// Ephemeral scratch directory for per-run workspaces (removed after each run).
    #[arg(
        long,
        env = "VALERIE_RUNNER_WORK_DIR",
        default_value = "data/runner-workspaces"
    )]
    work_dir: PathBuf,
    /// Explicit rtk binary; defaults to `rtk` on PATH.
    #[arg(long, env = "VALERIE_RTK_PATH")]
    rtk_path: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("valerie_runner=info,valerie_core=info")),
        )
        .init();

    let args = Args::parse();
    std::fs::create_dir_all(&args.work_dir)
        .with_context(|| format!("creating runner work dir {}", args.work_dir.display()))?;

    let rtk = Rtk::detect(args.rtk_path);
    match rtk.version().await {
        Some(v) => tracing::info!(version = %v, "rtk found"),
        None => tracing::warn!("rtk not found: shell output will not be compacted"),
    }

    let token = std::env::var(ENV_RUNNER_TOKEN)
        .ok()
        .filter(|t| !t.is_empty());
    if token.is_none() {
        tracing::warn!(
            "{ENV_RUNNER_TOKEN} is unset: internal runner API authentication is DISABLED (dev only)"
        );
    }

    let state = AppState::new(args.work_dir, Arc::new(RigWorkerExecutor { rtk }), token);
    let cancel_state = state.clone();
    let app = router(state);

    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    tracing::info!(addr = %args.listen, "valerie-runner listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            tracing::info!("shutting down valerie-runner; cancelling active runs");
            cancel_state.cancel_all();
        })
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = term => {}
    }
}
