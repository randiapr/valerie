// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;
use std::sync::Arc;

use std::io::BufRead;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use valerie_backend::auth::{AuthStore, InitAdminOutcome, LoginLimiter};
use valerie_backend::config::{
    AgentConfig, Config, DEFAULT_ADMIN_NAME, ENV_ADMIN_EMAIL, ENV_ADMIN_NAME, ENV_ADMIN_PASSWORD,
    ENV_API_TOKEN, ENV_ORG_NAME, ENV_ORG_SLUG, InitAdminEnv, InitOrgEnv, MemoryBackendKind,
    MemoryConfig,
};
use valerie_backend::gateway::{Gateway, LlmConfig, LlmSettingsStore, MasterKeyRing};
use valerie_backend::memory::MemoryService;
use valerie_backend::runner::{Executor, RemoteExecutor, RigExecutor, RunManager, RunnerConfig};
use valerie_backend::state::AppState;
use valerie_backend::storage::{self, RunStore};
use valerie_compression::Compressor;
use valerie_core::{Rtk, Vendor};
use valerie_types::{LlmStoredKeyState, Role, SdlcRole};

#[derive(Debug, Parser)]
#[command(name = "valerie-backend", version, about = "valerie backend server")]
struct Args {
    /// TOML config file. Without one, storage is in-memory (data lost on restart).
    #[arg(long, short, env = "VALERIE_CONFIG", global = true)]
    config: Option<PathBuf>,
    /// Without a command, serve.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Manage built-in accounts (people who sign in with `valerie login`).
    Users {
        #[command(subcommand)]
        command: UsersCommand,
    },
    /// Manage users' CLI tokens.
    Tokens {
        #[command(subcommand)]
        command: TokensCommand,
    },
    /// Inspect, rotate, or reset encrypted LLM provider settings in `<warehouse>/settings/llm.json`.
    Llm {
        #[command(subcommand)]
        command: LlmCommand,
    },
}

#[derive(Debug, Subcommand)]
enum UsersCommand {
    /// Create an account. The password is asked for (hidden), or read from stdin.
    Add {
        email: String,
        #[arg(long)]
        name: String,
        /// RBAC role (`admin`, `head`, `lead`, or `member`).
        #[arg(long, default_value = "member")]
        role: Role,
        /// Core SDLC Role (`architect`, `developer`, `reviewer`, `security`, `qa`, or `devops`).
        #[arg(long, default_value = "developer")]
        sdlc_role: SdlcRole,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Create an initial admin account (and optional organization) if not already present (idempotent).
    InitAdmin {
        #[arg(long, env = ENV_ADMIN_EMAIL)]
        email: String,
        #[arg(long, env = ENV_ADMIN_NAME, default_value = DEFAULT_ADMIN_NAME)]
        name: String,
        #[arg(long, env = ENV_ORG_NAME)]
        org_name: Option<String>,
        #[arg(long, env = ENV_ORG_SLUG)]
        org_slug: Option<String>,
        #[arg(long)]
        password_stdin: bool,
    },
    List,
    /// Update an account's RBAC role (`admin`, `head`, `lead`, or `member`).
    SetRole {
        email: String,
        role: Role,
    },
    /// Update an account's Core SDLC Role (`architect`, `developer`, `reviewer`, `security`, `qa`, or `devops`).
    SetSdlcRole {
        email: String,
        sdlc_role: SdlcRole,
    },
    /// Block sign-in and revoke the user's tokens.
    Disable {
        email: String,
    },
    Enable {
        email: String,
    },
    /// Set a new password; revokes the user's tokens.
    ResetPassword {
        email: String,
        #[arg(long)]
        password_stdin: bool,
    },
}

#[derive(Debug, Subcommand)]
enum TokensCommand {
    List {
        email: String,
    },
    /// Revoke all of a user's tokens (logs every device out).
    Revoke {
        email: String,
    },
}

#[derive(Debug, Subcommand)]
enum LlmCommand {
    /// Inspect persisted LLM provider settings, master key fingerprint, and stored key health.
    Status,
    /// Re-encrypt stored provider API keys under the current `VALERIE_LLM_MASTER_KEY`
    /// (reading old keys via `VALERIE_LLM_MASTER_KEY_PREVIOUS` during key rotation).
    RotateKey,
    /// Clear stored encrypted provider API keys from `<warehouse>/settings/llm.json` while
    /// preserving upstreams and gateway policy (break-glass recovery for lost/compromised keys).
    ResetKeys,
}

fn read_password(from_stdin: bool) -> anyhow::Result<String> {
    if from_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
    }
    let first = rpassword::prompt_password("Password: ")?;
    let again = rpassword::prompt_password("Repeat password: ")?;
    if first != again {
        bail!("the passwords don't match");
    }
    Ok(first)
}

