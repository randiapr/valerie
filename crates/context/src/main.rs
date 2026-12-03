// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! `valerie-context`: dedicated context & memory service running embedded HelixDB +
//! `Qwen3-Embedding-0.6B` INT8 ONNX.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use tracing_subscriber::EnvFilter;
use valerie_context::api::{AppState, router};
use valerie_context::config::{Config, ENV_CONTEXT_TOKEN, ServiceMode};
use valerie_context::helix::HelixContextBackend;
use valerie_memory::MemoryBackend;
use valerie_memory::embed::Embedder;
use valerie_memory::embed::qwen3::Qwen3OnnxEmbedder;

#[derive(Debug, Parser)]
#[command(
    name = "valerie-context",
    version,
    about = "Dedicated valerie context & memory service (embedded HelixDB + Qwen3-Embedding-0.6B)"
)]
struct Args {
    /// Optional TOML config file. Defaults to in-memory storage on 127.0.0.1:8789.
    #[arg(long, short, env = "VALERIE_CONTEXT_CONFIG")]
    config: Option<PathBuf>,
    /// Override listen address.
    #[arg(long, env = "VALERIE_CONTEXT_LISTEN")]
    listen: Option<SocketAddr>,
    /// Override writer vs read-only replica mode.
    #[arg(long, value_enum, env = "VALERIE_CONTEXT_MODE")]
    mode: Option<ServiceMode>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("valerie_context=info,valerie_memory=info")),
        )
        .init();

    let args = Args::parse();
    let mut cfg = match &args.config {
        Some(path) => Config::load(path)?,
        None => Config::default(),
    };
    if let Some(listen) = args.listen {
        cfg.listen = listen;
    }
    if let Some(mode) = args.mode {
        cfg.mode = mode;
    }

    tracing::info!(
        mode = cfg.mode.as_str(),
        dimension = cfg.embedding.dimension,
        max_tokens = cfg.embedding.max_tokens,
        "loading Qwen3-Embedding-0.6B INT8 ONNX"
    );
    let embedder: Arc<dyn Embedder> = Arc::new(
        Qwen3OnnxEmbedder::load(cfg.embedding.to_qwen3())
            .await
            .context("loading Qwen3-Embedding-0.6B ONNX embedder")?,
    );

    tracing::info!(mode = cfg.mode.as_str(), "opening embedded HelixDB v3.9.0");
    let backend = Arc::new(
        HelixContextBackend::open(&cfg.storage, &cfg.cache, cfg.mode, embedder)
            .await
            .context("opening embedded HelixDB")?,
    );
    tracing::info!(backend = %backend.describe(), "context service ready");

    let token = std::env::var(ENV_CONTEXT_TOKEN)
        .ok()
        .filter(|t| !t.is_empty())
        .map(Arc::<str>::from);
    if token.is_none() {
        tracing::warn!(
            "{ENV_CONTEXT_TOKEN} is unset: internal context API authentication is DISABLED (dev only)"
        );
    }

    let fenced = backend.fenced_flag();
    let app = router(AppState { backend, token });

    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("binding {}", cfg.listen))?;
    tracing::info!(addr = %cfg.listen, "listening");

    let shutdown = async move {
        tokio::select! {
            _ = shutdown_signal() => {
                tracing::info!("shutdown signal received");
            }
            _ = wait_until_fenced(fenced.clone()) => {
                tracing::error!("exiting because embedded helix-db writer was fenced");
            }
        }
    };

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;

    Ok(())
}

async fn wait_until_fenced(fenced: Arc<std::sync::atomic::AtomicBool>) {
    loop {
        if fenced.load(Ordering::Acquire) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
