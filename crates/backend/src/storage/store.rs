// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! [`IcebergStore`]: the [`RunStore`] implementation over valerie's Iceberg tables.

use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use valerie_storage::{Storage, TableWriter, bootstrap};
use valerie_types::{RtkSavings, RunEvent, RunId, RunSummary, UsageSummary};

use super::model::{
    EventRecord, MemoryRow, RtkSavingsRecord, RunQuery, RunRecord, UsageQuery, UsageRecord,
};
use super::reader::Reader;
use super::schema::TABLES;
use super::{Result, RunStore};

pub struct IcebergStore {
    runs: TableWriter<RunRecord>,
    events: TableWriter<EventRecord>,
    usage: TableWriter<UsageRecord>,
    rtk: TableWriter<RtkSavingsRecord>,
    memories: TableWriter<MemoryRow>,
    reader: Reader,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl IcebergStore {
    /// Creates any missing backend table on `storage`'s catalog (checking the others), then
    /// starts one writer task per table.
    pub async fn start(storage: &Storage) -> Result<Self> {
        let catalog = storage.catalog.clone();
        bootstrap(catalog.as_ref(), &TABLES).await?;
        let cfg = storage.writer.clone();
        let (runs, t1) = TableWriter::spawn(catalog.clone(), cfg.clone());
        let (events, t2) = TableWriter::spawn(catalog.clone(), cfg.clone());
        let (usage, t3) = TableWriter::spawn(catalog.clone(), cfg.clone());
        let (rtk, t4) = TableWriter::spawn(catalog.clone(), cfg.clone());
        let (memories, t5) = TableWriter::spawn(catalog.clone(), cfg);
        Ok(Self {
            runs,
            events,
            usage,
            rtk,
            memories,
            reader: Reader::new(catalog).await?,
            tasks: Mutex::new(vec![t1, t2, t3, t4, t5]),
        })
    }

    /// Flushes every table and stops the writer tasks. Call on graceful shutdown.
    pub async fn shutdown(&self) -> Result<()> {
        let flushed = self.flush().await;
        for task in self.tasks.lock().await.drain(..) {
            task.abort();
        }
        flushed
    }
}

#[async_trait]
impl RunStore for IcebergStore {
    async fn append_run(&self, r: RunRecord) -> Result<()> {
        Ok(self.runs.append(vec![r]).await?)
    }

    async fn append_events(&self, e: Vec<EventRecord>) -> Result<()> {
        Ok(self.events.append(e).await?)
    }

    async fn append_usage(&self, u: Vec<UsageRecord>) -> Result<()> {
        Ok(self.usage.append(u).await?)
    }

    async fn append_rtk_savings(&self, s: RtkSavingsRecord) -> Result<()> {
        Ok(self.rtk.append(vec![s]).await?)
    }

    async fn append_memories(&self, m: Vec<MemoryRow>) -> Result<()> {
        Ok(self.memories.append(m).await?)
    }

    async fn flush(&self) -> Result<()> {
        // Commit children before parents so a visible run row implies its events are visible.
        let (e, u, k, m) = tokio::join!(
            self.events.flush(),
            self.usage.flush(),
            self.rtk.flush(),
            self.memories.flush()
        );
        e?;
        u?;
        k?;
        m?;
        Ok(self.runs.flush().await?)
    }

    async fn list_runs(&self, q: RunQuery) -> Result<Vec<RunSummary>> {
        Ok(self.reader.list_runs(&q).await?)
    }

    async fn get_run(&self, id: RunId) -> Result<Option<RunSummary>> {
        Ok(self.reader.get_run(id).await?)
    }

    async fn run_record(&self, id: RunId) -> Result<Option<RunRecord>> {
        Ok(self.reader.run_record(id).await?)
    }

    async fn open_cli_sessions(&self) -> Result<Vec<RunRecord>> {
        Ok(self.reader.open_cli_sessions().await?)
    }

    async fn events(&self, id: RunId, after_seq: Option<u64>) -> Result<Vec<RunEvent>> {
        Ok(self.reader.events(id, after_seq).await?)
    }

    async fn usage(&self, q: UsageQuery) -> Result<UsageSummary> {
        Ok(self.reader.usage(&q).await?)
    }

    async fn memory_count(&self, namespace: &str) -> Result<usize> {
        Ok(self.reader.memory_count(namespace).await?)
    }

    async fn memory_rows(&self, namespace: &str) -> Result<Vec<MemoryRow>> {
        Ok(self.reader.memory_rows(namespace).await?)
    }

