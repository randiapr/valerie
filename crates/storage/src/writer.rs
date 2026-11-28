// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! One writer task per table. Rows are buffered and committed to Iceberg in batches, because
//! every Iceberg commit writes new Parquet + manifest + metadata files.
//!
//! A flush happens when the buffer reaches `flush_rows`, when the oldest buffered row is older
//! than `flush_interval`, on an explicit [`TableWriter::flush`], and when the last handle is
//! dropped. One writer per table per process means commits never race each other; iceberg's
//! `Transaction::commit` retries retryable catalog errors on its own.

use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use datafusion::parquet::basic::{Compression, ZstdLevel};
use datafusion::parquet::file::properties::WriterProperties;
use iceberg::Catalog;
use iceberg::arrow::{RecordBatchPartitionSplitter, schema_to_arrow_schema};
use iceberg::spec::DataFileFormat;
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder;
use iceberg::writer::file_writer::ParquetWriterBuilder;
use iceberg::writer::file_writer::location_generator::{
    DefaultFileNameGenerator, DefaultLocationGenerator,
};
use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
use iceberg::writer::partitioning::PartitioningWriter;
use iceberg::writer::partitioning::fanout_writer::FanoutWriter;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::codec::{Row, to_batch};

#[derive(Debug, Clone)]
pub struct WriterConfig {
    pub flush_rows: usize,
    pub flush_interval: Duration,
    /// Rows kept while commits keep failing; the oldest are dropped beyond this.
    pub max_buffered_rows: usize,
    pub channel_capacity: usize,
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            flush_rows: 5_000,
            flush_interval: Duration::from_secs(10),
            max_buffered_rows: 200_000,
            channel_capacity: 1_024,
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum WriteError {
    #[error("writer for `{0}` has stopped")]
    Closed(&'static str),
    #[error("committing to `{table}` failed: {message}")]
    Commit {
        table: &'static str,
        message: String,
    },
}

enum Msg<R> {
    Append(Vec<R>),
    Flush(oneshot::Sender<Result<(), WriteError>>),
}

/// Cheap, cloneable handle to a table's writer task.
pub struct TableWriter<R> {
    tx: mpsc::Sender<Msg<R>>,
}

impl<R> Clone for TableWriter<R> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
        }
    }
}

impl<R: Row> TableWriter<R> {
    pub fn spawn(catalog: Arc<dyn Catalog>, cfg: WriterConfig) -> (Self, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(cfg.channel_capacity);
        let task = WriterTask::<R> {
            catalog,
            cfg,
            buf: Vec::new(),
            oldest: None,
            _row: PhantomData,
        };
        (Self { tx }, tokio::spawn(task.run(rx)))
    }

    /// Queues rows; waits only if the channel is full (backpressure).
    pub async fn append(&self, rows: Vec<R>) -> Result<(), WriteError> {
        if rows.is_empty() {
            return Ok(());
        }
        self.tx
            .send(Msg::Append(rows))
            .await
            .map_err(|_| WriteError::Closed(R::TABLE.name))
    }

    /// Commits everything queued so far and waits for the commit.
    pub async fn flush(&self) -> Result<(), WriteError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Flush(reply))
            .await
            .map_err(|_| WriteError::Closed(R::TABLE.name))?;
        rx.await.map_err(|_| WriteError::Closed(R::TABLE.name))?
    }
}

struct WriterTask<R> {
    catalog: Arc<dyn Catalog>,
    cfg: WriterConfig,
    buf: Vec<R>,
    /// When the oldest unflushed row arrived (or the last failed attempt).
    oldest: Option<Instant>,
    _row: PhantomData<R>,
}

impl<R: Row> WriterTask<R> {
    async fn run(mut self, mut rx: mpsc::Receiver<Msg<R>>) {
        let tick_every = (self.cfg.flush_interval / 4).max(Duration::from_millis(100));
        let mut tick = tokio::time::interval(tick_every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(Msg::Append(rows)) => {
                        if self.buf.is_empty() {
                            self.oldest = Some(Instant::now());
                        }
                        self.buf.extend(rows);
                        self.enforce_cap();
                        if self.buf.len() >= self.cfg.flush_rows {
                            let _ = self.flush().await;
                        }
                    }
                    Some(Msg::Flush(reply)) => {
                        let _ = reply.send(self.flush().await);
                    }
                    None => {
                        if let Err(e) = self.flush().await {
                            tracing::error!(table = R::TABLE.name, error = %e,
                                rows = self.buf.len(), "final flush failed; rows lost");
                        }
                        return;
                    }
                },
                _ = tick.tick() => {
                    if self.oldest.is_some_and(|t| t.elapsed() >= self.cfg.flush_interval) {
                        let _ = self.flush().await;
                    }
                }
            }
        }
    }

    fn enforce_cap(&mut self) {
        let over = self.buf.len().saturating_sub(self.cfg.max_buffered_rows);
        if over > 0 {
            self.buf.drain(..over);
            tracing::error!(
                table = R::TABLE.name,
                dropped = over,
                "write buffer full while commits fail; dropped oldest rows"
            );
        }
    }

    async fn flush(&mut self) -> Result<(), WriteError> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        match commit(self.catalog.as_ref(), &self.buf).await {
            Ok(files) => {
                tracing::debug!(
                    table = R::TABLE.name,
                    rows = self.buf.len(),
                    files,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "committed"
                );
                self.buf.clear();
                self.oldest = None;
                Ok(())
            }
            Err(e) => {
                // Keep the rows and retry after another interval.
                self.oldest = Some(Instant::now());
                tracing::warn!(table = R::TABLE.name, rows = self.buf.len(), error = %e,
                    "commit failed; will retry");
                Err(WriteError::Commit {
                    table: R::TABLE.name,
                    message: e.to_string(),
                })
            }
        }
    }
}

/// Writes `rows` as Parquet data files (one per `day(ts)` partition) and fast-appends them in
/// a single snapshot. Returns the number of data files written.
async fn commit<R: Row>(catalog: &dyn Catalog, rows: &[R]) -> anyhow::Result<usize> {
    // Reload so the commit builds on the latest snapshot.
    let table = catalog.load_table(&R::TABLE.ident()).await?;
    let metadata = table.metadata();
    let schema = metadata.current_schema().clone();
    let batch = to_batch(rows, Arc::new(schema_to_arrow_schema(&schema)?))?;

    let splitter = RecordBatchPartitionSplitter::try_new_with_computed_values(
        schema.clone(),
        metadata.default_partition_spec().clone(),
    )?;
    let parts = splitter.split(&batch)?;

    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::default()))
        .build();
    let file_names = DefaultFileNameGenerator::new(
        "valerie".to_owned(),
        // Unique per commit so names never collide across flushes or restarts.
        Some(uuid::Uuid::now_v7().to_string()),
        DataFileFormat::Parquet,
    );
    let rolling = RollingFileWriterBuilder::new_with_default_file_size(
        ParquetWriterBuilder::new(props, schema),
        table.file_io().clone(),
        DefaultLocationGenerator::new(metadata)?,
        file_names,
    );
    let mut writer = FanoutWriter::new(DataFileWriterBuilder::new(rolling));
    for (key, part) in parts {
        writer.write(key, part).await?;
    }
    let data_files = writer.close().await?;
    let n = data_files.len();

    let tx = Transaction::new(&table);
    let tx = tx.fast_append().add_data_files(data_files).apply(tx)?;
    tx.commit(catalog).await?;
    Ok(n)
}
