// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The backend's Iceberg tables. Field ids are fixed forever: add new fields with new ids and
//! never reuse or renumber an id.

use valerie_storage::TableDef;
use valerie_storage::table::{boolean, decimal, int, long, opt, req, string, timestamptz};

pub const RUNS: TableDef = TableDef {
    name: "runs",
    ts_field_id: 3,
    sort_by: &[1, 2],
    fields: || {
        vec![
            req(1, "run_id", string()),
            req(2, "seq", long()),
            req(3, "ts", timestamptz()),
            req(4, "status", string()),
            req(5, "source", string()),
            opt(6, "actor", string()),
            req(7, "prompt", string()),
            req(8, "model", string()),
            opt(9, "workspace", string()),
            opt(10, "repo", string()),
            opt(11, "error", string()),
        ]
    },
};

pub const RUN_EVENTS: TableDef = TableDef {
    name: "run_events",
    ts_field_id: 3,
    sort_by: &[1, 2],
    fields: || {
        vec![
            req(1, "run_id", string()),
            req(2, "seq", long()),
            req(3, "ts", timestamptz()),
            req(4, "kind", string()),
            opt(5, "tool_name", string()),
            req(6, "payload", string()),
            opt(7, "output_bytes", long()),
            opt(8, "exit_code", int()),
            opt(9, "rtk_rewritten", boolean()),
        ]
    },
};

pub const MODEL_USAGE: TableDef = TableDef {
    name: "model_usage",
    ts_field_id: 2,
    sort_by: &[2],
    fields: || {
        vec![
            req(1, "run_id", string()),
            req(2, "ts", timestamptz()),
            req(3, "provider", string()),
            req(4, "model", string()),
            req(5, "input_tokens", long()),
            req(6, "output_tokens", long()),
            req(7, "cache_read_tokens", long()),
            req(8, "cache_write_tokens", long()),
            req(9, "cost_usd", decimal(18, COST_SCALE)),
        ]
    },
};

/// Token savings: one row per finished server run (local rtk) and one per gateway call the
/// compression engine shortened.
pub const RTK_SAVINGS: TableDef = TableDef {
    name: "rtk_savings",
    ts_field_id: 2,
    sort_by: &[2],
    fields: || {
        vec![
            req(1, "run_id", string()),
            req(2, "ts", timestamptz()),
            req(3, "commands", long()),
            req(4, "input_tokens", long()),
            req(5, "output_tokens", long()),
            req(6, "saved_tokens", long()),
        ]
    },
};

/// Long-term project memory records: the source of truth the memvid index is rebuilt from.
pub const MEMORIES: TableDef = TableDef {
    name: "memories",
    ts_field_id: 3,
    // A namespace's records together, in order: what a rebuild reads.
    sort_by: &[1, 3],
    fields: || {
        vec![
            req(1, "namespace", string()),
            req(2, "record_id", string()),
            req(3, "ts", timestamptz()),
            req(4, "kind", string()),
            req(5, "text", string()),
            req(6, "project", string()),
            opt(7, "run_id", string()),
            opt(8, "actor", string()),
        ]
    },
};

/// The tables the backend writes.
pub const TABLES: [&TableDef; 5] = [&RUNS, &RUN_EVENTS, &MODEL_USAGE, &RTK_SAVINGS, &MEMORIES];

/// `cost_usd` is `decimal(18, 6)`: its unscaled value is exactly micro-dollars.
pub const COST_SCALE: u32 = 6;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_has_a_valid_creation() {
        for t in TABLES {
            let c = t.creation().unwrap();
            assert_eq!(c.name, t.name);
            let ts = c.schema.field_by_name("ts").expect("ts column");
            assert_eq!(ts.id, t.ts_field_id);
        }
    }
}
