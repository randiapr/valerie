// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Embedding provider abstraction and pure tensor/vector helpers shared by vector-backed stores.

use async_trait::async_trait;

use crate::{MemoryError, Result};

#[cfg(feature = "qwen3")]
pub mod qwen3;

/// Default instruction prepended to queries for instruction-aware embedding models (such as
/// Qwen3-Embedding). Documents are embedded without an instruction prefix.
pub const DEFAULT_RETRIEVAL_INSTRUCTION: &str = "Given a developer query about planning, code, security, testing, or deployment context, retrieve relevant memory records that answer or inform the query";

/// Text-to-vector embedder.
#[async_trait]
pub trait Embedder: Send + Sync {
    /// Human-readable description recorded in benchmark metadata and `/v1/meta`.
    fn describe(&self) -> String;
    /// Short model name recorded in namespace metadata to detect model drift.
    fn model_name(&self) -> &str;
    /// Fixed output dimension (after any Matryoshka truncation).
    fn dimension(&self) -> usize;
    /// Embeds a batch of documents/records. Returned vectors are L2-normalized and non-zero.
    async fn embed_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;
    /// Embeds a single search query, optionally guided by a task instruction.
    async fn embed_query(&self, query: &str, instruction: Option<&str>) -> Result<Vec<f32>>;
}

/// Formats a query using Qwen3-Embedding's instruction template.
pub fn format_qwen3_query(query: &str, instruction: Option<&str>) -> String {
    let task = instruction.unwrap_or(DEFAULT_RETRIEVAL_INSTRUCTION);
    format!("Instruct: {task}\nQuery: {query}")
}

/// Extracts the last non-padding token representation for each sequence in a `[batch, seq_len,
/// hidden_dim]` row-major `last_hidden_state` buffer.
///
/// Works for both right-padded and left-padded batches by locating the last non-zero position in
/// each sequence's `attention_mask` row.
pub fn last_token_pool(
    hidden: &[f32],
    batch: usize,
    seq_len: usize,
    hidden_dim: usize,
    attention_mask: &[i64],
) -> Result<Vec<Vec<f32>>> {
    let expected_hidden = batch
        .checked_mul(seq_len)
        .and_then(|n| n.checked_mul(hidden_dim))
        .ok_or_else(|| MemoryError::Model("embedding tensor shape overflow".into()))?;
    if hidden.len() != expected_hidden {
        return Err(MemoryError::Model(format!(
            "last_hidden_state has {} floats, expected {expected_hidden} ({batch}x{seq_len}x{hidden_dim})",
            hidden.len()
        )));
    }
    let expected_mask = batch
        .checked_mul(seq_len)
        .ok_or_else(|| MemoryError::Model("attention mask shape overflow".into()))?;
    if attention_mask.len() != expected_mask {
        return Err(MemoryError::Model(format!(
            "attention_mask has {} values, expected {expected_mask} ({batch}x{seq_len})",
            attention_mask.len()
        )));
    }
    if seq_len == 0 || hidden_dim == 0 {
        return Err(MemoryError::Model(
            "embedding model produced an empty sequence or hidden dimension".into(),
        ));
    }

    let mut pooled = Vec::with_capacity(batch);
    for b in 0..batch {
        let mask_row = &attention_mask[b * seq_len..(b + 1) * seq_len];
        let last_pos = mask_row.iter().rposition(|&m| m != 0).unwrap_or(0);
        let offset = (b * seq_len + last_pos) * hidden_dim;
        pooled.push(hidden[offset..offset + hidden_dim].to_vec());
    }
    Ok(pooled)
}

/// Applies Matryoshka (MRL) truncation to `target_dim` and L2-normalizes the vector.
///
/// Rejects zero-norm or non-finite vectors up front so downstream cosine vector indexes (such as
/// HelixDB, which returns `zero_norm_cosine_vector`) never receive invalid embeddings.
pub fn truncate_and_normalize(vec: &[f32], target_dim: usize) -> Result<Vec<f32>> {
    if target_dim == 0 || target_dim > vec.len() {
        return Err(MemoryError::Model(format!(
            "invalid target dimension {target_dim} for native dimension {}",
            vec.len()
        )));
    }
    let slice = &vec[..target_dim];
    let mut sum_sq = 0.0_f64;
    for &v in slice {
        if !v.is_finite() {
            return Err(MemoryError::Model(
                "embedding contains non-finite value".into(),
            ));
        }
        let d = f64::from(v);
        sum_sq += d * d;
    }
    let norm = sum_sq.sqrt();
    if norm <= 1e-12 || !norm.is_finite() {
        return Err(MemoryError::Model(
            "embedding has zero L2 norm and cannot be indexed with cosine similarity".into(),
        ));
    }
    Ok(slice
        .iter()
        .map(|&v| (f64::from(v) / norm) as f32)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_token_pool_picks_last_attended_position() {
        // batch = 2, seq_len = 3, hidden_dim = 2
        // seq 0 attends positions 0, 1 (right-padded at 2) -> picks pos 1: [3.0, 4.0]
        // seq 1 attends positions 1, 2 (left-padded at 0) -> picks pos 2: [11.0, 12.0]
        let hidden = vec![
            1.0, 2.0, 3.0, 4.0, 5.0, 6.0, // seq 0
            7.0, 8.0, 9.0, 10.0, 11.0, 12.0, // seq 1
        ];
        let mask = vec![1, 1, 0, 0, 1, 1];
        let pooled = last_token_pool(&hidden, 2, 3, 2, &mask).unwrap();
        assert_eq!(pooled, vec![vec![3.0, 4.0], vec![11.0, 12.0]]);
    }

    #[test]
    fn truncate_and_normalize_enforces_unit_norm_and_rejects_bad_vectors() {
        let out = truncate_and_normalize(&[3.0, 4.0, 100.0], 2).unwrap();
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.6).abs() < 1e-6);
        assert!((out[1] - 0.8).abs() < 1e-6);

        assert!(truncate_and_normalize(&[0.0, 0.0, 1.0], 2).is_err());
        assert!(truncate_and_normalize(&[f32::NAN, 1.0], 2).is_err());
        assert!(truncate_and_normalize(&[1.0, 2.0], 3).is_err());
        assert!(truncate_and_normalize(&[1.0, 2.0], 0).is_err());
    }

    #[test]
    fn format_qwen3_query_uses_default_or_custom_instruction() {
        let q = format_qwen3_query("port 6543", Some("Find config"));
        assert_eq!(q, "Instruct: Find config\nQuery: port 6543");
        let default_q = format_qwen3_query("port 6543", None);
        assert!(default_q.starts_with("Instruct: "));
        assert!(default_q.ends_with("\nQuery: port 6543"));
    }
}
