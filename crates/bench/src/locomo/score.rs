// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! LoCoMo's official QA scoring, ported from `task_eval/evaluation.py`
//! (snap-research/locomo@3eb6f2c5): `normalize_answer`, `f1_score`, `f1` and the per-line
//! branch of `eval_question_answering`, including its recall check.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use super::stem::stem;

/// Python's `string.punctuation`.
const PUNCTUATION: &str = r##"!"#$%&'()*+,-./:;<=>?@[\]^_`{|}~"##;

static ARTICLES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(a|an|the|and)\b").expect("static regex"));

/// Python's `str.isspace` (what `str.split()` splits on): Unicode White_Space plus the
/// information separators U+001C..U+001F.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn py_split(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_py_space).filter(|t| !t.is_empty())
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// Drops commas, lowercases, strips ASCII punctuation, removes `a`/`an`/`the`/`and`, and
/// collapses whitespace.
pub fn normalize_answer(s: &str) -> String {
    let lowered = s.replace(',', "").to_lowercase();
    let no_punct: String = lowered
        .chars()
        .filter(|c| !PUNCTUATION.contains(*c))
        .collect();
    let no_articles = ARTICLES.replace_all(&no_punct, " ");
    py_split(&no_articles).collect::<Vec<_>>().join(" ")
}

fn stemmed_tokens(s: &str) -> Vec<String> {
    py_split(&normalize_answer(s)).map(stem).collect()
}

/// Token-overlap F1 on stemmed, normalized tokens.
pub fn f1_score(prediction: &str, ground_truth: &str) -> f64 {
    let pred = stemmed_tokens(prediction);
    let gold = stemmed_tokens(ground_truth);
    let mut counts: HashMap<&str, i64> = HashMap::new();
    for t in &gold {
        *counts.entry(t.as_str()).or_default() += 1;
    }
    let mut same = 0usize;
    for t in &pred {
        if let Some(c) = counts.get_mut(t.as_str())
            && *c > 0
        {
            *c -= 1;
            same += 1;
        }
    }
    if same == 0 {
        return 0.0;
    }
    let precision = same as f64 / pred.len() as f64;
    let recall = same as f64 / gold.len() as f64;
    (2.0 * precision * recall) / (precision + recall)
}

/// Multi-hop: split both on commas, and average over gold sub-answers the best F1 against
/// any predicted sub-answer.
pub fn f1_multi(prediction: &str, ground_truth: &str) -> f64 {
    let preds: Vec<&str> = prediction.split(',').map(py_strip).collect();
    let golds: Vec<&str> = ground_truth.split(',').map(py_strip).collect();
    let total: f64 = golds
        .iter()
        .map(|g| {
            preds
                .iter()
                .map(|p| f1_score(p, g))
                .fold(f64::NEG_INFINITY, f64::max)
        })
        .sum();
    total / golds.len() as f64
}

/// Score of one answer, by category:
/// 1 multi-hop → [`f1_multi`]; 2 temporal, 3 open-domain, 4 single-hop → [`f1_score`]
/// (category 3 keeps the gold text before the first `;`); 5 adversarial → 1 if the answer
/// says "no information available" or "not mentioned".
pub fn score(category: u8, prediction: &str, answer: &str) -> f64 {
    let answer = if category == 3 {
        py_strip(answer.split(';').next().unwrap_or_default())
    } else {
        answer
    };
    match category {
        2..=4 => f1_score(prediction, answer),
        1 => f1_multi(prediction, answer),
        _ => {
            let p = prediction.to_lowercase();
            if p.contains("no information available") || p.contains("not mentioned") {
                1.0
            } else {
                0.0
            }
        }
    }
}

