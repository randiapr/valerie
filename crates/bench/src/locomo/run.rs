// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Runs LoCoMo QA: per conversation, build (or reuse) its memory, retrieve per question,
//! ask the model, score, and append one JSON line per question to `predictions.jsonl`.
//!
//! A run directory is resumable: `run.json` pins every setting that changes a prediction,
//! and questions already answered without error are skipped on the next start.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, bail};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use valerie_core::llm::{Llm, Prompt};
use valerie_memory::{MemoryBackend, MemoryRecord, MemoryStore, RecallMode, RecallQuery};
use valerie_types::Usage;

use super::data::{Dataset, LOCOMO10_SHA256, Qa, Sample};
use super::prompt::{self, Choices, Item, Source};
use super::report::Summary;
use super::score;

/// Bumped when a change to prompts, retrieval or scoring would change results.
pub const HARNESS_VERSION: &str = "locomo-1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ContextMode {
    /// The whole conversation in the prompt (the original's non-RAG baseline).
    Full,
    /// Only the top-k items retrieved from memory.
    Rag,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub data: PathBuf,
    pub out: PathBuf,
    pub model: Option<String>,
    pub context: ContextMode,
    pub source: Source,
    pub recall: RecallMode,
    pub top_k: usize,
    pub rebuild_memory: bool,
    pub samples: Vec<String>,
    pub categories: Vec<u8>,
    pub limit: Option<usize>,
    pub concurrency: usize,
    pub max_tokens: u64,
    pub temperature: Option<f64>,
    pub seed: u64,
    pub retrieval_only: bool,
}

/// Everything that changes a prediction. A run directory only ever holds one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunConfig {
    pub harness: String,
    pub dataset_sha256: String,
    pub context: ContextMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Options the model drops (e.g. `temperature` on reasoning models).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused_options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<usize>,
    pub seed: u64,
}

/// One line of `predictions.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Prediction {
    pub sample_id: String,
    pub qa_index: usize,
    pub category: u8,
    pub question: String,
    pub answer: String,
    /// The answer as scored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prediction: Option<String>,
    /// The model's reply before category-5 option mapping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub f1: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall: Option<f64>,
    /// The memory backend answered this retrieval another way than asked (see
    /// `valerie_memory::Recall::fallback`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall_fallback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Prediction {
    fn key(&self) -> (String, usize) {
        (self.sample_id.clone(), self.qa_index)
    }

    fn complete(&self, retrieval_only: bool) -> bool {
        self.error.is_none() && (retrieval_only || self.prediction.is_some())
    }
}

/// A question ready to send.
struct Job {
    qa: Qa,
    user: String,
    choices: Option<Choices>,
    context_ids: Option<Vec<String>>,
    recall_fallback: Option<String>,
}

