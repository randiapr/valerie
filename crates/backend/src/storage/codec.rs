// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Conversion between storage rows and Arrow record batches.
//!
//! Encoding builds columns in table-schema order against the Arrow schema derived from the
//! Iceberg schema (it carries the `PARQUET:field_id` metadata the Parquet writer matches on).
//! Decoding is name-based and casts loosely, because query results may come back with
//! different-but-compatible Arrow types (e.g. `Utf8View`, widened decimals).

use std::sync::Arc;

use datafusion::arrow::array::{ArrayRef, StringArray};
use datafusion::arrow::error::ArrowError;
use datafusion::arrow::record_batch::RecordBatch;
use valerie_storage::TableDef;
use valerie_storage::codec::{
    Cols, DecodeError, Row, decimal_col, display_col, i64_col, opt_bool_col, opt_i32_col,
    opt_i64_col, opt_str_col, sat, str_col, ts_col,
};
use valerie_types::RunId;

use super::model::{EventRecord, MemoryRow, RtkSavingsRecord, RunRecord, UsageRecord};
use super::schema::{self, COST_SCALE};

fn run_id_col<T>(rows: &[T], f: impl Fn(&T) -> RunId) -> ArrayRef {
    display_col(rows, f)
}

impl Row for RunRecord {
    const TABLE: &'static TableDef = &schema::RUNS;

    fn columns(rows: &[Self]) -> Result<Vec<ArrayRef>, ArrowError> {
        Ok(vec![
            run_id_col(rows, |r| r.run_id),
            i64_col(rows, |r| sat(r.seq)),
            ts_col(rows, |r| r.ts),
            str_col(rows, |r| r.status.as_str()),
            str_col(rows, |r| r.source.as_str()),
            opt_str_col(rows, |r| r.actor.as_deref()),
            str_col(rows, |r| &r.prompt),
            str_col(rows, |r| &r.model),
            opt_str_col(rows, |r| r.workspace.as_deref()),
            opt_str_col(rows, |r| r.repo.as_deref()),
            opt_str_col(rows, |r| r.error.as_deref()),
        ])
    }
}

impl Row for EventRecord {
    const TABLE: &'static TableDef = &schema::RUN_EVENTS;

    fn columns(rows: &[Self]) -> Result<Vec<ArrayRef>, ArrowError> {
        Ok(vec![
            run_id_col(rows, |r| r.run_id),
            i64_col(rows, |r| sat(r.seq)),
            ts_col(rows, |r| r.ts),
            str_col(rows, |r| &r.kind),
            opt_str_col(rows, |r| r.tool_name.as_deref()),
            str_col(rows, |r| &r.payload),
            opt_i64_col(rows, |r| r.output_bytes),
            opt_i32_col(rows, |r| r.exit_code),
            opt_bool_col(rows, |r| r.rtk_rewritten),
        ])
    }
}

impl Row for UsageRecord {
    const TABLE: &'static TableDef = &schema::MODEL_USAGE;

    fn columns(rows: &[Self]) -> Result<Vec<ArrayRef>, ArrowError> {
        let cost = decimal_col(rows, 18, COST_SCALE as i8, |r| {
            i128::from(r.usage.cost_micros)
        })?;
        Ok(vec![
            run_id_col(rows, |r| r.run_id),
            ts_col(rows, |r| r.ts),
            str_col(rows, |r| &r.usage.provider),
            str_col(rows, |r| &r.usage.model),
            i64_col(rows, |r| sat(r.usage.input_tokens)),
            i64_col(rows, |r| sat(r.usage.output_tokens)),
            i64_col(rows, |r| sat(r.usage.cache_read_tokens)),
            i64_col(rows, |r| sat(r.usage.cache_write_tokens)),
            cost,
        ])
    }
}

impl Row for RtkSavingsRecord {
    const TABLE: &'static TableDef = &schema::RTK_SAVINGS;

    fn columns(rows: &[Self]) -> Result<Vec<ArrayRef>, ArrowError> {
        Ok(vec![
            run_id_col(rows, |r| r.run_id),
            ts_col(rows, |r| r.ts),
            i64_col(rows, |r| sat(r.savings.commands)),
            i64_col(rows, |r| sat(r.savings.input_tokens)),
            i64_col(rows, |r| sat(r.savings.output_tokens)),
            i64_col(rows, |r| sat(r.savings.saved_tokens)),
        ])
    }
}

impl Row for MemoryRow {
    const TABLE: &'static TableDef = &schema::MEMORIES;

    fn columns(rows: &[Self]) -> Result<Vec<ArrayRef>, ArrowError> {
        let run_ids: Vec<Option<String>> = rows
            .iter()
            .map(|r| r.run_id.map(|id| id.to_string()))
            .collect();
        Ok(vec![
            str_col(rows, |r| &r.namespace),
            str_col(rows, |r| &r.record_id),
            ts_col(rows, |r| r.ts),
            str_col(rows, |r| &r.kind),
            str_col(rows, |r| &r.text),
            str_col(rows, |r| &r.project),
            Arc::new(run_ids.into_iter().collect::<StringArray>()),
            opt_str_col(rows, |r| r.actor.as_deref()),
        ])
    }
}

/// `micro-dollars` from a `decimal(_, 6)` cost column (nulls read as 0).
pub fn cost_micros(c: &Cols<'_>, name: &str) -> Result<Vec<i64>, DecodeError> {
    c.decimal_unscaled(name, COST_SCALE as i8)
}

