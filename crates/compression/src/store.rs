// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! What the engine keeps: each shortened block's original text as an object on RustFS, and a
//! row per stored block in the `compressed_blocks` Iceberg table (which blocks were shortened,
//! how, and where their original lives).

use chrono::{DateTime, Utc};
use valerie_storage::TableDef;
use valerie_storage::codec::{Row, display_col, i64_col, opt_str_col, sat, str_col, ts_col};
use valerie_storage::datafusion::arrow::array::ArrayRef;
use valerie_storage::datafusion::arrow::error::ArrowError;
use valerie_storage::table::{long, opt, req, string, timestamptz};
use valerie_types::RunId;

use crate::engine::marker::BlockId;

/// Bump when the object layout changes; old objects stay readable under the old prefix.
const LAYOUT: &str = "compression/v1";

/// Where the original of block `id` of run `run` is stored.
pub fn object_key(run: RunId, id: BlockId) -> String {
    format!("{LAYOUT}/{run}/{id}")
}

/// Field ids are fixed forever: add new fields with new ids, never reuse or renumber one.
pub const COMPRESSED_BLOCKS: TableDef = TableDef {
    name: "compressed_blocks",
    ts_field_id: 2,
    sort_by: &[1, 2],
    fields: || {
        vec![
            req(1, "run_id", string()),
            req(2, "ts", timestamptz()),
            req(3, "block_id", string()),
            opt(4, "tool", string()),
            req(5, "vendor", string()),
            req(6, "shape", string()),
            req(7, "strategy", string()),
            req(8, "original_tokens", long()),
            req(9, "compressed_tokens", long()),
            req(10, "object_key", string()),
        ]
    },
};

/// One row per block the first time it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockRow {
    pub run_id: RunId,
    pub ts: DateTime<Utc>,
    pub block_id: BlockId,
    pub tool: Option<String>,
    pub vendor: &'static str,
    pub shape: &'static str,
    pub strategy: &'static str,
    pub original_tokens: u64,
    pub compressed_tokens: u64,
    pub object_key: String,
}

impl Row for BlockRow {
    const TABLE: &'static TableDef = &COMPRESSED_BLOCKS;

    fn columns(rows: &[Self]) -> Result<Vec<ArrayRef>, ArrowError> {
        Ok(vec![
            display_col(rows, |r| r.run_id),
            ts_col(rows, |r| r.ts),
            display_col(rows, |r| r.block_id),
            opt_str_col(rows, |r| r.tool.as_deref()),
            str_col(rows, |r| r.vendor),
            str_col(rows, |r| r.shape),
            str_col(rows, |r| r.strategy),
            i64_col(rows, |r| sat(r.original_tokens)),
            i64_col(rows, |r| sat(r.compressed_tokens)),
            str_col(rows, |r| &r.object_key),
        ])
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use valerie_storage::codec::to_batch;
    use valerie_storage::iceberg::arrow::schema_to_arrow_schema;

    use super::*;

    #[test]
    fn every_row_type_matches_its_schema() {
        let id = BlockId::of("x");
        let run = RunId::new();
        let row = BlockRow {
            run_id: run,
            ts: Utc::now(),
            block_id: id,
            tool: Some("shell".into()),
            vendor: "anthropic",
            shape: "repetitive",
            strategy: "head-tail",
            original_tokens: 9_000,
            compressed_tokens: 700,
            object_key: object_key(run, id),
        };
        let schema = Arc::new(schema_to_arrow_schema(&COMPRESSED_BLOCKS.schema()).unwrap());
        let batch = to_batch(&[row], schema).unwrap();
        assert_eq!(batch.num_rows(), 1);
        COMPRESSED_BLOCKS.creation().unwrap();
    }

    #[test]
    fn keys_are_scoped_by_run() {
        let id = BlockId::of("x");
        let (a, b) = (RunId::new(), RunId::new());
        assert_ne!(object_key(a, id), object_key(b, id));
        assert!(object_key(a, id).starts_with("compression/v1/"));
        assert!(object_key(a, id).ends_with(&id.to_string()));
    }
}
