// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Read side: the backend's queries, as DataFusion SQL over its Iceberg tables
//! ([`valerie_storage::Query`]).
//!
//! All values from callers go in as bound parameters (`$1`, `$2`, ...), never spliced into SQL.

use std::sync::Arc;

use datafusion::arrow::record_batch::RecordBatch;
use datafusion::scalar::ScalarValue;
use iceberg::Catalog;
use valerie_storage::Cols;
use valerie_storage::codec::DecodeError;
use valerie_storage::query::{Query, QueryError, table, ts_param};
use valerie_types::{
    RtkSavings, RunEvent, RunId, RunSource, RunStatus, RunSummary, UsageRow, UsageSummary,
};

use super::codec::{cost_micros, decode_events, decode_memories};
use super::model::{MemoryRow, RunQuery, RunRecord, UsageQuery};

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error(transparent)]
    Query(#[from] QueryError),
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error("stored event payload is invalid: {0}")]
    Payload(#[from] serde_json::Error),
}

pub struct Reader {
    query: Query,
}

impl Reader {
    /// Must be created after bootstrap, since the catalog provider lists tables up front.
    pub async fn new(catalog: Arc<dyn Catalog>) -> Result<Self, ReadError> {
        Ok(Self {
            query: Query::new(catalog).await?,
        })
    }

    async fn query(
        &self,
        sql: &str,
        params: Vec<ScalarValue>,
    ) -> Result<Vec<RecordBatch>, ReadError> {
        Ok(self.query.sql(sql, params).await?)
    }

    pub async fn list_runs(&self, q: &RunQuery) -> Result<Vec<RunSummary>, ReadError> {
        let mut params = Vec::new();
        let status_filter = match q.status {
            Some(s) => {
                params.push(ScalarValue::Utf8(Some(s.as_str().to_owned())));
                "AND l.status = $1"
            }
            None => "",
        };
        let sql = runs_sql("", status_filter, q.limit.clamp(1, 1_000));
        self.decode_runs(self.query(&sql, params).await?)
    }

    pub async fn get_run(&self, id: RunId) -> Result<Option<RunSummary>, ReadError> {
        let sql = runs_sql("WHERE run_id = $1", "", 1);
        let params = vec![ScalarValue::Utf8(Some(id.to_string()))];
        Ok(self
            .decode_runs(self.query(&sql, params).await?)?
            .into_iter()
            .next())
    }

    /// The latest `runs` row of `id`, complete (seq, actor, workspace included).
    pub async fn run_record(&self, id: RunId) -> Result<Option<RunRecord>, ReadError> {
        let sql = latest_records_sql("WHERE run_id = $1", "");
        let params = vec![ScalarValue::Utf8(Some(id.to_string()))];
        Ok(self
            .decode_records(self.query(&sql, params).await?)?
            .into_iter()
            .next())
    }

    /// The latest row of every CLI session still `running`.
    pub async fn open_cli_sessions(&self) -> Result<Vec<RunRecord>, ReadError> {
        let sql = latest_records_sql("", "AND status = $1 AND source = $2");
        let params = vec![
            ScalarValue::Utf8(Some(RunStatus::Running.as_str().to_owned())),
            ScalarValue::Utf8(Some(RunSource::Cli.as_str().to_owned())),
        ];
        self.decode_records(self.query(&sql, params).await?)
    }

    fn decode_records(&self, batches: Vec<RecordBatch>) -> Result<Vec<RunRecord>, ReadError> {
        let mut out = Vec::new();
        for batch in &batches {
            let c = Cols(batch);
            let run_ids = c.parsed::<RunId>("run_id")?;
            let seqs = c.u64_or_zero("seq")?;
            let ts = c.ts("ts")?;
            let statuses = c.parsed::<RunStatus>("status")?;
            let sources = c.parsed::<RunSource>("source")?;
            let actors = c.opt_str("actor")?;
            let prompts = c.str("prompt")?;
            let models = c.str("model")?;
            let workspaces = c.opt_str("workspace")?;
            let repos = c.opt_str("repo")?;
            let errors = c.opt_str("error")?;
            for i in 0..batch.num_rows() {
                out.push(RunRecord {
                    run_id: run_ids[i],
                    seq: seqs[i],
                    ts: ts[i],
                    status: statuses[i],
                    source: sources[i],
                    actor: actors[i].clone(),
                    prompt: prompts[i].clone(),
                    model: models[i].clone(),
                    workspace: workspaces[i].clone(),
                    repo: repos[i].clone(),
                    error: errors[i].clone(),
                });
            }
        }
        Ok(out)
    }

