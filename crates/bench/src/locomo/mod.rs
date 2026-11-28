// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! LoCoMo ("Evaluating Very Long-Term Conversational Memory of LLM Agents", ACL 2024;
//! snap-research/locomo): question answering over 10 long two-person conversations,
//! scored with the official token F1 and evidence recall.
//!
//! - [`data`]   loads `locomo10.json`
//! - [`prompt`] the official prompts and contexts (full conversation, or retrieved items)
//! - [`score`]  the official scoring ([`stem`] is NLTK's Porter stemmer)
//! - [`run`]    the resumable runner; [`report`] aggregates results

pub mod data;
pub mod prompt;
pub mod report;
pub mod run;
pub mod score;
pub mod stem;
