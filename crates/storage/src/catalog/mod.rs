// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! The Iceberg catalog: [`ObjectCatalog`], valerie's own, which keeps each table's pointer to its
//! current metadata file as a small object next to the warehouse. There is no catalog database:
//! on S3 (RustFS) the pointers live under `<warehouse>/catalog/`, in memory mode in the process.

mod object;

use std::collections::HashMap;
use std::sync::Arc;

use iceberg::Catalog;
use iceberg::io::{FileIOBuilder, MemoryStorageFactory};
use iceberg_storage_opendal::OpenDalStorageFactory;

pub use object::ObjectCatalog;

use crate::config::{CatalogConfig, S3Config, S3Credentials};
use crate::objects::{CATALOG_DIR, ObjectError, ObjectStore};

/// Where in-memory tables live.
const MEMORY_WAREHOUSE: &str = "memory:///warehouse";

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("missing environment variable {0}")]
    MissingEnv(&'static str),
    #[error(transparent)]
    Objects(#[from] ObjectError),
    #[error(transparent)]
    Iceberg(Box<iceberg::Error>),
}

impl From<iceberg::Error> for CatalogError {
    fn from(e: iceberg::Error) -> Self {
        Self::Iceberg(Box::new(e))
    }
}

/// The catalog `cfg` describes. Tables are created by each consumer's [`crate::bootstrap`].
pub async fn build_catalog(cfg: &CatalogConfig) -> Result<Arc<dyn Catalog>, CatalogError> {
    let catalog = match cfg {
        CatalogConfig::Memory => ObjectCatalog::new(
            ObjectStore::memory(),
            FileIOBuilder::new(Arc::new(MemoryStorageFactory)).build(),
            MEMORY_WAREHOUSE,
        )?,
        CatalogConfig::S3 { warehouse, s3, .. } => {
            let pointers = ObjectStore::open_dir(cfg, CATALOG_DIR)?;
            let file_io = FileIOBuilder::new(Arc::new(OpenDalStorageFactory::S3 {
                customized_credential_load: None,
            }))
            .with_props(s3_props(s3)?)
            .build();
            ObjectCatalog::new(pointers, file_io, warehouse.trim_end_matches('/'))?
        }
    };
    Ok(Arc::new(catalog))
}

/// FileIO properties for S3 (RustFS).
fn s3_props(s3: &S3Config) -> Result<HashMap<String, String>, CatalogError> {
    let creds = S3Credentials::from_env().map_err(CatalogError::MissingEnv)?;
    Ok(HashMap::from([
        ("s3.endpoint".to_owned(), s3.endpoint.clone()),
        ("s3.region".to_owned(), s3.region.clone()),
        ("s3.path-style-access".to_owned(), s3.path_style.to_string()),
        ("s3.access-key-id".to_owned(), creds.key_id),
        ("s3.secret-access-key".to_owned(), creds.secret),
        // Don't probe EC2 metadata / ~/.aws when running against RustFS.
        ("s3.disable-ec2-metadata".to_owned(), "true".to_owned()),
        ("s3.disable-config-load".to_owned(), "true".to_owned()),
    ]))
}
