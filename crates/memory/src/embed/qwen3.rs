// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! In-process `Qwen3-Embedding-0.6B` INT8 ONNX embedder (`ort` + `tokenizers`).
//!
//! - Model files are pinned to one Hugging Face revision of
//!   `onnx-community/Qwen3-Embedding-0.6B-ONNX` (Apache-2.0 base model `Qwen/Qwen3-Embedding-0.6B`),
//!   verified by SHA-256, and cached locally on first use.
//! - Uses last-token (EOS) pooling, optional Matryoshka (MRL) dimension truncation (32..=1024,
//!   default 768), and L2 normalization.
//! - Guards CPU/RAM on small servers (4-8 GB RAM) by loading a single INT8 ONNX session (~600 MB
//!   weights), capping sequence length (`max_tokens`, default 1536), and bounding intra-op threads
//!   and batch sizes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::{Session, SessionInputValue};
use ort::value::{Tensor, ValueType};
use sha2::{Digest, Sha256};
use tokenizers::{
    PaddingDirection, PaddingParams, PaddingStrategy, Tokenizer, TruncationDirection,
    TruncationParams, TruncationStrategy,
};
use tokio::io::AsyncWriteExt;

use crate::embed::{Embedder, format_qwen3_query, last_token_pool, truncate_and_normalize};
use crate::{MemoryError, Result};

pub const MODEL_NAME: &str = "Qwen3-Embedding-0.6B";
pub const MODEL_REPO: &str = "onnx-community/Qwen3-Embedding-0.6B-ONNX";
/// Pinned Hugging Face commit of `onnx-community/Qwen3-Embedding-0.6B-ONNX`.
pub const MODEL_REVISION: &str = "c25a394dd583836952667c12f008335071b3f43d";
pub const NATIVE_DIMENSION: usize = 1024;
pub const MIN_DIMENSION: usize = 32;
pub const DEFAULT_DIMENSION: usize = 768;
pub const DEFAULT_MAX_TOKENS: usize = 1536;
pub const DEFAULT_BATCH_SIZE: usize = 4;
pub const DEFAULT_INTRA_THREADS: usize = 2;

/// EOS/pad token used by Qwen3-Embedding (`<|endoftext|>`).
const EOS_TOKEN: &str = "<|endoftext|>";

struct ModelFile {
    file_name: &'static str,
    url: &'static str,
    sha256: &'static str,
}

const MODEL_FILES: [ModelFile; 2] = [
    ModelFile {
        file_name: "model_int8.onnx",
        url: "https://huggingface.co/onnx-community/Qwen3-Embedding-0.6B-ONNX/resolve/c25a394dd583836952667c12f008335071b3f43d/onnx/model_int8.onnx",
        sha256: "6d0ea863f78b4a84afa3c7fcba1ec341572b5e28121aef77b7092b1dfdf679c7",
    },
    ModelFile {
        file_name: "tokenizer.json",
        url: "https://huggingface.co/onnx-community/Qwen3-Embedding-0.6B-ONNX/resolve/c25a394dd583836952667c12f008335071b3f43d/tokenizer.json",
        sha256: "def76fb086971c7867b829c23a26261e38d9d74e02139253b38aeb9df8b4b50a",
    },
];

/// Configuration for [`Qwen3OnnxEmbedder`].
#[derive(Debug, Clone)]
pub struct Qwen3Config {
    /// Directory where the pinned ONNX weights and tokenizer are cached.
    pub cache_dir: PathBuf,
    /// Output embedding dimension (Matryoshka truncation, `32..=1024`).
    pub dimension: usize,
    /// Hard token cap per input (bounds attention RAM/latency on CPU).
    pub max_tokens: usize,
    /// Maximum texts per ONNX forward pass.
    pub batch_size: usize,
    /// ONNX Runtime intra-op CPU threads.
    pub intra_threads: usize,
}

