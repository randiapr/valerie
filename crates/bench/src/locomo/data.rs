// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Loader for LoCoMo's `data/locomo10.json`.
//!
//! Category numbers, as the data shows them (246 of category 2's 321 questions start with
//! "When"; `evaluation.py` scores category 1 as multi-hop; `evaluation_stats.py` prints
//! them in the paper's order 4, 1, 2, 3, 5): 1 multi-hop, 2 temporal, 3 open-domain,
//! 4 single-hop, 5 adversarial.

use std::path::Path;

use anyhow::{Context, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Dataset commit the harness was checked against, and its file hash.
pub const LOCOMO_COMMIT: &str = "3eb6f2c585f5e1699204e3c3bdf7adc5c28cb376";
pub const LOCOMO10_SHA256: &str =
    "79fa87e90f04081343b8c8debecb80a9a6842b76a7aa537dc9fdf651ea698ff4";

pub const CATEGORIES: [u8; 5] = [4, 1, 2, 3, 5];

pub fn category_name(category: u8) -> &'static str {
    match category {
        1 => "multi-hop",
        2 => "temporal",
        3 => "open-domain",
        4 => "single-hop",
        5 => "adversarial",
        _ => "unknown",
    }
}

#[derive(Debug, Clone)]
pub struct Dataset {
    pub samples: Vec<Sample>,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct Sample {
    pub sample_id: String,
    pub speaker_a: String,
    pub speaker_b: String,
    /// In session order.
    pub sessions: Vec<Session>,
    pub observations: Vec<Observation>,
    /// `(session, summary)`, in session order.
    pub summaries: Vec<(u32, String)>,
    pub qa: Vec<Qa>,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub num: u32,
    /// As written, e.g. `1:56 pm on 8 May, 2023`.
    pub date_time: String,
    /// `date_time` read as UTC, in Unix seconds.
    pub timestamp: Option<i64>,
    pub turns: Vec<Turn>,
}

#[derive(Debug, Clone)]
pub struct Turn {
    pub speaker: String,
    pub dia_id: String,
    pub text: String,
    pub blip_caption: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Observation {
    pub session: u32,
    pub text: String,
    /// The dialog ids it was drawn from (the data has strings, comma lists and arrays).
    pub dia_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Qa {
    /// Position in the sample's `qa` list.
    pub index: usize,
    pub question: String,
    /// `str(answer)`, or `adversarial_answer` for the category-5 items that only have that.
    pub answer: String,
    pub evidence: Vec<String>,
    pub category: u8,
}

impl Dataset {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let sha256 = hex_digest(&Sha256::digest(&bytes));
        let raw: Vec<Value> = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing {}", path.display()))?;
        let samples = raw
            .iter()
            .map(parse_sample)
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self { samples, sha256 })
    }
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

fn str_field<'a>(v: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing string field `{key}`"))
}

/// Python's `str()` of a JSON scalar answer.
fn answer_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn parse_sample(v: &Value) -> anyhow::Result<Sample> {
    let sample_id = str_field(v, "sample_id")?.to_owned();
    let ctx = || format!("sample {sample_id}");
    let conv = v
        .get("conversation")
        .and_then(Value::as_object)
        .with_context(ctx)?;

    let mut nums: Vec<u32> = conv
        .keys()
        .filter_map(|k| k.strip_prefix("session_")?.parse().ok())
        .collect();
    nums.sort_unstable();
    let mut sessions = Vec::with_capacity(nums.len());
    for num in nums {
        let date_time = conv
            .get(&format!("session_{num}_date_time"))
            .and_then(Value::as_str)
            .with_context(|| format!("{}: session {num} has no date_time", ctx()))?
            .to_owned();
        let turns = conv[&format!("session_{num}")]
            .as_array()
            .with_context(|| format!("{}: session {num} is not a list", ctx()))?
            .iter()
            .map(|t| {
                Ok(Turn {
                    speaker: str_field(t, "speaker")?.to_owned(),
                    dia_id: str_field(t, "dia_id")?.to_owned(),
                    text: str_field(t, "text")?.to_owned(),
                    blip_caption: t.get("blip_caption").map(answer_text),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        sessions.push(Session {
            num,
            timestamp: parse_date_time(&date_time),
            date_time,
            turns,
        });
    }

    let mut observations = Vec::new();
    let mut summaries = Vec::new();
    for s in &sessions {
        if let Some(by_speaker) = v
            .pointer(&format!("/observation/session_{}_observation", s.num))
            .and_then(Value::as_object)
        {
            for items in by_speaker.values().filter_map(Value::as_array) {
                for item in items {
                    let (Some(text), Some(ids)) =
                        (item.get(0).and_then(Value::as_str), item.get(1))
                    else {
                        bail!("{}: malformed observation {item}", ctx());
                    };
                    observations.push(Observation {
                        session: s.num,
                        text: text.to_owned(),
                        dia_ids: dia_ids(ids),
                    });
                }
            }
        }
        if let Some(summary) = v
            .pointer(&format!("/session_summary/session_{}_summary", s.num))
            .and_then(Value::as_str)
        {
            summaries.push((s.num, summary.to_owned()));
        }
    }

    let qa = v
        .get("qa")
        .and_then(Value::as_array)
        .with_context(ctx)?
        .iter()
        .enumerate()
        .map(|(index, q)| {
            let answer = q
                .get("answer")
                .or_else(|| q.get("adversarial_answer"))
                .map(answer_text)
                .unwrap_or_default();
            Ok(Qa {
                index,
                question: str_field(q, "question")?.to_owned(),
                answer,
                evidence: q
                    .get("evidence")
                    .and_then(Value::as_array)
                    .map(|e| {
                        e.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                category: q
                    .get("category")
                    .and_then(Value::as_u64)
                    .and_then(|c| u8::try_from(c).ok())
                    .filter(|c| (1..=5).contains(c))
                    .with_context(|| format!("{}: qa {index} has no category 1-5", ctx()))?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    Ok(Sample {
        speaker_a: str_field(&v["conversation"], "speaker_a")?.to_owned(),
        speaker_b: str_field(&v["conversation"], "speaker_b")?.to_owned(),
        sample_id,
        sessions,
        observations,
        summaries,
        qa,
    })
}

/// Observation source ids: a string (possibly `"D1:3, D1:5"`) or a list of strings, split
/// the way the official `get_rag_context` splits them.
fn dia_ids(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => s.split(',').map(|p| p.trim().to_owned()).collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// `1:56 pm on 8 May, 2023` as Unix seconds (UTC).
pub fn parse_date_time(s: &str) -> Option<i64> {
    let (time, date) = s.split_once(" on ")?;
    let (hm, meridiem) = time.trim().split_once(' ')?;
    let (h, m) = hm.split_once(':')?;
    let (mut hour, minute): (u8, u8) = (h.parse().ok()?, m.parse().ok()?);
    match meridiem.to_ascii_lowercase().as_str() {
        "am" if hour == 12 => hour = 0,
        "pm" if hour != 12 => hour = hour.checked_add(12)?,
        "am" | "pm" => {}
        _ => return None,
    }
    let time =
        jiff::civil::Time::new(i8::try_from(hour).ok()?, i8::try_from(minute).ok()?, 0, 0).ok()?;
    let date = jiff::civil::Date::strptime("%d %B, %Y", date.trim()).ok()?;
    let at = date.to_datetime(time);
    Some(jiff::tz::Offset::UTC.to_timestamp(at).ok()?.as_second())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_dates() {
        let ts =
            |s| parse_date_time(s).map(|t| jiff::Timestamp::from_second(t).unwrap().to_string());
        assert_eq!(
            ts("1:56 pm on 8 May, 2023").as_deref(),
            Some("2023-05-08T13:56:00Z")
        );
        assert_eq!(
            ts("12:09 am on 13 September, 2023").as_deref(),
            Some("2023-09-13T00:09:00Z")
        );
        assert_eq!(
            ts("12:30 pm on 1 January, 2024").as_deref(),
            Some("2024-01-01T12:30:00Z")
        );
        assert_eq!(ts("yesterday"), None);
    }

    #[test]
    fn splits_observation_ids() {
        assert_eq!(dia_ids(&serde_json::json!("D1:3, D1:5")), ["D1:3", "D1:5"]);
        assert_eq!(
            dia_ids(&serde_json::json!(["D2:1", "D2:4"])),
            ["D2:1", "D2:4"]
        );
    }

    /// Set `VALERIE_LOCOMO_DATA` to `locomo10.json` to check the loader on the real file.
    #[test]
    fn loads_locomo10() {
        let Ok(path) = std::env::var("VALERIE_LOCOMO_DATA") else {
            eprintln!("VALERIE_LOCOMO_DATA not set; skipping");
            return;
        };
        let data = Dataset::load(Path::new(&path)).unwrap();
        assert_eq!(data.sha256, LOCOMO10_SHA256);
        assert_eq!(data.samples.len(), 10);
        let qa: usize = data.samples.iter().map(|s| s.qa.len()).sum();
        assert_eq!(qa, 1986);
        let sessions: usize = data.samples.iter().map(|s| s.sessions.len()).sum();
        assert_eq!(sessions, 272);
        for s in &data.samples {
            for session in &s.sessions {
                assert!(
                    session.timestamp.is_some(),
                    "{}: {}",
                    s.sample_id,
                    session.date_time
                );
            }
            assert!(s.qa.iter().all(|q| !q.answer.is_empty()), "{}", s.sample_id);
        }
    }
}