pub async fn run(
    opts: Options,
    backend: Option<Arc<dyn MemoryBackend>>,
) -> anyhow::Result<Summary> {
    if opts.retrieval_only && opts.context != ContextMode::Rag {
        bail!("--retrieval-only needs --context rag");
    }
    if opts.context == ContextMode::Rag && backend.is_none() {
        bail!("--context rag needs a memory backend");
    }
    let started = Instant::now();
    let dataset = Dataset::load(&opts.data)?;
    if dataset.sha256 != LOCOMO10_SHA256 {
        tracing::warn!(
            sha256 = %dataset.sha256,
            "dataset differs from the pinned locomo10.json; results are not comparable"
        );
    }
    let samples = select_samples(&dataset, &opts.samples)?;

    let llm = match (&opts.model, opts.retrieval_only) {
        (_, true) => None,
        (Some(model), false) => Some(Llm::connect(model)?),
        (None, false) => bail!("--model is required (or pass --retrieval-only)"),
    };
    let base_prompt = Prompt {
        system: None,
        user: String::new(),
        temperature: opts.temperature,
        max_tokens: Some(opts.max_tokens),
    };
    let rag = opts.context == ContextMode::Rag;
    let config = RunConfig {
        harness: HARNESS_VERSION.to_owned(),
        dataset_sha256: dataset.sha256.clone(),
        context: opts.context,
        model: llm.as_ref().map(|l| l.reference().to_owned()),
        max_tokens: llm.as_ref().map(|_| opts.max_tokens),
        temperature: llm.as_ref().and(opts.temperature),
        refused_options: llm
            .as_ref()
            .map(|l| l.refused_options(&base_prompt))
            .unwrap_or_default(),
        source: rag.then_some(opts.source),
        memory: backend.as_ref().filter(|_| rag).map(|b| b.describe()),
        recall: rag.then(|| opts.recall.to_string()),
        top_k: rag.then_some(opts.top_k),
        seed: opts.seed,
    };
    for refused in &config.refused_options {
        tracing::warn!(model = ?config.model, "model drops option: {refused}");
    }
    pin_config(&opts.out, &config).await?;

    let jsonl = opts.out.join("predictions.jsonl");
    let mut existing = read_predictions(&jsonl).await?;
    let done: HashSet<(String, usize)> = existing
        .values()
        .filter(|p| p.complete(opts.retrieval_only))
        .map(Prediction::key)
        .collect();
    let out = Arc::new(Mutex::new(
        tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&jsonl)
            .await
            .with_context(|| format!("opening {}", jsonl.display()))?,
    ));

    let mut selected_keys = Vec::new();
    for sample in &samples {
        let selected: Vec<&Qa> = sample
            .qa
            .iter()
            .filter(|q| opts.categories.contains(&q.category))
            .take(opts.limit.unwrap_or(usize::MAX))
            .collect();
        selected_keys.extend(selected.iter().map(|q| (sample.sample_id.clone(), q.index)));
        let todo: Vec<&Qa> = selected
            .into_iter()
            .filter(|q| !done.contains(&(sample.sample_id.clone(), q.index)))
            .collect();
        if todo.is_empty() {
            tracing::info!(sample = %sample.sample_id, "all selected questions done");
            continue;
        }

        let jobs = if rag {
            let backend = backend.as_ref().expect("checked above");
            rag_jobs(sample, &todo, &opts, backend.as_ref()).await?
        } else {
            let context = prompt::full_context(sample);
            todo.iter()
                .map(|qa| job(sample, qa, &context, None, opts.seed))
                .collect()
        };

        let mut new = Vec::with_capacity(jobs.len());
        match &llm {
            None => {
                for job in jobs {
                    let ids = job.context_ids.unwrap_or_default();
                    let p = Prediction {
                        sample_id: sample.sample_id.clone(),
                        qa_index: job.qa.index,
                        category: job.qa.category,
                        recall: Some(score::recall(&job.qa.evidence, &ids)),
                        question: job.qa.question,
                        answer: job.qa.answer,
                        prediction: None,
                        raw: None,
                        context_ids: Some(ids),
                        recall_fallback: job.recall_fallback,
                        f1: None,
                        usage: None,
                        truncated: false,
                        error: None,
                    };
                    append(&out, &p).await?;
                    new.push(p);
                }
            }
            Some(llm) => {
                let total = jobs.len();
                let mut results = futures::stream::iter(jobs)
                    .map(|job| answer(llm, &base_prompt, &sample.sample_id, job))
                    .buffer_unordered(opts.concurrency.max(1));
                while let Some(p) = results.next().await {
                    append(&out, &p).await?;
                    if let Some(e) = &p.error {
                        tracing::warn!(sample = %p.sample_id, qa = p.qa_index, "{e}");
                    }
                    new.push(p);
                    if new.len() % 25 == 0 || new.len() == total {
                        tracing::info!(sample = %sample.sample_id, "{}/{total} answered", new.len());
                    }
                }
            }
        }
        for p in new {
            existing.insert(p.key(), p);
        }
    }

    let predictions: Vec<Prediction> = selected_keys
        .iter()
        .filter_map(|k| existing.get(k).cloned())
        .collect();
    let summary = Summary::new(config, selected_keys.len(), &predictions, started.elapsed());
    let json = serde_json::to_vec_pretty(&summary)?;
    tokio::fs::write(opts.out.join("summary.json"), json).await?;
    Ok(summary)
}

fn select_samples<'a>(dataset: &'a Dataset, ids: &[String]) -> anyhow::Result<Vec<&'a Sample>> {
    if ids.is_empty() {
        return Ok(dataset.samples.iter().collect());
    }
    ids.iter()
        .map(|id| {
            dataset
                .samples
                .iter()
                .find(|s| &s.sample_id == id)
                .with_context(|| format!("no sample `{id}` in the dataset"))
        })
        .collect()
}

fn job(
    sample: &Sample,
    qa: &Qa,
    context: &str,
    context_ids: Option<Vec<String>>,
    seed: u64,
) -> Job {
    let (question, choices) = prompt::question(qa, &sample.sample_id, seed);
    Job {
        user: prompt::user_prompt(context, &question, qa.category),
        qa: qa.clone(),
        choices,
        context_ids,
        recall_fallback: None,
    }
}