    fn decode_runs(&self, batches: Vec<RecordBatch>) -> Result<Vec<RunSummary>, ReadError> {
        let mut out = Vec::new();
        for batch in &batches {
            let c = Cols(batch);
            let run_ids = c.parsed::<RunId>("run_id")?;
            let statuses = c.parsed::<RunStatus>("status")?;
            let sources = c.parsed::<RunSource>("source")?;
            let actors = c.opt_str("actor")?;
            let prompts = c.str("prompt")?;
            let models = c.str("model")?;
            let repos = c.opt_str("repo")?;
            let errors = c.opt_str("error")?;
            let created = c.ts("created_at")?;
            let updated = c.ts("updated_at")?;
            let input = c.u64_or_zero("input_tokens")?;
            let output = c.u64_or_zero("output_tokens")?;
            let cost = cost_micros(&c, "cost_usd")?;
            for i in 0..batch.num_rows() {
                out.push(RunSummary {
                    run_id: run_ids[i],
                    status: statuses[i],
                    source: sources[i],
                    actor: actors[i].clone(),
                    prompt: prompts[i].clone(),
                    model: models[i].clone(),
                    repo: repos[i].clone(),
                    error: errors[i].clone(),
                    created_at: created[i],
                    updated_at: updated[i],
                    input_tokens: input[i],
                    output_tokens: output[i],
                    cost_micros: cost[i],
                });
            }
        }
        Ok(out)
    }

    pub async fn events(
        &self,
        id: RunId,
        after_seq: Option<u64>,
    ) -> Result<Vec<RunEvent>, ReadError> {
        let sql = format!(
            "SELECT * FROM {} WHERE run_id = $1 AND seq > $2 ORDER BY seq",
            table("run_events")
        );
        let after = after_seq.map_or(-1, |s| i64::try_from(s).unwrap_or(i64::MAX));
        let params = vec![
            ScalarValue::Utf8(Some(id.to_string())),
            ScalarValue::Int64(Some(after)),
        ];
        let mut out = Vec::new();
        for batch in self.query(&sql, params).await? {
            for rec in decode_events(&batch)? {
                out.push(rec.to_run_event()?);
            }
        }
        Ok(out)
    }

    /// How many distinct records `namespace` has (a record written twice counts once).
    pub async fn memory_count(&self, namespace: &str) -> Result<usize, ReadError> {
        let sql = format!(
            "SELECT COUNT(DISTINCT record_id) AS n FROM {} WHERE namespace = $1",
            table("memories")
        );
        let params = vec![ScalarValue::Utf8(Some(namespace.to_owned()))];
        let mut n = 0;
        for batch in self.query(&sql, params).await? {
            n += Cols(&batch).u64_or_zero("n")?.iter().sum::<u64>();
        }
        Ok(usize::try_from(n).unwrap_or(usize::MAX))
    }

    /// Every record of `namespace`, oldest first, each id once (the first row written wins).
    pub async fn memory_rows(&self, namespace: &str) -> Result<Vec<MemoryRow>, ReadError> {
        let sql = format!(
            "SELECT * FROM {} WHERE namespace = $1 ORDER BY ts, record_id",
            table("memories")
        );
        let params = vec![ScalarValue::Utf8(Some(namespace.to_owned()))];
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for batch in self.query(&sql, params).await? {
            for row in decode_memories(&batch)? {
                if seen.insert(row.record_id.clone()) {
                    out.push(row);
                }
            }
        }
        Ok(out)
    }

    /// The sum of every committed `rtk_savings` row of `id`.
    pub async fn rtk_savings(&self, id: RunId) -> Result<RtkSavings, ReadError> {
        let sql = format!(
            "SELECT SUM(commands) AS commands, SUM(input_tokens) AS input_tokens, \
                    SUM(output_tokens) AS output_tokens, SUM(saved_tokens) AS saved_tokens \
             FROM {} WHERE run_id = $1",
            table("rtk_savings")
        );
        let params = vec![ScalarValue::Utf8(Some(id.to_string()))];
        let mut total = RtkSavings::default();
        for batch in self.query(&sql, params).await? {
            let c = Cols(&batch);
            total.commands += c.u64_or_zero("commands")?.iter().sum::<u64>();
            total.input_tokens += c.u64_or_zero("input_tokens")?.iter().sum::<u64>();
            total.output_tokens += c.u64_or_zero("output_tokens")?.iter().sum::<u64>();
            total.saved_tokens += c.u64_or_zero("saved_tokens")?.iter().sum::<u64>();
        }
        Ok(total)
    }