/// Share of `evidence` ids found in what was retrieved. Context ids starting with `S` are
/// sessions (summaries), matched by session number; others are dialog ids. No evidence
/// scores 1, as in the official code; empty context with evidence scores 0 (the official
/// code would raise there).
pub fn recall(evidence: &[String], context_ids: &[String]) -> f64 {
    if evidence.is_empty() {
        return 1.0;
    }
    let Some(first) = context_ids.first() else {
        return 0.0;
    };
    let found = if first.starts_with('S') {
        let sessions: Vec<&str> = context_ids
            .iter()
            .map(|c| c.get(1..).unwrap_or_default())
            .collect();
        evidence
            .iter()
            .filter(|ev| {
                let head = ev.split(':').next().unwrap_or_default();
                sessions.contains(&head.get(1..).unwrap_or_default())
            })
            .count()
    } else {
        evidence
            .iter()
            .filter(|ev| context_ids.contains(ev))
            .count()
    };
    found as f64 / evidence.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_like_python() {
        assert_eq!(normalize_answer("The cat, and a dog!"), "cat dog");
        assert_eq!(normalize_answer("  7 May,\t2023 "), "7 may 2023");
        assert_eq!(normalize_answer("an apple-pie"), "applepie");
        assert_eq!(normalize_answer("Andrew and the band"), "andrew band");
        assert_eq!(normalize_answer("a\u{1c}b"), "b");
    }

    #[test]
    fn scores_by_category() {
        assert_eq!(score(4, "7 May 2023", "7 May 2023"), 1.0);
        assert_eq!(score(2, "", "7 May 2023"), 0.0);
        assert!((score(4, "painting sunsets", "painted a sunset") - 1.0).abs() < 1e-12);
        // Multi-hop: mean over gold parts of the best predicted part.
        assert!(
            (score(1, "pottery, camping", "pottery, camping, painting") - 2.0 / 3.0).abs() < 1e-12
        );
        assert_eq!(
            score(3, "likely no", "Likely no; since this one went badly"),
            1.0
        );
        assert_eq!(score(5, "Not mentioned in the conversation", "x"), 1.0);
        assert_eq!(score(5, "self-care", "x"), 0.0);
    }

    #[test]
    fn recall_by_dialog_and_session() {
        let ev = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(recall(&ev(&["D1:3", "D2:1"]), &ev(&["D1:3", "D9:9"])), 0.5);
        assert_eq!(recall(&ev(&["D1:3", "D2:1"]), &ev(&["S2", "S7"])), 0.5);
        assert_eq!(recall(&[], &[]), 1.0);
        assert_eq!(recall(&ev(&["D1:3"]), &[]), 0.0);
    }

    /// Compares against vectors produced by the Python reference (nltk 3.10.4) over the
    /// whole LoCoMo vocabulary and 1,986 real predictions. Set `VALERIE_LOCOMO_GOLDEN` to
    /// the JSON file to run it.
    #[test]
    fn matches_python_reference() {
        let Ok(path) = std::env::var("VALERIE_LOCOMO_GOLDEN") else {
            eprintln!("VALERIE_LOCOMO_GOLDEN not set; skipping");
            return;
        };
        let golden: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let stems = golden["stems"].as_object().unwrap();
        let bad: Vec<_> = stems
            .iter()
            .filter(|(w, s)| stem(w) != s.as_str().unwrap())
            .map(|(w, s)| format!("{w}: rust={} python={}", stem(w), s))
            .collect();
        assert!(
            bad.is_empty(),
            "{} of {} stems differ: {:?}",
            bad.len(),
            stems.len(),
            &bad[..bad.len().min(20)]
        );

        let norm = golden["normalize"].as_array().unwrap();
        for case in norm {
            let input = case["input"].as_str().unwrap();
            assert_eq!(
                normalize_answer(input),
                case["output"].as_str().unwrap(),
                "{input:?}"
            );
        }

        let scores = golden["scores"].as_array().unwrap();
        for case in scores {
            let got = score(
                case["category"].as_u64().unwrap() as u8,
                case["prediction"].as_str().unwrap(),
                case["answer"].as_str().unwrap(),
            );
            let want = case["score"].as_f64().unwrap();
            assert!((got - want).abs() < 1e-9, "{case}: rust={got}");
        }
        eprintln!(
            "{} stems, {} normalizations, {} scores match",
            stems.len(),
            norm.len(),
            scores.len()
        );
    }
}
