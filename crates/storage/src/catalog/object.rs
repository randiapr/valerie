// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! [`ObjectCatalog`]: an Iceberg catalog whose only state is objects in an [`ObjectStore`].
//!
//! ```text
//! <ns>/.namespace       {"properties": {...}}                  one per namespace
//! <ns>/<table>.table    {"metadata_location": "<url>"}         one per table
//! ```
//!
//! A table's metadata and data files live where Iceberg puts them, by default
//! `<warehouse>/tables/<ns>/<table>/`, written through the catalog's `FileIO`.
//!
//! **Commits.** `update_table` writes the new metadata file (its name is unique), then swaps the
//! table's pointer. Where the store enforces `If-Match` (S3, RustFS), the swap is conditional on
//! the ETag read at the start, so a concurrent commit by another process makes this one fail
//! with a retryable `CatalogCommitConflicts`, which `Transaction::commit` retries. Where it
//! doesn't (memory, local disk), commits are serialized by an in-process lock, so those stores
//! are for one process only. Creating a namespace or a table is `If-None-Match: *` everywhere.

use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use iceberg::io::{FileIO, FileIOBuilder, LocalFsStorageFactory};
use iceberg::spec::{TableMetadata, TableMetadataBuilder};
use iceberg::table::Table;
use iceberg::{
    Catalog, Error, ErrorKind, MetadataLocation, Namespace, NamespaceIdent, Result, Runtime,
    TableCommit, TableCreation, TableIdent,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::CatalogError;
use crate::objects::{ObjectError, ObjectStore};

const NAMESPACE_MARKER: &str = ".namespace";
const TABLE_SUFFIX: &str = ".table";
/// Folder under the warehouse that new tables go to.
const TABLES_DIR: &str = "tables";

#[derive(Serialize, Deserialize)]
struct NamespaceDoc {
    #[serde(default)]
    properties: HashMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct TablePointer {
    metadata_location: String,
}

pub struct ObjectCatalog {
    pointers: ObjectStore,
    file_io: FileIO,
    /// URL tables are created under (`<warehouse>/tables/...`), without a trailing slash.
    warehouse: String,
    runtime: Runtime,
    /// Serializes writes in this process (the only protection where `If-Match` isn't enforced).
    lock: Mutex<()>,
}

impl std::fmt::Debug for ObjectCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectCatalog")
            .field("warehouse", &self.warehouse)
            .finish_non_exhaustive()
    }
}

impl ObjectCatalog {
    /// A catalog keeping its pointers in `pointers` and creating tables under `warehouse`
    /// through `file_io`. Must be called inside a tokio runtime.
    pub fn new(
        pointers: ObjectStore,
        file_io: FileIO,
        warehouse: impl Into<String>,
    ) -> Result<Self> {
        Ok(Self {
            pointers,
            file_io,
            warehouse: warehouse.into().trim_end_matches('/').to_owned(),
            runtime: Runtime::try_current()?,
            lock: Mutex::new(()),
        })
    }

    /// A catalog entirely in `dir` on local disk (pointers in `dir/catalog`, tables in
    /// `dir/tables`), for one process. For tests and single-machine experiments.
    pub fn on_disk(dir: &Path) -> std::result::Result<Self, CatalogError> {
        let pointers = ObjectStore::on_disk(&dir.join(crate::objects::CATALOG_DIR))?;
        let file_io = FileIOBuilder::new(Arc::new(LocalFsStorageFactory)).build();
        Ok(Self::new(
            pointers,
            file_io,
            format!("file://{}", dir.display()),
        )?)
    }

    fn namespace_dir(ns: &NamespaceIdent) -> Result<String> {
        if ns.is_empty() {
            return Err(Error::new(ErrorKind::DataInvalid, "empty namespace"));
        }
        for part in ns.iter() {
            check_name(part)?;
        }
        Ok(ns.join("/"))
    }

    fn namespace_key(ns: &NamespaceIdent) -> Result<String> {
        Ok(format!("{}/{NAMESPACE_MARKER}", Self::namespace_dir(ns)?))
    }

    fn table_key(table: &TableIdent) -> Result<String> {
        check_name(table.name())?;
        Ok(format!(
            "{}/{}{TABLE_SUFFIX}",
            Self::namespace_dir(table.namespace())?,
            table.name()
        ))
    }