async fn admin(cfg: &Config, command: Command) -> anyhow::Result<()> {
    if matches!(cfg.storage.catalog, storage::CatalogConfig::Memory) {
        bail!(
            "storage.catalog = memory has no persistent store; \
             pass --config with `[storage] catalog = \"s3\"` (RustFS)"
        );
    }
    for warning in cfg.warnings() {
        tracing::warn!("{warning}");
    }
    if let Command::Llm { command } = command {
        let key_ring = MasterKeyRing::from_env().context("reading LLM master key env vars")?;
        let settings = LlmSettingsStore::open(&cfg.storage.catalog, key_ring)
            .context("opening the LLM settings store")?;
        match command {
            LlmCommand::Status => {
                let ring = settings.key_ring();
                println!(
                    "master key: {}",
                    ring.primary_kid().map_or_else(
                        || "not set".to_owned(),
                        |kid| format!("configured (kid={kid})")
                    )
                );
                println!(
                    "previous key: {}",
                    if ring.has_previous() {
                        "configured"
                    } else {
                        "not set"
                    }
                );
                match settings.load().await? {
                    None => println!("stored settings: none (defaults in effect)"),
                    Some(loaded) => {
                        println!(
                            "anthropic: {}  stored_key={:?}  hint={}  kid={}",
                            loaded.cfg.upstream,
                            loaded.anthropic_key.state,
                            loaded.anthropic_key.hint.as_deref().unwrap_or("-"),
                            loaded.anthropic_key.key_id.as_deref().unwrap_or("-")
                        );
                        println!(
                            "google:    {}  stored_key={:?}  hint={}  kid={}",
                            loaded.cfg.google_upstream,
                            loaded.google_key.state,
                            loaded.google_key.hint.as_deref().unwrap_or("-"),
                            loaded.google_key.key_id.as_deref().unwrap_or("-")
                        );
                        println!("allowed_models: {}", loaded.cfg.allowed_models.join(", "));
                        println!("max_tokens_cap: {}", loaded.cfg.max_tokens_cap);
                        println!(
                            "session_idle_timeout_secs: {}",
                            loaded.cfg.session_idle_timeout_secs
                        );
                        if loaded.anthropic_key.state == LlmStoredKeyState::NeedsRotation
                            || loaded.google_key.state == LlmStoredKeyState::NeedsRotation
                        {
                            println!(
                                "action required: run `valerie-backend llm rotate-key` to re-encrypt \
                                 stored keys under the primary master key"
                            );
                        }
                    }
                }
            }
            LlmCommand::RotateKey => {
                let report = settings.reencrypt(Some("cli".into())).await?;
                println!(
                    "re-encrypted {} stored API key(s) with kid={}",
                    report.reencrypted_count,
                    settings.key_ring().primary_kid().as_deref().unwrap_or("-")
                );
            }
            LlmCommand::ResetKeys => {
                let report = settings.reset_keys(Some("cli".into())).await?;
                if report.existed {
                    println!(
                        "cleared {} stored API key(s) from <warehouse>/settings/llm.json \
                         (upstreams and gateway policy preserved)",
                        report.cleared_count
                    );
                } else {
                    println!("no persisted LLM settings found (nothing to clear)");
                }
            }
        }
        return Ok(());
    }
    let auth = AuthStore::open(&cfg.storage.catalog)
        .await
        .context("opening the account store")?;
    match command {
        Command::Llm { .. } => unreachable!(),
        Command::Users { command } => match command {
            UsersCommand::Add {
                email,
                name,
                role,
                sdlc_role,
                password_stdin,
            } => {
                let user = auth
                    .add_user_with_roles(
                        &email,
                        &name,
                        &read_password(password_stdin)?,
                        role,
                        sdlc_role,
                    )
                    .await?;
                println!(
                    "created {} ({}, {}, {})",
                    user.email, user.name, user.role, user.sdlc_role
                );
            }
            UsersCommand::InitAdmin {
                email,
                name,
                org_name,
                org_slug,
                password_stdin,
            } => {
                if let Some(org_name) = org_name.as_deref().map(str::trim).filter(|s| !s.is_empty())
                {
                    let (org, created) = auth
                        .init_organization(org_name, org_slug.as_deref())
                        .await?;
                    if created {
                        println!("created organization {} ({})", org.name, org.slug);
                    } else {
                        println!(
                            "organization {} ({}) already exists (unchanged)",
                            org.name, org.slug
                        );
                    }
                }
                let password = if password_stdin {
                    read_password(true)?
                } else if let Some(env_pw) = std::env::var(ENV_ADMIN_PASSWORD)
                    .ok()
                    .filter(|s| !s.is_empty())
                {
                    env_pw
                } else {
                    read_password(false)?
                };
                match auth.init_admin(&email, &name, &password).await? {
                    InitAdminOutcome::Created(user) => {
                        println!("created admin {} ({})", user.email, user.name);
                    }
                    InitAdminOutcome::AlreadyExists(user) => {
                        println!(
                            "admin {} already exists ({}, unchanged)",
                            user.email, user.role
                        );
                    }
                }
            }
            UsersCommand::List => {
                for u in auth.list_users().await? {
                    let state = if u.disabled { "disabled" } else { "active" };
                    println!(
                        "{:<40} {:<8} {:<10} {:<8} {}",
                        u.email, u.role, u.sdlc_role, state, u.name
                    );
                }
            }
            UsersCommand::SetRole { email, role } => found(
                auth.set_role(&email, role).await?,
                &email,
                &format!("role set to {role}"),
            )?,
            UsersCommand::SetSdlcRole { email, sdlc_role } => found(
                auth.set_sdlc_role(&email, sdlc_role).await?,
                &email,
                &format!("SDLC role set to {sdlc_role}"),
            )?,
            UsersCommand::Disable { email } => {
                found(auth.set_disabled(&email, true).await?, &email, "disabled")?
            }
            UsersCommand::Enable { email } => {
                found(auth.set_disabled(&email, false).await?, &email, "enabled")?
            }
            UsersCommand::ResetPassword {
                email,
                password_stdin,
            } => found(
                auth.set_password(&email, &read_password(password_stdin)?)
                    .await?,
                &email,
                "password reset; its tokens are revoked",
            )?,
        },
        Command::Tokens { command } => match command {
            TokensCommand::List { email } => {
                for t in auth.list_tokens(&email).await? {
                    println!(
                        "{:<24} created {}  expires {}  last used {}{}",
                        t.label,
                        t.created_at.strftime("%Y-%m-%d"),
                        t.expires_at.strftime("%Y-%m-%d"),
                        t.last_used_at.map_or("never".to_owned(), |d| d
                            .strftime("%Y-%m-%d %H:%M")
                            .to_string()),
                        if t.revoked { "  (revoked)" } else { "" }
                    );
                }
            }
            TokensCommand::Revoke { email } => {
                println!("revoked {} tokens", auth.revoke_user_tokens(&email).await?);
            }
        },
    }
    Ok(())
}

