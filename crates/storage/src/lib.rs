// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! valerie's shared storage layer: append-only Apache Iceberg tables and plain objects, both on
//! S3 (RustFS) or in memory.
//!
//! - [`config`]    `[storage]` settings: catalog kind, S3 endpoint, flush policy
//! - [`catalog`]   [`catalog::ObjectCatalog`], the Iceberg catalog: table pointers as objects next
//!   to the warehouse (S3/RustFS, or in memory), no catalog database
//! - [`table`]     [`TableDef`]: a table's name, schema, `day(ts)` partitioning and sort order
//! - [`bootstrap`] idempotent namespace/table creation and schema checks
//! - [`codec`]     the [`Row`] trait plus Arrow column builders and a cast-tolerant decoder
//! - [`writer`]    one batched [`TableWriter`] task per table
//! - [`query`]     DataFusion SQL over the tables, with bound parameters only
//! - [`objects`]   [`ObjectStore`]: plain objects next to the warehouse (blobs too big or too
//!   hot for a table)
//!
//! Consumers define their own tables ([`TableDef`] + [`Row`]) and bootstrap them on the shared
//! catalog. Iceberg only supports appends, so every table is append-only, and field ids are
//! fixed forever: add a column with a new id, never reuse or renumber one.

pub mod bootstrap;
pub mod catalog;
pub mod codec;
pub mod config;
pub mod objects;
pub mod query;
pub mod table;
pub mod writer;

use std::sync::Arc;

pub use bootstrap::{BootstrapError, bootstrap};
pub use catalog::CatalogError;
pub use codec::{Cols, DecodeError, Row};
pub use config::{
    CatalogConfig, ENV_S3_ACCESS_KEY_ID, ENV_S3_SECRET_ACCESS_KEY, S3Config, StorageConfig,
};
pub use objects::{ObjectError, ObjectStore};
pub use query::{Query, QueryError};
pub use table::{NAMESPACE, TableDef};
pub use writer::{TableWriter, WriteError, WriterConfig};

/// Re-exported so table definitions and row codecs downstream use the exact versions here.
pub use datafusion;
pub use iceberg;

/// The catalog, the object store and the writer settings, built once per process and shared by
/// every consumer. In memory mode they must share one instance: separate in-memory catalogs or
/// object stores would not see each other's data.
#[derive(Clone)]
pub struct Storage {
    pub catalog: Arc<dyn iceberg::Catalog>,
    pub objects: ObjectStore,
    pub writer: WriterConfig,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Objects(#[from] ObjectError),
}

impl Storage {
    pub fn new(
        catalog: Arc<dyn iceberg::Catalog>,
        objects: ObjectStore,
        writer: WriterConfig,
    ) -> Self {
        Self {
            catalog,
            objects,
            writer,
        }
    }

    /// Builds the catalog and the object store `cfg` describes. Tables are created by each
    /// consumer's [`bootstrap`].
    pub async fn open(cfg: &StorageConfig) -> Result<Self, OpenError> {
        Ok(Self {
            catalog: catalog::build_catalog(&cfg.catalog).await?,
            objects: ObjectStore::open(&cfg.catalog)?,
            writer: cfg.writer_config(),
        })
    }
}