    async fn require_namespace(&self, ns: &NamespaceIdent) -> Result<()> {
        if self.namespace_exists(ns).await? {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::NamespaceNotFound,
                format!("namespace {ns:?} does not exist"),
            ))
        }
    }

    async fn read_pointer(&self, table: &TableIdent) -> Result<(TablePointer, Option<String>)> {
        let Some((bytes, etag)) = self
            .pointers
            .get_with_etag(&Self::table_key(table)?)
            .await
            .map_err(storage)?
        else {
            return Err(Error::new(
                ErrorKind::TableNotFound,
                format!("table {table} does not exist"),
            ));
        };
        Ok((decode(&bytes)?, etag))
    }

    async fn table(&self, ident: TableIdent, metadata_location: String) -> Result<Table> {
        let metadata = TableMetadata::read_from(&self.file_io, &metadata_location).await?;
        self.build(ident, metadata, metadata_location)
    }

    fn build(&self, ident: TableIdent, metadata: TableMetadata, location: String) -> Result<Table> {
        Table::builder()
            .identifier(ident)
            .metadata(metadata)
            .metadata_location(location)
            .file_io(self.file_io.clone())
            .runtime(self.runtime.clone())
            .build()
    }

    /// Writes a new pointer for `table` only if it has none.
    async fn create_pointer(&self, table: &TableIdent, metadata_location: &str) -> Result<()> {
        let pointer = encode(&TablePointer {
            metadata_location: metadata_location.to_owned(),
        })?;
        if self
            .pointers
            .put_if_absent(&Self::table_key(table)?, pointer)
            .await
            .map_err(storage)?
        {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::TableAlreadyExists,
                format!("table {table} already exists"),
            ))
        }
    }
}