impl Qwen3Config {
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            dimension: DEFAULT_DIMENSION,
            max_tokens: DEFAULT_MAX_TOKENS,
            batch_size: DEFAULT_BATCH_SIZE,
            intra_threads: DEFAULT_INTRA_THREADS,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if !(MIN_DIMENSION..=NATIVE_DIMENSION).contains(&self.dimension) {
            return Err(MemoryError::Model(format!(
                "Qwen3-Embedding-0.6B dimension must be in {MIN_DIMENSION}..={NATIVE_DIMENSION}, got {}",
                self.dimension
            )));
        }
        if self.max_tokens < 8 {
            return Err(MemoryError::Model(format!(
                "max_tokens must be at least 8, got {}",
                self.max_tokens
            )));
        }
        if self.batch_size == 0 {
            return Err(MemoryError::Model("batch_size must be at least 1".into()));
        }
        if self.intra_threads == 0 {
            return Err(MemoryError::Model(
                "intra_threads must be at least 1".into(),
            ));
        }
        Ok(())
    }
}

struct LoadedModel {
    session: Session,
    tokenizer: Tokenizer,
    eos_id: u32,
}

/// In-process `Qwen3-Embedding-0.6B` INT8 ONNX embedder.
pub struct Qwen3OnnxEmbedder {
    cfg: Qwen3Config,
    /// One loaded session (~600 MB weights) serialized behind a mutex so concurrent requests never
    /// duplicate model memory or over-subscribe CPU cores.
    model: Arc<Mutex<LoadedModel>>,
}

impl Qwen3OnnxEmbedder {
    /// Downloads (if missing or hash-mismatched) and loads the pinned INT8 ONNX model.
    pub async fn load(cfg: Qwen3Config) -> Result<Self> {
        cfg.validate()?;
        let model_dir = cfg.cache_dir.join("qwen3-embedding-0.6b");
        ensure_model(&model_dir).await?;
        let onnx_path = model_dir.join("model_int8.onnx");
        let tokenizer_path = model_dir.join("tokenizer.json");
        let intra_threads = cfg.intra_threads;
        let max_tokens = cfg.max_tokens;

        let loaded = tokio::task::spawn_blocking(move || -> Result<LoadedModel> {
            let mut tokenizer = Tokenizer::from_file(&tokenizer_path)
                .map_err(|e| MemoryError::Model(format!("loading tokenizer: {e}")))?;
            let eos_id = tokenizer.token_to_id(EOS_TOKEN).ok_or_else(|| {
                MemoryError::Model(format!("tokenizer is missing `{EOS_TOKEN}` token"))
            })?;
            // Reserve 1 slot for the appended EOS token so last-token pooling always reads EOS.
            let _ = tokenizer.with_truncation(Some(TruncationParams {
                max_length: max_tokens.saturating_sub(1).max(1),
                strategy: TruncationStrategy::LongestFirst,
                stride: 0,
                direction: TruncationDirection::Right,
            }));
            tokenizer.with_padding(Some(PaddingParams {
                strategy: PaddingStrategy::BatchLongest,
                direction: PaddingDirection::Right,
                pad_to_multiple_of: None,
                pad_id: eos_id,
                pad_type_id: 0,
                pad_token: EOS_TOKEN.to_owned(),
            }));

            let session = Session::builder()
                .map_err(|e| MemoryError::Model(format!("ort session builder: {e}")))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| MemoryError::Model(format!("ort optimization level: {e}")))?
                .with_intra_threads(intra_threads)
                .map_err(|e| MemoryError::Model(format!("ort intra threads: {e}")))?
                .commit_from_file(&onnx_path)
                .map_err(|e| MemoryError::Model(format!("loading onnx model: {e}")))?;

            Ok(LoadedModel {
                session,
                tokenizer,
                eos_id,
            })
        })
        .await
        .map_err(|e| MemoryError::Model(format!("loading task failed: {e}")))??;

        Ok(Self {
            cfg,
            model: Arc::new(Mutex::new(loaded)),
        })
    }

    async fn embed_raw(&self, inputs: Vec<String>) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let batch_size = self.cfg.batch_size;
        let target_dim = self.cfg.dimension;
        let max_tokens = self.cfg.max_tokens;
        let mut all = Vec::with_capacity(inputs.len());

        for chunk in inputs.chunks(batch_size) {
            let chunk_owned: Vec<String> = chunk.to_vec();
            let model = self.model.clone();
            let vecs = tokio::task::spawn_blocking(move || {
                let mut guard = model.lock().unwrap_or_else(|e| e.into_inner());
                run_batch(&mut guard, &chunk_owned, target_dim, max_tokens)
            })
            .await
            .map_err(|e| MemoryError::Model(format!("embedding task failed: {e}")))??;
            all.extend(vecs);
        }
        Ok(all)
    }
}

