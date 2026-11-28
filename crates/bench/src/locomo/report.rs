// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Aggregates predictions the way `task_eval/evaluation_stats.py` does: per category, the
//! mean of per-question scores; overall, the mean over every question (category 5
//! included). Also reports categories 1-4 alone, the figure Mem0-style results quote.

use std::time::Duration;

use serde::Serialize;

use super::data::{CATEGORIES, category_name};
use super::run::{Prediction, RunConfig};

#[derive(Debug, Clone, Serialize)]
pub struct CategorySummary {
    pub category: u8,
    pub name: &'static str,
    pub questions: usize,
    pub scored: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub f1: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recall: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub config: RunConfig,
    /// Questions this invocation selected.
    pub questions: usize,
    /// Of those, answered (or retrieved, for retrieval-only runs) without error.
    pub scored: usize,
    pub errors: usize,
    /// Replies cut off by the token limit.
    pub truncated: usize,
    /// Retrievals the memory backend answered another way than asked.
    pub recall_fallbacks: usize,
    pub categories: Vec<CategorySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub f1: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub f1_categories_1_to_4: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recall: Option<f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub elapsed_secs: f64,
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, n) = values.fold((0.0, 0usize), |(s, n), v| (s + v, n + 1));
    (n > 0).then(|| sum / n as f64)
}

impl Summary {
    pub fn new(
        config: RunConfig,
        questions: usize,
        predictions: &[Prediction],
        elapsed: Duration,
    ) -> Self {
        let ok: Vec<&Prediction> = predictions.iter().filter(|p| p.error.is_none()).collect();
        let categories = CATEGORIES
            .iter()
            .map(|&c| {
                let in_cat: Vec<&&Prediction> = ok.iter().filter(|p| p.category == c).collect();
                CategorySummary {
                    category: c,
                    name: category_name(c),
                    questions: predictions.iter().filter(|p| p.category == c).count(),
                    scored: in_cat.len(),
                    f1: mean(in_cat.iter().filter_map(|p| p.f1)),
                    recall: mean(in_cat.iter().filter_map(|p| p.recall)),
                }
            })
            .collect();
        let usage = ok.iter().filter_map(|p| p.usage.as_ref());
        let (input_tokens, output_tokens, cost_micros) = usage.fold((0, 0, 0), |acc, u| {
            (
                acc.0 + u.input_tokens,
                acc.1 + u.output_tokens,
                acc.2 + u.cost_micros,
            )
        });
        Self {
            config,
            questions,
            scored: ok.len(),
            errors: predictions.len() - ok.len(),
            truncated: ok.iter().filter(|p| p.truncated).count(),
            recall_fallbacks: ok.iter().filter(|p| p.recall_fallback.is_some()).count(),
            categories,
            f1: mean(ok.iter().filter_map(|p| p.f1)),
            f1_categories_1_to_4: mean(ok.iter().filter(|p| p.category != 5).filter_map(|p| p.f1)),
            recall: mean(ok.iter().filter_map(|p| p.recall)),
            input_tokens,
            output_tokens,
            cost_usd: cost_micros as f64 / 1e6,
            elapsed_secs: elapsed.as_secs_f64(),
        }
    }

    /// A plain-text table for the terminal.
    pub fn table(&self) -> String {
        let pct =
            |v: Option<f64>| v.map_or_else(|| "-".to_owned(), |v| format!("{:.1}", v * 100.0));
        let mut s = String::new();
        s.push_str(&format!(
            "{:<17} {:>11} {:>6} {:>9}\n",
            "category", "scored", "F1 %", "recall %"
        ));
        for c in &self.categories {
            s.push_str(&format!(
                "{:<17} {:>11} {:>6} {:>9}\n",
                format!("{} ({})", c.name, c.category),
                format!("{}/{}", c.scored, c.questions),
                pct(c.f1),
                pct(c.recall)
            ));
        }
        s.push_str(&format!(
            "{:<17} {:>11} {:>6} {:>9}\n",
            "overall",
            format!("{}/{}", self.scored, self.questions),
            pct(self.f1),
            pct(self.recall)
        ));
        s.push_str(&format!(
            "{:<17} {:>11} {:>6}\n",
            "overall 1-4",
            "",
            pct(self.f1_categories_1_to_4)
        ));
        if self.input_tokens > 0 || self.output_tokens > 0 {
            s.push_str(&format!(
                "tokens: {} in, {} out; cost ${:.4}\n",
                self.input_tokens, self.output_tokens, self.cost_usd
            ));
        }
        if self.errors > 0 {
            s.push_str(&format!(
                "{} questions failed; rerun the same command to retry them\n",
                self.errors
            ));
        }
        if self.recall_fallbacks > 0 {
            s.push_str(&format!(
                "{} retrievals fell back (recall_fallback in predictions.jsonl)\n",
                self.recall_fallbacks
            ));
        }
        if self.truncated > 0 {
            s.push_str(&format!(
                "{} replies hit --max-tokens (reasoning models may need more)\n",
                self.truncated
            ));
        }
        s
    }
}