/// Decodes `run_events` rows (all columns) back into [`EventRecord`]s.
pub fn decode_events(batch: &RecordBatch) -> Result<Vec<EventRecord>, DecodeError> {
    let c = Cols(batch);
    let run_ids = c.parsed::<RunId>("run_id")?;
    let seqs = c.i64_or_zero("seq")?;
    let ts = c.ts("ts")?;
    let kinds = c.str("kind")?;
    let tool_names = c.opt_str("tool_name")?;
    let payloads = c.str("payload")?;
    let output_bytes = c.opt_i64("output_bytes")?;
    let exit_codes = c.opt_i32("exit_code")?;
    let rewritten = c.opt_bool("rtk_rewritten")?;
    Ok((0..batch.num_rows())
        .map(|i| EventRecord {
            run_id: run_ids[i],
            seq: u64::try_from(seqs[i]).unwrap_or_default(),
            ts: ts[i],
            kind: kinds[i].clone(),
            tool_name: tool_names[i].clone(),
            payload: payloads[i].clone(),
            output_bytes: output_bytes[i],
            exit_code: exit_codes[i],
            rtk_rewritten: rewritten[i],
        })
        .collect())
}

/// Decodes `memories` rows (all columns).
pub fn decode_memories(batch: &RecordBatch) -> Result<Vec<MemoryRow>, DecodeError> {
    let c = Cols(batch);
    let namespaces = c.str("namespace")?;
    let ids = c.str("record_id")?;
    let ts = c.ts("ts")?;
    let kinds = c.str("kind")?;
    let texts = c.str("text")?;
    let projects = c.str("project")?;
    let run_ids = c.opt_parsed::<RunId>("run_id")?;
    let actors = c.opt_str("actor")?;
    Ok((0..batch.num_rows())
        .map(|i| MemoryRow {
            namespace: namespaces[i].clone(),
            record_id: ids[i].clone(),
            ts: ts[i],
            kind: kinds[i].clone(),
            text: texts[i].clone(),
            project: projects[i].clone(),
            run_id: run_ids[i],
            actor: actors[i].clone(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use datafusion::arrow::datatypes::SchemaRef as ArrowSchemaRef;
    use iceberg::arrow::schema_to_arrow_schema;
    use valerie_storage::codec::to_batch;
    use valerie_types::{AgentEvent, RunEvent, Usage};

    fn arrow_schema(table: &TableDef) -> ArrowSchemaRef {
        Arc::new(schema_to_arrow_schema(&table.schema()).unwrap())
    }

    #[test]
    fn events_round_trip_through_arrow() {
        let run_id = RunId::new();
        let ts = DateTime::from_timestamp_micros(1_764_000_000_123_456).unwrap();
        let events = [
            AgentEvent::AssistantMessage { text: "hi".into() },
            AgentEvent::ToolResult {
                call_id: "c1".into(),
                name: "shell".into(),
                output: "ok".into(),
                is_error: false,
                exit_code: Some(0),
                rewritten: Some("rtk git status".into()),
            },
        ];
        let rows: Vec<EventRecord> = events
            .into_iter()
            .enumerate()
            .map(|(seq, event)| {
                EventRecord::from(&RunEvent {
                    run_id,
                    seq: seq as u64,
                    ts,
                    event,
                })
            })
            .collect();

        let batch = to_batch(&rows, arrow_schema(&schema::RUN_EVENTS)).unwrap();
        let back = decode_events(&batch).unwrap();
        assert_eq!(back, rows);
        assert_eq!(back[1].rtk_rewritten, Some(true));
        assert_eq!(back[1].output_bytes, Some(2));
    }

    #[test]
    fn usage_cost_is_exact_micros() {
        let rows = vec![UsageRecord {
            run_id: RunId::new(),
            ts: Utc::now(),
            usage: Usage {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                input_tokens: 1_000,
                output_tokens: 500,
                cost_micros: 14_000,
                ..Default::default()
            },
        }];
        let batch = to_batch(&rows, arrow_schema(&schema::MODEL_USAGE)).unwrap();
        assert_eq!(
            cost_micros(&Cols(&batch), "cost_usd").unwrap(),
            vec![14_000]
        );
    }

    #[test]
    fn every_row_type_matches_its_schema() {
        let run = RunRecord {
            run_id: RunId::new(),
            seq: 0,
            ts: Utc::now(),
            status: valerie_types::RunStatus::Queued,
            source: valerie_types::RunSource::Backend,
            actor: None,
            prompt: "p".into(),
            model: "m".into(),
            workspace: None,
            repo: None,
            error: None,
        };
        to_batch(&[run], arrow_schema(&schema::RUNS)).unwrap();
        let rtk = RtkSavingsRecord {
            run_id: RunId::new(),
            ts: Utc::now(),
            savings: Default::default(),
        };
        to_batch(&[rtk], arrow_schema(&schema::RTK_SAVINGS)).unwrap();
    }

    #[test]
    fn memories_round_trip_through_arrow() {
        let rows = vec![
            MemoryRow {
                namespace: "p-0123".into(),
                record_id: "r1/1/user".into(),
                ts: DateTime::from_timestamp_micros(1_764_000_000_000_000).unwrap(),
                kind: "user".into(),
                text: "Alice said, \"staging is on 6543\"".into(),
                project: "github.com/acme/shop".into(),
                run_id: Some(RunId::new()),
                actor: Some("alice@example.com".into()),
            },
            MemoryRow {
                namespace: "p-0123".into(),
                record_id: "r1/fact/x".into(),
                ts: DateTime::from_timestamp_micros(1_764_000_000_000_001).unwrap(),
                kind: "fact".into(),
                text: "Noted".into(),
                project: "github.com/acme/shop".into(),
                run_id: None,
                actor: None,
            },
        ];
        let batch = to_batch(&rows, arrow_schema(&schema::MEMORIES)).unwrap();
        assert_eq!(decode_memories(&batch).unwrap(), rows);
    }
}