    async fn rtk_savings(&self, id: RunId) -> Result<RtkSavings> {
        Ok(self.reader.rtk_savings(id).await?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jiff::{SignedDuration, Timestamp};
    use valerie_types::{AgentEvent, RtkSavings, RunSource, RunStatus, Usage};

    use super::*;
    use crate::storage::{CatalogConfig, MemoryRow, StorageConfig, open_store};
    use valerie_storage::catalog::ObjectCatalog;
    use valerie_storage::{ObjectStore, WriterConfig};

    fn run_record(run_id: RunId) -> RunRecord {
        RunRecord {
            run_id,
            seq: 0,
            ts: Timestamp::now(),
            status: RunStatus::Queued,
            source: RunSource::Backend,
            actor: Some("tester".into()),
            prompt: "summarize the README".into(),
            model: "claude-opus-5-5".into(),
            workspace: None,
            repo: None,
            error: None,
        }
    }

    async fn memory_store() -> Arc<IcebergStore> {
        open_store(&StorageConfig {
            catalog: CatalogConfig::Memory,
            ..StorageConfig::default()
        })
        .await
        .expect("memory store opens")
    }

    #[tokio::test]
    async fn memories_are_counted_and_read_back_once_in_order() {
        let store = memory_store().await;
        let row = |ns: &str, id: &str, secs: i64, text: &str| MemoryRow {
            namespace: ns.into(),
            record_id: id.into(),
            ts: Timestamp::from_second(1_764_000_000 + secs).unwrap(),
            kind: "user".into(),
            text: text.into(),
            project: "github.com/acme/shop".into(),
            run_id: Some(RunId::new()),
            actor: Some("alice@example.com".into()),
        };
        store
            .append_memories(vec![
                row("p-a", "r/2/user", 20, "second"),
                row("p-a", "r/1/user", 10, "first"),
                row("p-b", "r/1/user", 5, "other project"),
            ])
            .await
            .unwrap();
        assert_eq!(
            store.memory_count("p-a").await.unwrap(),
            0,
            "not committed yet"
        );
        store.flush().await.unwrap();
        // The same record written again (a retried store) counts and reads once.
        store
            .append_memories(vec![row("p-a", "r/1/user", 30, "first, again")])
            .await
            .unwrap();
        store.flush().await.unwrap();

        assert_eq!(store.memory_count("p-a").await.unwrap(), 2);
        assert_eq!(store.memory_count("p-b").await.unwrap(), 1);
        assert_eq!(store.memory_count("p-none").await.unwrap(), 0);
        let rows = store.memory_rows("p-a").await.unwrap();
        let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            texts,
            ["first", "second"],
            "oldest first, the first copy wins"
        );
        assert_eq!(rows[0].actor.as_deref(), Some("alice@example.com"));
    }

    #[tokio::test]
    async fn write_flush_read_back() {
        let store = memory_store().await;
        let run_id = RunId::new();
        let queued = run_record(run_id);
        let running = queued.transition(RunStatus::Running, None);
        let done = running.transition(RunStatus::Succeeded, None);
        for r in [queued, running, done] {
            store.append_run(r).await.unwrap();
        }

        let events: Vec<EventRecord> = [
            AgentEvent::AssistantMessage {
                text: "hello".into(),
            },
            AgentEvent::ToolResult {
                call_id: "c1".into(),
                name: "shell".into(),
                output: "README.md".into(),
                is_error: false,
                exit_code: Some(0),
                rewritten: Some("rtk ls".into()),
            },
        ]
        .into_iter()
        .enumerate()
        .map(|(seq, event)| {
            EventRecord::from(&RunEvent {
                run_id,
                seq: seq as u64,
                ts: Timestamp::now(),
                event,
            })
        })
        .collect();
        store.append_events(events).await.unwrap();
        store
            .append_usage(vec![UsageRecord {
                run_id,
                ts: Timestamp::now(),
                usage: Usage {
                    provider: "anthropic".into(),
                    model: "claude-opus-5-5".into(),
                    input_tokens: 1_000,
                    output_tokens: 200,
                    cost_micros: 8_000,
                    ..Default::default()
                },
            }])
            .await
            .unwrap();
        store
            .append_rtk_savings(RtkSavingsRecord {
                run_id,
                ts: Timestamp::now(),
                savings: RtkSavings {
                    commands: 3,
                    input_tokens: 900,
                    output_tokens: 100,
                    saved_tokens: 800,
                },
            })
            .await
            .unwrap();

        // Nothing is visible before the flush commits.
        assert!(store.get_run(run_id).await.unwrap().is_none());
        store.flush().await.unwrap();

        let run = store.get_run(run_id).await.unwrap().expect("run exists");
        assert_eq!(run.status, RunStatus::Succeeded, "latest transition wins");
        assert_eq!(run.input_tokens, 1_000);
        assert_eq!(run.cost_micros, 8_000);
        assert!(run.created_at <= run.updated_at);

        let listed = store.list_runs(RunQuery::default()).await.unwrap();
        assert_eq!(listed.len(), 1);
        let failed = store
            .list_runs(RunQuery {
                status: Some(RunStatus::Failed),
                ..RunQuery::default()
            })
            .await
            .unwrap();
        assert!(failed.is_empty());

        let evs = store.events(run_id, None).await.unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].seq, 0);
        assert_eq!(store.events(run_id, Some(0)).await.unwrap().len(), 1);