fn found(ok: bool, email: &str, what: &str) -> anyhow::Result<()> {
    if !ok {
        bail!("no account for {email}");
    }
    println!("{email}: {what}");
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let cfg = Config::load(args.config.as_deref())?;
    if let Some(command) = args.command {
        return admin(&cfg, command).await;
    }
    std::fs::create_dir_all(&cfg.data_dir)
        .with_context(|| format!("creating data dir {}", cfg.data_dir.display()))?;
    let data_dir = cfg.data_dir.canonicalize()?;

    if matches!(cfg.storage.catalog, storage::CatalogConfig::Memory) {
        tracing::warn!("storage.catalog = memory: runs and accounts are lost on restart");
    }
    for warning in cfg.warnings() {
        tracing::warn!("{warning}");
    }

    let auth = Arc::new(
        AuthStore::open(&cfg.storage.catalog)
            .await
            .context("opening the account store")?,
    );
    if let Some(org_env) = InitOrgEnv::from_env() {
        let (org, created) = auth
            .init_organization(&org_env.name, org_env.slug.as_deref())
            .await
            .context("initializing organization")?;
        if created {
            tracing::info!(
                organization = %org.name,
                slug = %org.slug,
                "created organization"
            );
        } else {
            tracing::info!(
                organization = %org.name,
                slug = %org.slug,
                "organization already exists"
            );
        }
    }
    if let Some(init) = InitAdminEnv::from_env()? {
        match auth
            .init_admin(&init.email, &init.name, &init.password)
            .await
            .context("initializing admin account")?
        {
            InitAdminOutcome::Created(user) => {
                tracing::info!(
                    email = %user.email,
                    name = %user.name,
                    "created initial admin account"
                );
            }
            InitAdminOutcome::AlreadyExists(user) => {
                tracing::info!(email = %user.email, "initial admin account already exists");
            }
        }
    }
    let api_token = std::env::var(ENV_API_TOKEN).ok().filter(|t| !t.is_empty());
    if api_token.is_none() && !auth.has_users().await? {
        tracing::warn!(
            "no {ENV_API_TOKEN} and no accounts: API authentication is DISABLED \
             (set {ENV_ADMIN_EMAIL}/{ENV_ADMIN_PASSWORD}, use the dashboard setup screen, \
             or run `valerie-backend users init-admin`)"
        );
    }

    let executor: Arc<dyn Executor> = if let Some(runner_url) = cfg.agent.resolved_runner_url() {
        tracing::info!(runner_url = %runner_url, "server-side runs delegated to decoupled valerie-runner");
        Arc::new(
            RemoteExecutor::new(runner_url, AgentConfig::resolved_runner_token())
                .context("building remote runner client")?,
        )
    } else {
        let rtk = Rtk::detect(cfg.rtk_path.clone());
        match rtk.version().await {
            Some(v) => tracing::info!(version = %v, "rtk found"),
            None => tracing::warn!("rtk not found: shell output will not be compacted"),
        }
        Arc::new(RigExecutor { rtk })
    };

    let (storage, store) = storage::open_parts(&cfg.storage)
        .await
        .context("opening storage")?;
    let compressor = Arc::new(
        Compressor::start(&storage, cfg.compression.clone())
            .await
            .context("starting the compression engine")?,
    );
    let runs = Arc::new(RunManager::new(
        store.clone() as Arc<dyn RunStore>,
        executor,
        RunnerConfig {
            data_dir,
            model: cfg.agent.model.clone(),
            max_turns: cfg.agent.max_turns,
            max_concurrent_runs: cfg.agent.max_concurrent_runs,
        },
    ));
    let llm_key_ring = MasterKeyRing::from_env().context("reading LLM master key env vars")?;
    let llm_settings = LlmSettingsStore::open(&cfg.storage.catalog, llm_key_ring)
        .context("opening the LLM settings store")?;
    let llm = Arc::new(
        Gateway::new(
            LlmConfig::default(),
            std::env::var("ANTHROPIC_API_KEY").ok(),
        )
        .with_google_key(std::env::var("GEMINI_API_KEY").ok())
        .with_settings_store(llm_settings)
        .with_live(runs.clone())
        .with_compressor(compressor.clone()),
    );
    match llm
        .load_persisted()
        .await
        .context("loading LLM provider settings")?
    {
        true => tracing::info!(
            anthropic_upstream = %llm.upstream(),
            google_upstream = %llm.google_upstream(),
            "loaded persisted LLM provider settings"
        ),
        false => tracing::info!(
            anthropic_upstream = %llm.upstream(),
            google_upstream = %llm.google_upstream(),
            "no persisted LLM provider settings yet; using defaults"
        ),
    }
    if !llm.serves(Vendor::Anthropic) && !llm.serves(Vendor::Google) {
        tracing::warn!(
            "no LLM provider API key configured (configure in the dashboard LLM Provider menu \
             or set ANTHROPIC_API_KEY / GEMINI_API_KEY): the model gateway answers 503"
        );
    }
    if compressor.enabled() {
        tracing::info!(
            upstream = %llm.upstream(),
            min_tokens = cfg.compression.floor(),
            "model gateway compresses tool output"
        );
    } else {
        tracing::warn!(
            upstream = %llm.upstream(),
            "compression is off: tool output goes upstream unchanged"
        );
    }
    match llm.resume_open(store.as_ref()).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(sessions = n, "resumed open CLI sessions"),
        Err(e) => tracing::error!(error = %e, "resuming open CLI sessions failed"),
    }
    // Close sessions whose CLI went away without finishing (killed, lost its connection).
    {
        let (llm, store) = (llm.clone(), store.clone());
        tokio::spawn(async move {
            loop {
                // Re-read dynamically so admin changes to `session_idle_timeout_secs` apply live.
                let timeout = llm.idle_timeout();
                let every = (timeout / 4).clamp(
                    std::time::Duration::from_secs(1),
                    std::time::Duration::from_secs(60),
                );
                tokio::time::sleep(every).await;
                llm.reap_idle(llm.idle_timeout(), store.as_ref()).await;
            }
        });
    }
    let memory = start_memory(&cfg, store.clone())?;
    let state = AppState {
        store: store.clone(),
        runs: runs.clone(),
        llm,
        auth,
        login: Arc::new(LoginLimiter::default()),
        memory: memory.clone(),
        api_token: api_token.map(Arc::from),
    };
    let app = valerie_backend::api::router(state, cfg.dashboard_dir.as_deref());

    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("binding {}", cfg.listen))?;
    tracing::info!(addr = %cfg.listen, "listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    tracing::info!(
        active = runs.active_count(),
        "shutting down; cancelling active runs"
    );
    runs.cancel_all();
    // Give run tasks a moment to record their final status before the last flush.
    for _ in 0..50 {
        if runs.active_count() == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // CLI sessions stay open across a restart; keep the events they uploaded.
    runs.suspend_sessions().await;
    if memory.pending() > 0 {
        tracing::info!(namespaces = memory.pending(), "committing long-term memory");
        memory.commit_all().await;
    }
    if let Err(e) = compressor.shutdown().await {
        tracing::error!(error = %e, "flushing compressed-block records failed");
    }
    store.shutdown().await.context("final flush")?;
    Ok(())
}

