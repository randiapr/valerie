// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The backend's tables behind the [`RunStore`] trait, on the shared Iceberg + RustFS layer
//! ([`valerie_storage`]).
//!
//! - `schema` the backend's table definitions (field ids, `day(ts)` partitioning)
//! - `codec`  backend rows ⇄ Arrow record batches
//! - `reader` the backend's DataFusion SQL queries
//! - `store`  [`IcebergStore`], the `RunStore` implementation

pub mod codec;
pub mod model;
pub mod reader;
pub mod schema;
pub mod store;

use std::sync::Arc;

use async_trait::async_trait;
use valerie_types::{RtkSavings, RunEvent, RunId, RunSummary, UsageSummary};

pub use model::{
    EventRecord, MemoryRow, RtkSavingsRecord, RunQuery, RunRecord, UsageQuery, UsageRecord,
};
pub use store::IcebergStore;
pub use valerie_storage::{
    CatalogConfig, ObjectStore, S3Config, Storage, StorageConfig, WriterConfig,
};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Open(Box<valerie_storage::OpenError>),
    #[error(transparent)]
    Bootstrap(Box<valerie_storage::BootstrapError>),
    #[error(transparent)]
    Write(Box<valerie_storage::WriteError>),
    #[error(transparent)]
    Read(Box<reader::ReadError>),
}

macro_rules! boxed_from {
    ($($ty:ty => $var:ident),* $(,)?) => {$(
        impl From<$ty> for StoreError {
            fn from(e: $ty) -> Self {
                Self::$var(Box::new(e))
            }
        }
    )*};
}

boxed_from!(
    valerie_storage::OpenError => Open,
    valerie_storage::BootstrapError => Bootstrap,
    valerie_storage::WriteError => Write,
    reader::ReadError => Read,
);

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// What the rest of the backend sees. Writes are buffered: call [`RunStore::flush`] when a
/// run ends so its rows become readable.
#[async_trait]
pub trait RunStore: Send + Sync + 'static {
    async fn append_run(&self, r: RunRecord) -> Result<()>;
    async fn append_events(&self, e: Vec<EventRecord>) -> Result<()>;
    async fn append_usage(&self, u: Vec<UsageRecord>) -> Result<()>;
    async fn append_rtk_savings(&self, s: RtkSavingsRecord) -> Result<()>;
    async fn append_memories(&self, m: Vec<MemoryRow>) -> Result<()>;
    async fn flush(&self) -> Result<()>;
    async fn list_runs(&self, q: RunQuery) -> Result<Vec<RunSummary>>;
    async fn get_run(&self, id: RunId) -> Result<Option<RunSummary>>;
    /// The latest committed `runs` row of `id`, complete (for resuming a CLI session).
    async fn run_record(&self, id: RunId) -> Result<Option<RunRecord>>;
    /// The latest committed row of every CLI session still `running`.
    async fn open_cli_sessions(&self) -> Result<Vec<RunRecord>>;
    async fn events(&self, id: RunId, after_seq: Option<u64>) -> Result<Vec<RunEvent>>;
    async fn usage(&self, q: UsageQuery) -> Result<UsageSummary>;
    /// Distinct committed records of a memory namespace.
    async fn memory_count(&self, namespace: &str) -> Result<usize>;
    /// A memory namespace's committed records, oldest first, each id once.
    async fn memory_rows(&self, namespace: &str) -> Result<Vec<MemoryRow>>;
    /// The sum of `id`'s committed `rtk_savings` rows (zero when it has none).
    async fn rtk_savings(&self, id: RunId) -> Result<RtkSavings>;
}

/// Opens the shared storage and starts the backend's store on it.
pub async fn open_store(cfg: &StorageConfig) -> Result<Arc<IcebergStore>> {
    Ok(open_parts(cfg).await?.1)
}

/// [`open_store`], also handing back the [`Storage`] so other consumers (the compression
/// engine) share its catalog and object store.
pub async fn open_parts(cfg: &StorageConfig) -> Result<(Storage, Arc<IcebergStore>)> {
    let storage = Storage::open(cfg).await?;
    let store = Arc::new(IcebergStore::start(&storage).await?);
    Ok((storage, store))
}