fn run_batch(
    loaded: &mut LoadedModel,
    texts: &[String],
    target_dim: usize,
    max_tokens: usize,
) -> Result<Vec<Vec<f32>>> {
    // Encode each text individually without padding, append EOS if missing, then pad the batch.
    let mut seqs: Vec<Vec<u32>> = Vec::with_capacity(texts.len());
    let mut max_len = 1usize;
    for text in texts {
        let encoding = loaded
            .tokenizer
            .encode(text.as_str(), true)
            .map_err(|e| MemoryError::Model(format!("tokenizing input: {e}")))?;
        let mut ids: Vec<u32> = encoding
            .get_ids()
            .iter()
            .copied()
            .take(max_tokens.saturating_sub(1).max(1))
            .collect();
        if ids.last().copied() != Some(loaded.eos_id) {
            ids.push(loaded.eos_id);
        }
        max_len = max_len.max(ids.len());
        seqs.push(ids);
    }

    let batch = seqs.len();
    let mut input_ids = vec![i64::from(loaded.eos_id); batch * max_len];
    let mut attention_mask = vec![0_i64; batch * max_len];
    let mut position_ids = vec![0_i64; batch * max_len];
    for (row, ids) in seqs.iter().enumerate() {
        let base = row * max_len;
        for (col, &id) in ids.iter().enumerate() {
            input_ids[base + col] = i64::from(id);
            attention_mask[base + col] = 1;
            position_ids[base + col] = col as i64;
        }
    }

    let ids_tensor = Tensor::from_array(([batch, max_len], input_ids))
        .map_err(|e| MemoryError::Model(format!("building input_ids tensor: {e}")))?;
    let mask_tensor = Tensor::from_array(([batch, max_len], attention_mask.clone()))
        .map_err(|e| MemoryError::Model(format!("building attention_mask tensor: {e}")))?;
    let pos_tensor = Tensor::from_array(([batch, max_len], position_ids))
        .map_err(|e| MemoryError::Model(format!("building position_ids tensor: {e}")))?;

    let mut kv_specs: Vec<(String, usize, usize)> = Vec::new();
    let mut wants_position_ids = false;
    for input in &loaded.session.inputs {
        if input.name == "position_ids" {
            wants_position_ids = true;
        } else if input.name.starts_with("past_key_values.") {
            let (kv_heads, head_dim) = match &input.input_type {
                ValueType::Tensor { shape, .. } if shape.len() == 4 => (
                    usize::try_from(shape[1]).unwrap_or(8),
                    usize::try_from(shape[3]).unwrap_or(128),
                ),
                _ => (8, 128),
            };
            kv_specs.push((input.name.clone(), kv_heads, head_dim));
        }
    }

    let mut feed: Vec<(String, SessionInputValue<'_>)> = Vec::with_capacity(3 + kv_specs.len());
    feed.push(("input_ids".to_owned(), ids_tensor.into()));
    feed.push(("attention_mask".to_owned(), mask_tensor.into()));
    if wants_position_ids {
        feed.push(("position_ids".to_owned(), pos_tensor.into()));
    }
    let allocator = loaded.session.allocator();
    for (name, kv_heads, head_dim) in kv_specs {
        let empty = Tensor::<f32>::new(allocator, [batch, kv_heads, 0usize, head_dim])
            .map_err(|e| MemoryError::Model(format!("building {name} tensor: {e}")))?;
        feed.push((name, empty.into()));
    }

    let outputs = loaded
        .session
        .run(feed)
        .map_err(|e| MemoryError::Model(format!("ort inference failed: {e}")))?;

    let hidden_val = outputs
        .get("last_hidden_state")
        .or_else(|| (outputs.len() > 0).then(|| &outputs[0]))
        .ok_or_else(|| MemoryError::Model("onnx model returned no outputs".into()))?;

    let (shape, data) = hidden_val
        .try_extract_tensor::<f32>()
        .map_err(|e| MemoryError::Model(format!("extracting last_hidden_state: {e}")))?;

    if shape.len() != 3 {
        return Err(MemoryError::Model(format!(
            "expected 3D last_hidden_state, got shape {shape:?}"
        )));
    }
    let out_batch = usize::try_from(shape[0])
        .map_err(|_| MemoryError::Model("negative batch dimension".into()))?;
    let out_seq = usize::try_from(shape[1])
        .map_err(|_| MemoryError::Model("negative sequence dimension".into()))?;
    let hidden_dim = usize::try_from(shape[2])
        .map_err(|_| MemoryError::Model("negative hidden dimension".into()))?;

    let pooled = last_token_pool(data, out_batch, out_seq, hidden_dim, &attention_mask)?;
    pooled
        .iter()
        .map(|v| truncate_and_normalize(v, target_dim))
        .collect()
}

#[async_trait]
impl Embedder for Qwen3OnnxEmbedder {
    fn describe(&self) -> String {
        format!(
            "{MODEL_NAME} INT8 ONNX ({}d MRL, max {} tok, rev {})",
            self.cfg.dimension,
            self.cfg.max_tokens,
            &MODEL_REVISION[..8]
        )
    }

    fn model_name(&self) -> &str {
        MODEL_NAME
    }

    fn dimension(&self) -> usize {
        self.cfg.dimension
    }

    async fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let owned: Vec<String> = texts.iter().map(|s| (*s).to_owned()).collect();
        self.embed_raw(owned).await
    }

    async fn embed_query(&self, query: &str, instruction: Option<&str>) -> Result<Vec<f32>> {
        let formatted = format_qwen3_query(query, instruction);
        let mut out = self.embed_raw(vec![formatted]).await?;
        out.pop()
            .ok_or_else(|| MemoryError::Model("embedder returned no query vector".into()))
    }
}