/// Long-term memory, loaded in the background so the API binds immediately; sessions work without
/// memory until it is ready.
fn start_memory(cfg: &Config, store: Arc<dyn RunStore>) -> anyhow::Result<Arc<MemoryService>> {
    if !cfg.memory.enabled {
        tracing::info!("long-term memory is off ([memory] enabled = false)");
        return Ok(Arc::new(MemoryService::disabled()));
    }

    match cfg.memory.resolved_backend() {
        MemoryBackendKind::Keyword => {
            let backend = Arc::new(valerie_memory::keyword::KeywordBackend::new());
            tracing::info!(backend = %valerie_memory::MemoryBackend::describe(backend.as_ref()), "long-term memory ready");
            Ok(Arc::new(
                MemoryService::ready(backend, cfg.memory.recall_k).with_store(store),
            ))
        }
        MemoryBackendKind::Context => {
            let write_url = cfg.memory.resolved_context_url().ok_or_else(|| {
                anyhow::anyhow!(
                    "[memory] backend = \"context\" requires `context_url` or VALERIE_CONTEXT_URL"
                )
            })?;
            let read_url = cfg.memory.resolved_context_read_url();
            let token = MemoryConfig::resolved_context_token();
            let timeout_secs = cfg.memory.context_timeout_secs;
            let memory = Arc::new(MemoryService::starting(cfg.memory.recall_k).with_store(store));
            let mem = memory.clone();
            tokio::spawn(async move {
                let remote_cfg = valerie_memory::remote::RemoteConfig {
                    write_url: write_url.clone(),
                    read_url: read_url.clone(),
                    token,
                    timeout_secs,
                };
                // Retry briefly on startup while `valerie-context` finishes loading Qwen3 ONNX.
                let mut last_err = None;
                for attempt in 1..=12 {
                    match valerie_memory::remote::RemoteMemoryBackend::connect(remote_cfg.clone())
                        .await
                    {
                        Ok(backend) => {
                            use valerie_memory::MemoryBackend;
                            tracing::info!(
                                backend = %backend.describe(),
                                write_url = %write_url,
                                read_url = read_url.as_deref().unwrap_or(&write_url),
                                "long-term memory ready (decoupled valerie-context)"
                            );
                            let backend = Arc::new(backend);
                            mem.set_context_graph(backend.clone());
                            mem.set_ready(backend);
                            return;
                        }
                        Err(e) => {
                            tracing::warn!(
                                attempt,
                                write_url = %write_url,
                                error = %e,
                                "waiting for valerie-context"
                            );
                            last_err = Some(e);
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                    }
                }
                if let Some(e) = last_err {
                    tracing::error!(
                        error = %e,
                        "long-term memory failed to connect to valerie-context; sessions run without it"
                    );
                    mem.set_failed(e.to_string());
                }
            });
            Ok(memory)
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = term => {},
    }
}