    pub async fn usage(&self, q: &UsageQuery) -> Result<UsageSummary, ReadError> {
        let sql = format!(
            "SELECT CAST(CAST(ts AS DATE) AS VARCHAR) AS day, model, COUNT(*) AS calls, \
                    SUM(input_tokens) AS input_tokens, SUM(output_tokens) AS output_tokens, \
                    SUM(cache_read_tokens) AS cache_read_tokens, SUM(cost_usd) AS cost_usd \
             FROM {} WHERE ts >= $1 GROUP BY 1, 2 ORDER BY 1, 2",
            table("model_usage")
        );
        let mut summary = UsageSummary::default();
        for batch in self.query(&sql, vec![ts_param(q.since)]).await? {
            let c = Cols(&batch);
            let days = c.str("day")?;
            let models = c.str("model")?;
            let calls = c.u64_or_zero("calls")?;
            let input = c.u64_or_zero("input_tokens")?;
            let output = c.u64_or_zero("output_tokens")?;
            let cache = c.u64_or_zero("cache_read_tokens")?;
            let cost = cost_micros(&c, "cost_usd")?;
            for i in 0..batch.num_rows() {
                summary.total_cost_micros += cost[i];
                summary.rows.push(UsageRow {
                    day: days[i].clone(),
                    model: models[i].clone(),
                    calls: calls[i],
                    input_tokens: input[i],
                    output_tokens: output[i],
                    cache_read_tokens: cache[i],
                    cost_micros: cost[i],
                });
            }
        }

        let sql = format!(
            "SELECT SUM(saved_tokens) AS saved, SUM(commands) AS commands FROM {} WHERE ts >= $1",
            table("rtk_savings")
        );
        for batch in self.query(&sql, vec![ts_param(q.since)]).await? {
            let c = Cols(&batch);
            summary.rtk_saved_tokens += c.u64_or_zero("saved")?.iter().sum::<u64>();
            summary.rtk_commands += c.u64_or_zero("commands")?.iter().sum::<u64>();
        }
        Ok(summary)
    }
}

/// The latest `runs` row per run, every column.
fn latest_records_sql(run_filter: &str, row_filter: &str) -> String {
    format!(
        "WITH ranked AS ( \
             SELECT run_id, seq, ts, status, source, actor, prompt, model, workspace, repo, \
                    error, ROW_NUMBER() OVER (PARTITION BY run_id ORDER BY seq DESC) AS rn \
             FROM {} {run_filter} \
         ) \
         SELECT run_id, seq, ts, status, source, actor, prompt, model, workspace, repo, error \
         FROM ranked WHERE rn = 1 {row_filter}",
        table("runs")
    )
}

/// Latest status row per run, plus first-seen time and usage totals.
fn runs_sql(run_filter: &str, status_filter: &str, limit: usize) -> String {
    let runs = table("runs");
    let usage = table("model_usage");
    format!(
        "WITH ranked AS ( \
             SELECT run_id, status, source, actor, prompt, model, repo, error, ts, \
                    ROW_NUMBER() OVER (PARTITION BY run_id ORDER BY seq DESC) AS rn, \
                    MIN(ts) OVER (PARTITION BY run_id) AS created_at \
             FROM {runs} {run_filter} \
         ), \
         totals AS ( \
             SELECT run_id, SUM(input_tokens) AS input_tokens, \
                    SUM(output_tokens) AS output_tokens, SUM(cost_usd) AS cost_usd \
             FROM {usage} {run_filter} GROUP BY run_id \
         ) \
         SELECT l.run_id, l.status, l.source, l.actor, l.prompt, l.model, l.repo, l.error, \
                l.created_at, l.ts AS updated_at, \
                t.input_tokens, t.output_tokens, t.cost_usd \
         FROM ranked l LEFT JOIN totals t ON l.run_id = t.run_id \
         WHERE l.rn = 1 {status_filter} \
         ORDER BY l.created_at DESC \
         LIMIT {limit}"
    )
}
