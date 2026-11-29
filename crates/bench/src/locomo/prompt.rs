// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The official LoCoMo QA prompts and contexts, ported from `task_eval/gpt_utils.py`
//! (snap-research/locomo@3eb6f2c5), batch size 1. Strings are byte-for-byte the originals,
//! typos included ("wriiten").
//!
//! Deviations, all forced or harmless:
//! - Full context is not truncated: the original trims to a GPT-4-era window, and LoCoMo
//!   conversations (~26K tokens) fit today's windows.
//! - `CONV_START_PROMPT` names `speaker_a` then `speaker_b`; the original iterates a Python
//!   set, whose order changes between runs.
//! - The category-5 option order comes from a seeded hash instead of `random.random()`.
//! - Category-5 items without `answer` use `adversarial_answer` as the wrong option.

use serde::{Deserialize, Serialize};

use super::data::{Qa, Sample};

pub const QA_PROMPT: &str = "\nBased on the above context, write an answer in the form of a short phrase for the following question. Answer with exact words from the context whenever possible.\n\nQuestion: {} Short answer:\n";

pub const QA_PROMPT_CAT_5: &str =
    "\nBased on the above context, answer the following question.\n\nQuestion: {} Short answer:\n";

pub const CONV_START_PROMPT: &str = "Below is a conversation between two people: {} and {}. The conversation takes place over multiple days and the date of each conversation is wriiten at the beginning of the conversation.\n\n";

const CAT_2_SUFFIX: &str = " Use DATE of CONVERSATION to answer with an approximate date.";
const NOT_MENTIONED: &str = "Not mentioned in the conversation";

/// What the retriever searches over (`--rag-mode` in the original).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Every dialog turn.
    Dialog,
    /// The dataset's generated per-session observations about each speaker.
    Observation,
    /// The dataset's generated session summaries.
    Summary,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dialog => "dialog",
            Self::Observation => "observation",
            Self::Summary => "summary",
        }
    }
}

/// One retrievable item, as the original's RAG databases hold it.
#[derive(Debug, Clone)]
pub struct Item {
    /// Unique key in the memory namespace.
    pub key: String,
    /// The text embedded and indexed.
    pub text: String,
    pub date_time: String,
    pub timestamp: Option<i64>,
    /// Ids recall is scored against (`D1:3`, or `S1` for a session summary).
    pub context_ids: Vec<String>,
}

fn dialog_line(speaker: &str, text: &str, caption: Option<&str>) -> String {
    match caption {
        Some(c) => format!("{speaker} said, \"{text}\" and shared {c}"),
        None => format!("{speaker} said, \"{text}\""),
    }
}

/// The items `source` indexes for `sample`.
pub fn items(sample: &Sample, source: Source) -> Vec<Item> {
    let session = |num: u32| sample.sessions.iter().find(|s| s.num == num);
    match source {
        Source::Dialog => sample
            .sessions
            .iter()
            .flat_map(|s| {
                s.turns.iter().map(|t| Item {
                    key: t.dia_id.clone(),
                    text: dialog_line(&t.speaker, &t.text, t.blip_caption.as_deref()),
                    date_time: s.date_time.clone(),
                    timestamp: s.timestamp,
                    context_ids: vec![t.dia_id.clone()],
                })
            })
            .collect(),
        Source::Observation => sample
            .observations
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let s = session(o.session);
                Item {
                    key: format!("obs-{i}"),
                    text: o.text.clone(),
                    date_time: s.map(|s| s.date_time.clone()).unwrap_or_default(),
                    timestamp: s.and_then(|s| s.timestamp),
                    context_ids: o.dia_ids.clone(),
                }
            })
            .collect(),
        Source::Summary => sample
            .summaries
            .iter()
            .map(|(num, text)| {
                let s = session(*num);
                Item {
                    key: format!("S{num}"),
                    text: text.clone(),
                    date_time: s.map(|s| s.date_time.clone()).unwrap_or_default(),
                    timestamp: s.and_then(|s| s.timestamp),
                    context_ids: vec![format!("S{num}")],
                }
            })
            .collect(),
    }
}

/// `get_rag_context`: `date_time: text` per retrieved item, best first, joined by one
/// newline (dialogs, observations) or a blank line (summaries).
pub fn rag_context(retrieved: &[&Item], source: Source) -> String {
    let sep = if source == Source::Summary {
        "\n\n"
    } else {
        "\n"
    };
    retrieved
        .iter()
        .map(|i| format!("{}: {}", i.date_time, i.text))
        .collect::<Vec<_>>()
        .join(sep)
}

/// `CONV_START_PROMPT` + `get_input_context`, built the same way (each session's turns are
/// prepended, so sessions come out latest first and every session's `\n\n` separator ends
/// up at the end).
pub fn full_context(sample: &Sample) -> String {
    let mut conv = String::new();
    for s in &sample.sessions {
        conv.push_str("\n\n");
        for t in s.turns.iter().rev() {
            let mut turn = format!("{} said, \"{}\"\n", t.speaker, t.text);
            if let Some(c) = &t.blip_caption {
                turn.push_str(&format!(" and shared {c}."));
            }
            turn.push('\n');
            conv = turn + &conv;
        }
        conv = format!("DATE: {}\nCONVERSATION:\n{conv}", s.date_time);
    }
    CONV_START_PROMPT
        .replacen("{}", &sample.speaker_a, 1)
        .replacen("{}", &sample.speaker_b, 1)
        + &conv
}

/// The two options a category-5 question offers, by letter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choices {
    pub a: String,
    pub b: String,
}