async fn rag_jobs(
    sample: &Sample,
    todo: &[&Qa],
    opts: &Options,
    backend: &dyn MemoryBackend,
) -> anyhow::Result<Vec<Job>> {
    let items = prompt::items(sample, opts.source);
    let by_key: HashMap<&str, &Item> = items.iter().map(|i| (i.key.as_str(), i)).collect();
    let namespace = format!("{}-{}", sample.sample_id, opts.source.as_str());
    let store = memory_for(backend, &namespace, &items, opts.rebuild_memory).await?;

    let mut jobs = Vec::with_capacity(todo.len());
    for qa in todo {
        let recall = store
            .recall(RecallQuery {
                text: qa.question.clone(),
                k: opts.top_k,
                mode: opts.recall,
            })
            .await
            .with_context(|| format!("recall for {} q{}", sample.sample_id, qa.index))?;
        let retrieved: Vec<&Item> = recall
            .hits
            .iter()
            .filter_map(|h| by_key.get(h.id.as_str()).copied())
            .collect();
        let ids = retrieved
            .iter()
            .flat_map(|i| i.context_ids.iter().cloned())
            .collect();
        let context = prompt::rag_context(&retrieved, opts.source);
        let mut job = job(sample, qa, &context, Some(ids), opts.seed);
        job.recall_fallback = recall.fallback;
        jobs.push(job);
    }
    let fallbacks = jobs.iter().filter(|j| j.recall_fallback.is_some()).count();
    if fallbacks > 0 {
        tracing::warn!(
            sample = %sample.sample_id,
            "{fallbacks} of {} retrievals fell back (see recall_fallback in predictions.jsonl)",
            jobs.len()
        );
    }
    Ok(jobs)
}

/// The namespace for `items`, reusing a committed build with the same record count.
async fn memory_for(
    backend: &dyn MemoryBackend,
    namespace: &str,
    items: &[Item],
    rebuild: bool,
) -> anyhow::Result<Arc<dyn MemoryStore>> {
    if !rebuild && let Some(store) = backend.open(namespace).await? {
        if store.count().await? == items.len() {
            return Ok(store);
        }
        tracing::info!(namespace, "stored memory is stale; rebuilding");
    }
    let started = Instant::now();
    let store = backend.create(namespace).await?;
    store
        .put(
            items
                .iter()
                .map(|i| MemoryRecord {
                    id: i.key.clone(),
                    text: i.text.clone(),
                    timestamp: i.timestamp,
                })
                .collect(),
        )
        .await?;
    store.commit().await?;
    tracing::info!(
        namespace,
        records = items.len(),
        secs = started.elapsed().as_secs_f32(),
        "memory built"
    );
    Ok(store)
}

async fn answer(llm: &Llm, base: &Prompt, sample_id: &str, job: Job) -> Prediction {
    let prompt = Prompt {
        user: job.user,
        ..base.clone()
    };
    let mut p = Prediction {
        sample_id: sample_id.to_owned(),
        qa_index: job.qa.index,
        category: job.qa.category,
        question: job.qa.question.clone(),
        answer: job.qa.answer.clone(),
        prediction: None,
        raw: None,
        recall: job
            .context_ids
            .as_ref()
            .map(|ids| score::recall(&job.qa.evidence, ids)),
        context_ids: job.context_ids,
        recall_fallback: job.recall_fallback,
        f1: None,
        usage: None,
        truncated: false,
        error: None,
    };
    match llm.complete(&prompt).await {
        Ok(reply) => {
            let prediction = prompt::final_answer(&reply.text, job.choices.as_ref());
            p.f1 = Some(score::score(job.qa.category, &prediction, &job.qa.answer));
            p.prediction = Some(prediction);
            p.raw = Some(reply.text);
            p.usage = Some(reply.usage);
            p.truncated = reply.truncated;
        }
        Err(e) => p.error = Some(e.to_string()),
    }
    p
}

async fn pin_config(out: &Path, config: &RunConfig) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(out).await?;
    let path = out.join("run.json");
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let pinned: RunConfig = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?;
            if &pinned != config {
                bail!(
                    "{} was written with different settings:\n  pinned: {}\n  now:    {}\n\
                     use another --out to compare settings",
                    path.display(),
                    serde_json::to_string(&pinned)?,
                    serde_json::to_string(config)?
                );
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tokio::fs::write(&path, serde_json::to_vec_pretty(config)?).await?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Later lines win, so a retried question replaces its earlier error.
async fn read_predictions(path: &Path) -> anyhow::Result<HashMap<(String, usize), Prediction>> {
    let text = match tokio::fs::read_to_string(path).await {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = HashMap::new();
    for (n, line) in text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        match serde_json::from_str::<Prediction>(line) {
            Ok(p) => {
                out.insert(p.key(), p);
            }
            // A run killed mid-write can leave a partial last line.
            Err(e) => tracing::warn!(
                "{}:{}: skipping unreadable line: {e}",
                path.display(),
                n + 1
            ),
        }
    }
    Ok(out)
}

async fn append(out: &Mutex<tokio::fs::File>, p: &Prediction) -> anyhow::Result<()> {
    let mut line = serde_json::to_vec(p)?;
    line.push(b'\n');
    let mut f = out.lock().await;
    f.write_all(&line).await?;
    f.flush().await?;
    Ok(())
}