#[async_trait]
impl Catalog for ObjectCatalog {
    async fn list_namespaces(
        &self,
        parent: Option<&NamespaceIdent>,
    ) -> Result<Vec<NamespaceIdent>> {
        if let Some(parent) = parent {
            self.require_namespace(parent).await?;
        }
        let parent: Vec<&str> = parent
            .map(|p| p.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let marker = format!("/{NAMESPACE_MARKER}");
        let mut out = Vec::new();
        for key in self.pointers.list("", true).await.map_err(storage)? {
            let Some(dir) = key.strip_suffix(&marker) else {
                continue;
            };
            let parts: Vec<&str> = dir.split('/').collect();
            // Immediate children of `parent` only.
            if parts.len() == parent.len() + 1 && parts[..parent.len()] == parent[..] {
                out.push(NamespaceIdent::from_strs(parts)?);
            }
        }
        Ok(out)
    }

    async fn create_namespace(
        &self,
        ns: &NamespaceIdent,
        properties: HashMap<String, String>,
    ) -> Result<Namespace> {
        let key = Self::namespace_key(ns)?;
        if let Some(parent) = ns.parent() {
            self.require_namespace(&parent).await?;
        }
        let doc = encode(&NamespaceDoc {
            properties: properties.clone(),
        })?;
        if !self
            .pointers
            .put_if_absent(&key, doc)
            .await
            .map_err(storage)?
        {
            return Err(Error::new(
                ErrorKind::NamespaceAlreadyExists,
                format!("namespace {ns:?} already exists"),
            ));
        }
        Ok(Namespace::with_properties(ns.clone(), properties))
    }

    async fn get_namespace(&self, ns: &NamespaceIdent) -> Result<Namespace> {
        let Some(bytes) = self
            .pointers
            .get(&Self::namespace_key(ns)?)
            .await
            .map_err(storage)?
        else {
            return Err(Error::new(
                ErrorKind::NamespaceNotFound,
                format!("namespace {ns:?} does not exist"),
            ));
        };
        let doc: NamespaceDoc = decode(&bytes)?;
        Ok(Namespace::with_properties(ns.clone(), doc.properties))
    }

    async fn namespace_exists(&self, ns: &NamespaceIdent) -> Result<bool> {
        self.pointers
            .exists(&Self::namespace_key(ns)?)
            .await
            .map_err(storage)
    }

    async fn update_namespace(
        &self,
        ns: &NamespaceIdent,
        properties: HashMap<String, String>,
    ) -> Result<()> {
        let _guard = self.lock.lock().await;
        self.require_namespace(ns).await?;
        let doc = encode(&NamespaceDoc { properties })?;
        self.pointers
            .put(&Self::namespace_key(ns)?, doc)
            .await
            .map_err(storage)
    }

    async fn drop_namespace(&self, ns: &NamespaceIdent) -> Result<()> {
        let _guard = self.lock.lock().await;
        self.require_namespace(ns).await?;
        let dir = Self::namespace_dir(ns)?;
        let inside = self
            .pointers
            .list(&format!("{dir}/"), true)
            .await
            .map_err(storage)?;
        if inside
            .iter()
            .any(|k| k != &format!("{dir}/{NAMESPACE_MARKER}"))
        {
            return Err(Error::new(
                ErrorKind::Unexpected,
                format!("namespace {ns:?} is not empty"),
            ));
        }
        self.pointers
            .delete(&Self::namespace_key(ns)?)
            .await
            .map_err(storage)
    }

    async fn list_tables(&self, ns: &NamespaceIdent) -> Result<Vec<TableIdent>> {
        self.require_namespace(ns).await?;
        let dir = Self::namespace_dir(ns)?;
        let keys = self
            .pointers
            .list(&format!("{dir}/"), false)
            .await
            .map_err(storage)?;
        Ok(keys
            .iter()
            .filter_map(|k| {
                k.strip_prefix(&format!("{dir}/"))?
                    .strip_suffix(TABLE_SUFFIX)
            })
            .filter(|name| !name.contains('/'))
            .map(|name| TableIdent::new(ns.clone(), name.to_owned()))
            .collect())
    }

    async fn create_table(&self, ns: &NamespaceIdent, creation: TableCreation) -> Result<Table> {
        let ident = TableIdent::new(ns.clone(), creation.name.clone());
        Self::table_key(&ident)?;
        self.require_namespace(ns).await?;
        let creation = match creation.location {
            Some(_) => creation,
            None => TableCreation {
                location: Some(format!(
                    "{}/{TABLES_DIR}/{}/{}",
                    self.warehouse,
                    Self::namespace_dir(ns)?,
                    ident.name()
                )),
                ..creation
            },
        };
        let metadata = TableMetadataBuilder::from_table_creation(creation)?
            .build()?
            .metadata;
        let location = MetadataLocation::try_new_with_metadata(&metadata)?;
        metadata.write_to(&self.file_io, &location).await?;
        let location = location.to_string();
        self.create_pointer(&ident, &location).await?;
        self.build(ident, metadata, location)
    }

    async fn load_table(&self, table: &TableIdent) -> Result<Table> {
        let (pointer, _) = self.read_pointer(table).await?;
        self.table(table.clone(), pointer.metadata_location).await
    }

    async fn drop_table(&self, table: &TableIdent) -> Result<()> {
        let _guard = self.lock.lock().await;
        if !self.table_exists(table).await? {
            return Err(Error::new(
                ErrorKind::TableNotFound,
                format!("table {table} does not exist"),
            ));
        }
        self.pointers
            .delete(&Self::table_key(table)?)
            .await
            .map_err(storage)
    }

    async fn purge_table(&self, table: &TableIdent) -> Result<()> {
        let loaded = self.load_table(table).await?;
        self.drop_table(table).await?;
        iceberg::drop_table_data(&loaded).await
    }

    async fn table_exists(&self, table: &TableIdent) -> Result<bool> {
        self.pointers
            .exists(&Self::table_key(table)?)
            .await
            .map_err(storage)
    }

    async fn rename_table(&self, src: &TableIdent, dest: &TableIdent) -> Result<()> {
        let _guard = self.lock.lock().await;
        let (pointer, _) = self.read_pointer(src).await?;
        self.require_namespace(dest.namespace()).await?;
        self.create_pointer(dest, &pointer.metadata_location)
            .await?;
        self.pointers
            .delete(&Self::table_key(src)?)
            .await
            .map_err(storage)
    }

    async fn register_table(&self, table: &TableIdent, metadata_location: String) -> Result<Table> {
        Self::table_key(table)?;
        self.require_namespace(table.namespace()).await?;
        let metadata = TableMetadata::read_from(&self.file_io, &metadata_location).await?;
        self.create_pointer(table, &metadata_location).await?;
        self.build(table.clone(), metadata, metadata_location)
    }

    async fn update_table(&self, commit: TableCommit) -> Result<Table> {
        let _guard = self.lock.lock().await;
        let ident = commit.identifier().clone();
        let (pointer, etag) = self.read_pointer(&ident).await?;
        let current = self.table(ident.clone(), pointer.metadata_location).await?;

        let staged = commit.apply(current)?;
        let location = staged.metadata_location_result()?.to_owned();
        staged
            .metadata()
            .write_to(staged.file_io(), &MetadataLocation::from_str(&location)?)
            .await?;

        // Flip the pointer to the new metadata file, unless someone else flipped it first.
        let key = Self::table_key(&ident)?;
        let next = encode(&TablePointer {
            metadata_location: location,
        })?;
        let swapped = match etag {
            Some(etag) if self.pointers.supports_if_match() => self
                .pointers
                .put_if_match(&key, next, &etag)
                .await
                .map_err(storage)?,
            _ => {
                self.pointers.put(&key, next).await.map_err(storage)?;
                true
            }
        };
        if !swapped {
            return Err(Error::new(
                ErrorKind::CatalogCommitConflicts,
                format!("table {ident} was committed concurrently; retry"),
            )
            .with_retryable(true));
        }
        Ok(staged)
    }
}

/// A namespace part or table name: not empty, no `/`, not starting with `.` (reserved for the
/// catalog's own objects).
fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.contains('/')
        || name.starts_with('.')
        || name.ends_with(TABLE_SUFFIX)
    {
        return Err(Error::new(
            ErrorKind::DataInvalid,
            format!("`{name}` is not a valid catalog name"),
        ));
    }
    Ok(())
}

fn storage(e: ObjectError) -> Error {
    Error::new(ErrorKind::Unexpected, "catalog storage failed").with_source(e)
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|e| Error::new(ErrorKind::Unexpected, "encoding a catalog object").with_source(e))
}

fn decode<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes)
        .map_err(|e| Error::new(ErrorKind::DataInvalid, "corrupt catalog object").with_source(e))
}

#[cfg(test)]
mod tests;