/// The question as sent, plus the options for category 5.
pub fn question(qa: &Qa, sample_id: &str, seed: u64) -> (String, Option<Choices>) {
    match qa.category {
        2 => (format!("{}{CAT_2_SUFFIX}", qa.question), None),
        5 => {
            let not_mentioned_first = option_order(seed, sample_id, qa.index);
            let choices = if not_mentioned_first {
                Choices {
                    a: NOT_MENTIONED.to_owned(),
                    b: qa.answer.clone(),
                }
            } else {
                Choices {
                    a: qa.answer.clone(),
                    b: NOT_MENTIONED.to_owned(),
                }
            };
            (
                format!(
                    "{} Select the correct answer: (a) {} (b) {}. ",
                    qa.question, choices.a, choices.b
                ),
                Some(choices),
            )
        }
        _ => (qa.question.clone(), None),
    }
}

/// The user prompt: context, a blank line, then the QA prompt around the question.
pub fn user_prompt(context: &str, question: &str, category: u8) -> String {
    let template = if category == 5 {
        QA_PROMPT_CAT_5
    } else {
        QA_PROMPT
    };
    format!("{context}\n\n{}", template.replacen("{}", question, 1))
}

/// `get_cat_5_answer` then `.strip()`: a bare `a`/`b` or `(a)`/`(b)` maps to that option's
/// text; anything else is kept, lowercased.
pub fn final_answer(raw: &str, choices: Option<&Choices>) -> String {
    let Some(choices) = choices else {
        return raw.trim().to_owned();
    };
    let p = raw.trim().to_lowercase();
    let picked = match p.chars().count() {
        1 if p.contains('a') => choices.a.clone(),
        1 => choices.b.clone(),
        3 if p.contains("(a)") => choices.a.clone(),
        3 => choices.b.clone(),
        _ => p,
    };
    picked.trim().to_owned()
}

/// FNV-1a over `seed/sample/index`; even = "Not mentioned" is option (a).
fn option_order(seed: u64, sample_id: &str, index: usize) -> bool {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in format!("{seed}/{sample_id}/{index}").bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h.is_multiple_of(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locomo::data::{Session, Turn};

    fn sample() -> Sample {
        let turn = |speaker: &str, id: &str, text: &str, cap: Option<&str>| Turn {
            speaker: speaker.into(),
            dia_id: id.into(),
            text: text.into(),
            blip_caption: cap.map(Into::into),
        };
        Sample {
            sample_id: "conv-1".into(),
            speaker_a: "Caroline".into(),
            speaker_b: "Melanie".into(),
            sessions: vec![
                Session {
                    num: 1,
                    date_time: "1:56 pm on 8 May, 2023".into(),
                    timestamp: None,
                    turns: vec![
                        turn("Caroline", "D1:1", "Hi Mel!", None),
                        turn("Melanie", "D1:2", "Look at this.", Some("a photo of a dog")),
                    ],
                },
                Session {
                    num: 2,
                    date_time: "9:00 am on 9 May, 2023".into(),
                    timestamp: None,
                    turns: vec![turn("Caroline", "D2:1", "Bye.", None)],
                },
            ],
            observations: vec![],
            summaries: vec![(1, "They met.".into())],
            qa: vec![],
        }
    }

    /// Byte-for-byte what the original `get_input_context` + `CONV_START_PROMPT` produce
    /// for the same data (taken from running the Python).
    #[test]
    fn full_context_matches_original_layout() {
        let want = "Below is a conversation between two people: Caroline and Melanie. The conversation takes place over multiple days and the date of each conversation is wriiten at the beginning of the conversation.\n\n\
DATE: 9:00 am on 9 May, 2023\nCONVERSATION:\nCaroline said, \"Bye.\"\n\n\
DATE: 1:56 pm on 8 May, 2023\nCONVERSATION:\nCaroline said, \"Hi Mel!\"\n\nMelanie said, \"Look at this.\"\n and shared a photo of a dog.\n\n\n\n\n";
        assert_eq!(full_context(&sample()), want);
    }

    #[test]
    fn rag_items_and_context() {
        let s = sample();
        let dialog = items(&s, Source::Dialog);
        assert_eq!(
            dialog[1].text,
            "Melanie said, \"Look at this.\" and shared a photo of a dog"
        );
        assert_eq!(dialog[1].context_ids, ["D1:2"]);
        let picked = [&dialog[1], &dialog[0]];
        assert_eq!(
            rag_context(&picked, Source::Dialog),
            "1:56 pm on 8 May, 2023: Melanie said, \"Look at this.\" and shared a photo of a dog\n1:56 pm on 8 May, 2023: Caroline said, \"Hi Mel!\""
        );
        let summary = items(&s, Source::Summary);
        assert_eq!(summary[0].context_ids, ["S1"]);
    }

    #[test]
    fn questions_and_answers() {
        let qa = |category, answer: &str| Qa {
            index: 3,
            question: "When did X?".into(),
            answer: answer.into(),
            evidence: vec![],
            category,
        };
        assert_eq!(
            question(&qa(2, "May"), "c", 0).0,
            "When did X? Use DATE of CONVERSATION to answer with an approximate date."
        );
        let (q, choices) = question(&qa(5, "self-care"), "c", 0);
        let choices = choices.unwrap();
        assert!(q.ends_with(&format!("(a) {} (b) {}. ", choices.a, choices.b)));
        assert_eq!(final_answer(" (a) ", Some(&choices)), choices.a);
        assert_eq!(final_answer("b", Some(&choices)), choices.b);
        assert_eq!(
            final_answer("Not Mentioned", Some(&choices)),
            "not mentioned"
        );
        assert_eq!(final_answer("  7 May 2023\n", None), "7 May 2023");
        assert!(
            user_prompt("CTX", "Q?", 4).starts_with("CTX\n\n\nBased on the above context, write")
        );
        assert!(user_prompt("CTX", "Q?", 4).ends_with("Question: Q? Short answer:\n"));
    }
}
