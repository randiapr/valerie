// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! `[storage]` settings. Credentials never live here: they come from the `VALERIE_S3_*` env vars.

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::writer::WriterConfig;

/// Env var holding the S3 access key id (never put the value in config files).
pub const ENV_S3_ACCESS_KEY_ID: &str = "VALERIE_S3_ACCESS_KEY_ID";
/// Env var holding the S3 secret access key.
pub const ENV_S3_SECRET_ACCESS_KEY: &str = "VALERIE_S3_SECRET_ACCESS_KEY";

#[derive(Debug, Clone, Deserialize)]
pub struct StorageConfig {
    #[serde(flatten)]
    pub catalog: CatalogConfig,
    #[serde(default = "default_flush_rows")]
    pub flush_rows: usize,
    #[serde(default = "default_flush_interval_secs")]
    pub flush_interval_secs: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            catalog: CatalogConfig::default(),
            flush_rows: default_flush_rows(),
            flush_interval_secs: default_flush_interval_secs(),
        }
    }
}

const fn default_flush_rows() -> usize {
    5_000
}

const fn default_flush_interval_secs() -> u64 {
    10
}

impl StorageConfig {
    /// Settings that load but no longer do anything, as messages to log at startup.
    pub fn warnings(&self) -> Vec<String> {
        match &self.catalog {
            CatalogConfig::S3 { uri: Some(_), .. } => vec![
                "[storage] uri is ignored: the Iceberg catalog no longer uses SQLite, it keeps \
                 table pointers on S3 (`catalog = \"s3\"`). Remove `uri`; the old catalog file \
                 and the tables it pointed at are not used"
                    .to_owned(),
            ],
            _ => Vec::new(),
        }
    }

    pub fn writer_config(&self) -> WriterConfig {
        WriterConfig {
            flush_rows: self.flush_rows.max(1),
            flush_interval: std::time::Duration::from_secs(self.flush_interval_secs.max(1)),
            ..WriterConfig::default()
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(tag = "catalog", rename_all = "snake_case")]
pub enum CatalogConfig {
    /// In-process catalog + in-memory files and objects. Data is lost on restart; for tests and
    /// dev.
    #[default]
    Memory,
    /// valerie's catalog ([`crate::catalog::ObjectCatalog`]), table data and objects, all on S3
    /// (RustFS). `catalog = "sql"`, from when the catalog was a SQLite file, still loads.
    #[serde(rename = "s3", alias = "sql")]
    S3 {
        /// e.g. `s3://valerie-warehouse`: table pointers go under `<warehouse>/catalog/`, tables
        /// under `<warehouse>/tables/`, objects under `<warehouse>/objects/`.
        warehouse: String,
        s3: S3Config,
        /// Deprecated and ignored: the SQLite catalog's URL. See [`StorageConfig::warnings`].
        #[serde(default)]
        uri: Option<IgnoredAny>,
    },
}

impl CatalogConfig {
    /// An S3 (RustFS) catalog at `warehouse`.
    pub fn s3(warehouse: impl Into<String>, s3: S3Config) -> Self {
        Self::S3 {
            warehouse: warehouse.into(),
            s3,
            uri: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct S3Config {
    pub endpoint: String,
    #[serde(default = "default_region")]
    pub region: String,
    /// RustFS (like MinIO) wants path-style URLs; iceberg-rust defaults to virtual-host style.
    #[serde(default = "default_true")]
    pub path_style: bool,
}

fn default_region() -> String {
    "us-east-1".to_owned()
}

const fn default_true() -> bool {
    true
}

/// The S3 credentials from the environment.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct S3Credentials {
    pub key_id: String,
    pub secret: String,
}

impl S3Credentials {
    pub(crate) fn from_env() -> Result<Self, &'static str> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, &'static str> {
        let read = |name: &'static str| get(name).filter(|v| !v.is_empty()).ok_or(name);
        Ok(Self {
            key_id: read(ENV_S3_ACCESS_KEY_ID)?,
            secret: read(ENV_S3_SECRET_ACCESS_KEY)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_missing_s3_credentials_are_rejected() {
        assert_eq!(
            S3Credentials::from_lookup(|_| None),
            Err(ENV_S3_ACCESS_KEY_ID)
        );
        assert_eq!(
            S3Credentials::from_lookup(|name| match name {
                ENV_S3_ACCESS_KEY_ID => Some(String::new()),
                ENV_S3_SECRET_ACCESS_KEY => Some("secret".to_owned()),
                _ => None,
            }),
            Err(ENV_S3_ACCESS_KEY_ID)
        );
        assert_eq!(
            S3Credentials::from_lookup(|name| match name {
                ENV_S3_ACCESS_KEY_ID => Some("key".to_owned()),
                ENV_S3_SECRET_ACCESS_KEY => Some(String::new()),
                _ => None,
            }),
            Err(ENV_S3_SECRET_ACCESS_KEY)
        );
        assert_eq!(
            S3Credentials::from_lookup(|name| match name {
                ENV_S3_ACCESS_KEY_ID => Some("key".to_owned()),
                ENV_S3_SECRET_ACCESS_KEY => Some("secret".to_owned()),
                _ => None,
            }),
            Ok(S3Credentials {
                key_id: "key".to_owned(),
                secret: "secret".to_owned(),
            })
        );
    }

    #[test]
    fn s3_catalog_and_its_old_sqlite_spelling() {
        let new: StorageConfig = toml::from_str(
            "catalog = \"s3\"\nwarehouse = \"s3://w\"\n[s3]\nendpoint = \"http://localhost:9000\"\n",
        )
        .unwrap();
        assert!(matches!(new.catalog, CatalogConfig::S3 { uri: None, .. }));
        assert!(new.warnings().is_empty());

        let old: StorageConfig = toml::from_str(
            "catalog = \"sql\"\nuri = \"sqlite://data/catalog.db?mode=rwc\"\nwarehouse = \"s3://w\"\n\
             [s3]\nendpoint = \"http://localhost:9000\"\n",
        )
        .unwrap();
        match &old.catalog {
            CatalogConfig::S3 { warehouse, .. } => assert_eq!(warehouse, "s3://w"),
            CatalogConfig::Memory => panic!("sql is an alias of s3"),
        }
        assert_eq!(old.warnings().len(), 1);
    }
}