async fn ensure_model(dir: &Path) -> Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    for file in &MODEL_FILES {
        let path = dir.join(file.file_name);
        if path.is_file() && sha256_file(&path).await? == file.sha256 {
            continue;
        }
        tracing::info!(
            file = file.file_name,
            dir = %dir.display(),
            "downloading Qwen3-Embedding-0.6B ONNX file"
        );
        download(file, &path).await?;
    }
    Ok(())
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

async fn sha256_file(path: &Path) -> Result<String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || -> Result<String> {
        use std::io::Read;
        let mut f = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex_digest(&hasher.finalize()))
    })
    .await
    .map_err(|e| MemoryError::Model(format!("hashing task failed: {e}")))?
}

async fn remove_if_exists(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

async fn download(file: &ModelFile, dest: &Path) -> Result<()> {
    let model_err = |e: &dyn std::fmt::Display| MemoryError::Model(format!("{}: {e}", file.url));
    let client = reqwest::Client::builder()
        .user_agent("valerie-memory")
        .build()
        .map_err(|e| model_err(&e))?;
    let resp = client
        .get(file.url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| model_err(&e))?;
    let tmp = dest.with_extension("download");
    let mut out = tokio::fs::File::create(&tmp).await?;
    let mut hasher = Sha256::new();
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| model_err(&e))?;
        hasher.update(&chunk);
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    drop(out);
    let got = hex_digest(&hasher.finalize());
    if got != file.sha256 {
        remove_if_exists(&tmp).await?;
        return Err(MemoryError::Model(format!(
            "{}: sha256 {got}, expected {}",
            file.url, file.sha256
        )));
    }
    tokio::fs::rename(&tmp, dest).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validates_dimension_and_limits() {
        let ok = Qwen3Config::new("/tmp/models");
        assert!(ok.validate().is_ok());

        let mut bad = ok.clone();
        bad.dimension = 16;
        assert!(bad.validate().is_err());

        let mut bad = ok.clone();
        bad.dimension = 2048;
        assert!(bad.validate().is_err());

        let mut bad = ok.clone();
        bad.max_tokens = 4;
        assert!(bad.validate().is_err());
    }
}