        let usage = store
            .usage(UsageQuery {
                since: Timestamp::now() - SignedDuration::from_hours(24),
            })
            .await
            .unwrap();
        assert_eq!(usage.total_cost_micros, 8_000);
        assert_eq!(usage.rows.len(), 1);
        assert_eq!(usage.rtk_saved_tokens, 800);

        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn empty_tables_read_as_empty() {
        let store = memory_store().await;
        assert!(
            store
                .list_runs(RunQuery::default())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(store.events(RunId::new(), None).await.unwrap().is_empty());
        let usage = store
            .usage(UsageQuery {
                since: Timestamp::now() - SignedDuration::from_hours(24),
            })
            .await
            .unwrap();
        assert_eq!(usage, UsageSummary::default());
    }

    /// The catalog keeps table pointers across restarts (local disk stands in for RustFS).
    #[tokio::test]
    async fn catalog_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let open = || async {
            let catalog = Arc::new(ObjectCatalog::on_disk(dir.path()).unwrap());
            let storage = Storage::new(catalog, ObjectStore::memory(), WriterConfig::default());
            IcebergStore::start(&storage).await.unwrap()
        };

        let run_id = RunId::new();
        let first = open().await;
        first.append_run(run_record(run_id)).await.unwrap();
        first.shutdown().await.unwrap();
        drop(first);

        let second = open().await;
        let run = second.get_run(run_id).await.unwrap().expect("persisted");
        assert_eq!(run.status, RunStatus::Queued);
        second.shutdown().await.unwrap();
    }

    /// Needs RustFS: `docker compose -f deploy/docker-compose.yml up -d` and the
    /// `VALERIE_S3_*` env vars, then `cargo test -p valerie-backend -- --ignored`.
    #[tokio::test]
    #[ignore = "requires RustFS"]
    async fn rustfs_round_trip() {
        let cfg = StorageConfig {
            catalog: CatalogConfig::s3(
                std::env::var("VALERIE_TEST_WAREHOUSE")
                    .unwrap_or_else(|_| "s3://valerie-warehouse/test".to_owned()),
                crate::storage::S3Config {
                    endpoint: std::env::var("VALERIE_S3_ENDPOINT")
                        .unwrap_or_else(|_| "http://localhost:9000".to_owned()),
                    region: "us-east-1".to_owned(),
                    path_style: true,
                },
            ),
            ..StorageConfig::default()
        };
        let store = open_store(&cfg).await.expect("RustFS reachable");
        let run_id = RunId::new();
        store.append_run(run_record(run_id)).await.unwrap();
        // Project memory's source of truth lives on RustFS too.
        let namespace = format!("p-rustfs-{run_id}");
        store
            .append_memories(vec![MemoryRow {
                namespace: namespace.clone(),
                record_id: format!("{run_id}/1/user"),
                ts: Timestamp::now(),
                kind: "user".into(),
                text: "Alice said, \"staging is on 6543\"".into(),
                project: "github.com/acme/shop".into(),
                run_id: Some(run_id),
                actor: Some("alice@example.com".into()),
            }])
            .await
            .unwrap();
        store.flush().await.unwrap();
        assert!(store.get_run(run_id).await.unwrap().is_some());
        assert_eq!(store.memory_count(&namespace).await.unwrap(), 1);
        assert_eq!(
            store.memory_rows(&namespace).await.unwrap()[0].run_id,
            Some(run_id)
        );
        store.shutdown().await.unwrap();
    }

    /// Starting twice on one catalog finds the tables and checks their schemas.
    #[tokio::test]
    async fn start_is_idempotent() {
        let storage = Storage::open(&StorageConfig::default()).await.unwrap();
        IcebergStore::start(&storage).await.unwrap();
        IcebergStore::start(&storage).await.unwrap();
    }

    #[tokio::test]
    async fn rtk_savings_sum_one_runs_rows() {
        let store = memory_store().await;
        let (mine, other) = (RunId::new(), RunId::new());
        for (run_id, saved) in [(mine, 100), (mine, 50), (other, 4000)] {
            store
                .append_rtk_savings(RtkSavingsRecord {
                    run_id,
                    ts: Timestamp::now(),
                    savings: RtkSavings {
                        commands: 1,
                        input_tokens: saved * 3,
                        output_tokens: saved * 2,
                        saved_tokens: saved,
                    },
                })
                .await
                .unwrap();
        }
        store.flush().await.unwrap();
        assert_eq!(
            store.rtk_savings(mine).await.unwrap(),
            RtkSavings {
                commands: 2,
                input_tokens: 450,
                output_tokens: 300,
                saved_tokens: 150,
            }
        );
        assert_eq!(
            store.rtk_savings(RunId::new()).await.unwrap(),
            RtkSavings::default()
        );
    }
}
