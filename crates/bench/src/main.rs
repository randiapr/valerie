// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! `valerie-bench`: benchmarks for valerie's long-term memory.
//!
//! ```sh
//! valerie-bench locomo --retrieval-only                       # recall@k, no LLM
//! valerie-bench locomo --model anthropic/claude-sonnet-5-5    # RAG over dialogs, top-5
//! valerie-bench locomo --model openai/gpt-5.5 --context full  # whole conversation
//! valerie-bench locomo --model google/gemini-3-pro --source observation --top-k 10
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;
use valerie_bench::locomo::prompt::Source;
use valerie_bench::locomo::run::{self, ContextMode, Options};
use valerie_memory::{MemoryBackend, RecallMode};

#[derive(Debug, Parser)]
#[command(name = "valerie-bench", version, about = "valerie memory benchmarks")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// LoCoMo long-term conversational memory QA, scored with the official F1.
    Locomo(LocomoArgs),
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Backend {
    /// Dedicated `valerie-context` service (embedded HelixDB v3.10.0 + Qwen3-Embedding-0.6B).
    Context,
    /// In-memory word-overlap backend (no external service or embeddings; for quick local checks).
    Keyword,
}

#[derive(Debug, clap::Args)]
struct LocomoArgs {
    /// `locomo10.json` (`just locomo-data` downloads the pinned copy).
    #[arg(long, default_value = "data/locomo/locomo10.json")]
    data: PathBuf,
    /// `vendor/model`: anthropic/…, openai/…, google/…, chatgpt/…, or any vendor in rig's
    /// catalog. The vendor's key comes from its env var (ANTHROPIC_API_KEY,
    /// OPENAI_API_KEY, GEMINI_API_KEY, CHATGPT_ACCESS_TOKEN).
    #[arg(long, short)]
    model: Option<String>,
    #[arg(long, value_enum, default_value_t = ContextMode::Rag)]
    context: ContextMode,
    /// What the memory indexes (rag only).
    #[arg(long, value_enum, default_value_t = Source::Dialog)]
    source: Source,
    #[arg(long, value_enum, default_value_t = Backend::Context)]
    memory: Backend,
    /// lexical, semantic or hybrid.
    #[arg(long, default_value_t = RecallMode::Hybrid)]
    recall: RecallMode,
    /// Items retrieved per question (the original's default is 5).
    #[arg(long, default_value_t = 5)]
    top_k: usize,
    /// Base URL of `valerie-context` when `--memory context` is selected.
    #[arg(
        long,
        env = "VALERIE_CONTEXT_URL",
        default_value = "http://127.0.0.1:8789"
    )]
    context_url: String,
    /// Optional bearer token for `valerie-context`.
    #[arg(long, env = "VALERIE_CONTEXT_TOKEN")]
    context_token: Option<String>,
    /// Rebuild memory even if a committed build exists.
    #[arg(long)]
    rebuild_memory: bool,
    /// Run directory (default: data/locomo/runs/<settings>). Rerunning resumes it.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Only these conversations, e.g. conv-26,conv-30.
    #[arg(long, value_delimiter = ',')]
    samples: Vec<String>,
    /// Only these categories: 1 multi-hop, 2 temporal, 3 open-domain, 4 single-hop,
    /// 5 adversarial.
    #[arg(long, value_delimiter = ',', default_values_t = [1u8, 2, 3, 4, 5])]
    categories: Vec<u8>,
    /// At most this many questions per conversation (for quick checks).
    #[arg(long)]
    limit: Option<usize>,
    /// Concurrent model calls.
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Answer token limit (the original uses 32; reasoning models need more).
    #[arg(long, default_value_t = 32)]
    max_tokens: u64,
    #[arg(long, default_value_t = 0.0, conflicts_with = "no_temperature")]
    temperature: f64,
    /// Send no temperature (for models that reject it).
    #[arg(long)]
    no_temperature: bool,
    /// Seeds the category-5 option order.
    #[arg(long, default_value_t = 0)]
    seed: u64,
    /// Score retrieval only (evidence recall); no model calls.
    #[arg(long)]
    retrieval_only: bool,
}

impl LocomoArgs {
    fn run_name(&self) -> String {
        let model = if self.retrieval_only {
            "retrieval".to_owned()
        } else {
            self.model
                .as_deref()
                .unwrap_or("model")
                .replace(['/', ':'], "_")
        };
        match self.context {
            ContextMode::Full => format!("{model}-full"),
            ContextMode::Rag => format!(
                "{model}-rag-{}-{}-k{}",
                self.source.as_str(),
                self.recall,
                self.top_k
            ),
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("VALERIE_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let Command::Locomo(args) = Cli::parse().command;
    for c in &args.categories {
        anyhow::ensure!((1..=5).contains(c), "category {c} is not 1-5");
    }
    let backend: Option<Arc<dyn MemoryBackend>> = match (args.context, args.memory) {
        (ContextMode::Full, _) => None,
        (ContextMode::Rag, Backend::Keyword) => {
            Some(Arc::new(valerie_memory::keyword::KeywordBackend::new()))
        }
        (ContextMode::Rag, Backend::Context) => {
            let mut cfg = valerie_memory::remote::RemoteConfig::new(args.context_url.clone());
            cfg.token = args.context_token.clone();
            Some(Arc::new(
                valerie_memory::remote::RemoteMemoryBackend::connect(cfg)
                    .await
                    .context("connecting to valerie-context")?,
            ))
        }
    };
    let out = args
        .out
        .clone()
        .unwrap_or_else(|| PathBuf::from("data/locomo/runs").join(args.run_name()));
    let opts = Options {
        data: args.data,
        out: out.clone(),
        model: args.model,
        context: args.context,
        source: args.source,
        recall: args.recall,
        top_k: args.top_k,
        rebuild_memory: args.rebuild_memory,
        samples: args.samples,
        categories: args.categories,
        limit: args.limit,
        concurrency: args.concurrency,
        max_tokens: args.max_tokens,
        temperature: (!args.no_temperature).then_some(args.temperature),
        seed: args.seed,
        retrieval_only: args.retrieval_only,
    };
    let summary = run::run(opts, backend).await?;
    print!("{}", summary.table());
    println!("results: {}", out.display());
    Ok(())
}
