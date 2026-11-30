// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! [`ObjectStore`]: plain objects next to the Iceberg warehouse, for content that is too large or
//! too hot for a table row (e.g. original tool output the compression engine shortened).
//!
//! On S3 the objects live in the warehouse bucket under `<warehouse path>/objects/`, so
//! `s3://valerie-warehouse` puts them at `valerie-warehouse/objects/…` and a test warehouse like
//! `s3://valerie-warehouse/test` at `valerie-warehouse/test/objects/…`. No extra bucket is needed.
//! In memory mode they live in the process, like the in-memory catalog.
//!
//! The catalog keeps its table pointers in another `ObjectStore`, rooted at `<warehouse>/catalog/`,
//! and relies on the conditional writes here ([`ObjectStore::put_if_absent`],
//! [`ObjectStore::put_if_match`]) to commit safely.

use std::path::Path;
use std::time::Duration;

use opendal::{Buffer, ErrorKind, Operator, services};

use crate::config::{CatalogConfig, S3Config, S3Credentials};

/// Folder under the warehouse root that holds objects.
pub const OBJECTS_DIR: &str = "objects";
/// Folder under the warehouse root that holds the catalog's namespaces and table pointers.
pub const CATALOG_DIR: &str = "catalog";

#[derive(Debug, thiserror::Error)]
pub enum ObjectError {
    #[error("missing environment variable {0}")]
    MissingEnv(&'static str),
    #[error("warehouse `{0}` is not an s3:// URL")]
    Warehouse(String),
    #[error(transparent)]
    OpenDal(#[from] opendal::Error),
}

/// Cheap to clone: clones share one backend (and, in memory mode, one set of objects).
#[derive(Clone, Debug)]
pub struct ObjectStore {
    op: Operator,
}

impl ObjectStore {
    /// Objects held in this process, lost on restart. For tests and the in-memory catalog.
    pub fn memory() -> Self {
        let op =
            Operator::new(services::Memory::default()).expect("the memory service always builds");
        Self { op }
    }

    /// Objects in a directory on local disk. For tests and on-disk catalogs.
    pub fn on_disk(dir: &Path) -> Result<Self, ObjectError> {
        let root = dir.to_string_lossy();
        Ok(Self {
            op: Operator::new(services::Fs::default().root(&root))?,
        })
    }

    /// The object store that goes with a catalog configuration (`<warehouse>/objects/`).
    pub fn open(cfg: &CatalogConfig) -> Result<Self, ObjectError> {
        Self::open_dir(cfg, OBJECTS_DIR)
    }

    /// Like [`ObjectStore::open`], rooted at `<warehouse>/<dir>/` instead. A memory
    /// configuration gives a fresh in-process store.
    pub fn open_dir(cfg: &CatalogConfig, dir: &str) -> Result<Self, ObjectError> {
        match cfg {
            CatalogConfig::Memory => Ok(Self::memory()),
            CatalogConfig::S3 { warehouse, s3, .. } => {
                let creds = S3Credentials::from_env().map_err(ObjectError::MissingEnv)?;
                Self::s3_at(warehouse, s3, &creds.key_id, &creds.secret, dir)
            }
        }
    }

    /// Objects under `<warehouse>/objects/` on S3, with explicit credentials (configuration
    /// reads them from the `VALERIE_S3_*` env vars instead).
    pub fn s3_with_credentials(
        warehouse: &str,
        s3: &S3Config,
        key_id: &str,
        secret: &str,
    ) -> Result<Self, ObjectError> {
        Self::s3_at(warehouse, s3, key_id, secret, OBJECTS_DIR)
    }

    pub(crate) fn s3_at(
        warehouse: &str,
        s3: &S3Config,
        key_id: &str,
        secret: &str,
        dir: &str,
    ) -> Result<Self, ObjectError> {
        let (bucket, root) = bucket_and_root(warehouse, dir)?;
        // Installs the reqwest transport and registers services (idempotent).
        opendal::install_default();
        let mut builder = services::S3::default()
            .bucket(&bucket)
            .root(&root)
            .endpoint(&s3.endpoint)
            .region(&s3.region)
            .access_key_id(key_id)
            .secret_access_key(secret)
            // Don't probe EC2 metadata / ~/.aws when running against RustFS.
            .disable_config_load()
            .disable_ec2_metadata();
        // opendal defaults to path style, which RustFS (like MinIO) wants.
        if !s3.path_style {
            builder = builder.enable_virtual_host_style();
        }
        Ok(Self {
            op: Operator::new(builder)?,
        })
    }

    pub async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<(), ObjectError> {
        let buf = Buffer::from(bytes);
        retrying(|| self.op.write(key, buf.clone())).await?;
        Ok(())
    }

    /// The object's bytes, or `None` when there is no object at `key`.
    pub async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, ObjectError> {
        match retrying(|| self.op.read(key)).await {
            Ok(buf) => Ok(Some(buf.to_vec())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn exists(&self, key: &str) -> Result<bool, ObjectError> {
        Ok(retrying(|| self.op.exists(key)).await?)
    }

    /// Writes `key` only if nothing is there yet (`If-None-Match: *` on S3). False when it
    /// already existed, in which case nothing was written.
    pub async fn put_if_absent(&self, key: &str, bytes: Vec<u8>) -> Result<bool, ObjectError> {
        self.conditional(key, bytes, None).await
    }

    /// Overwrites `key` only if its ETag is still `etag` (`If-Match` on S3). False when the
    /// object changed (or vanished) since `etag` was read, in which case nothing was written.
    /// Only meaningful where [`ObjectStore::supports_if_match`].
    pub async fn put_if_match(
        &self,
        key: &str,
        bytes: Vec<u8>,
        etag: &str,
    ) -> Result<bool, ObjectError> {
        self.conditional(key, bytes, Some(etag)).await
    }

    /// A conditional write, retried on transient errors. A retry the backend refuses may be
    /// refusing our own earlier attempt, which landed but whose response was lost: then the
    /// object holds exactly our bytes, and the write counts as done.
    async fn conditional(
        &self,
        key: &str,
        bytes: Vec<u8>,
        if_match: Option<&str>,
    ) -> Result<bool, ObjectError> {
        let buf = Buffer::from(bytes.clone());
        let mut attempt = 1;
        loop {
            let write = self.op.write_with(key, buf.clone());
            let write = match if_match {
                Some(etag) => write.if_match(etag),
                None => write.if_not_exists(true),
            };
            match write.await {
                Ok(_) => return Ok(true),
                Err(e) if refused(&e) => {
                    return Ok(attempt > 1 && self.get(key).await?.as_deref() == Some(&bytes[..]));
                }
                Err(e) if e.is_temporary() && attempt < ATTEMPTS => {
                    backoff(attempt, &e).await;
                    attempt += 1;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Whether [`ObjectStore::put_if_match`] is enforced by the backend (S3 is; memory and local
    /// disk are not).
    pub fn supports_if_match(&self) -> bool {
        self.op.info().capability().write_with_if_match
    }

    /// The object's bytes and, where the backend has them, its ETag; `None` when absent.
    pub async fn get_with_etag(
        &self,
        key: &str,
    ) -> Result<Option<(Vec<u8>, Option<String>)>, ObjectError> {
        let meta = match retrying(|| self.op.stat(key)).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let etag = meta.etag().map(str::to_owned);
        // Read after stat: if the object changed in between, the ETag is older than the bytes,
        // and a later `put_if_match` with it fails safely.
        Ok(self.get(key).await?.map(|bytes| (bytes, etag)))
    }

    /// Deletes `key`; deleting an absent key is not an error.
    pub async fn delete(&self, key: &str) -> Result<(), ObjectError> {
        Ok(retrying(|| self.op.delete(key)).await?)
    }

    /// Keys of the objects under `prefix` (a folder such as `valerie/`, or `""` for everything),
    /// all levels deep when `recursive`. Sorted.
    pub async fn list(&self, prefix: &str, recursive: bool) -> Result<Vec<String>, ObjectError> {
        let dir = if prefix.is_empty() { "/" } else { prefix };
        let entries =
            match retrying(|| async { self.op.list_with(dir).recursive(recursive).await }).await {
                Ok(entries) => entries,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(e.into()),
            };
        let mut keys: Vec<String> = entries
            .into_iter()
            .filter(|e| e.metadata().is_file())
            .map(|e| e.path().trim_start_matches('/').to_owned())
            .collect();
        keys.sort();
        Ok(keys)
    }
}

/// Attempts per operation when the backend fails transiently (a dropped connection, a 5xx).
const ATTEMPTS: u32 = 4;

/// `op`, again after a short backoff while it fails with a temporary error. Only for operations
/// that are safe to repeat; conditional writes go through [`ObjectStore::conditional`].
async fn retrying<T, F, Fut>(mut op: F) -> opendal::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = opendal::Result<T>>,
{
    let mut attempt = 1;
    loop {
        match op().await {
            Err(e) if e.is_temporary() && attempt < ATTEMPTS => {
                backoff(attempt, &e).await;
                attempt += 1;
            }
            other => return other,
        }
    }
}

async fn backoff(attempt: u32, e: &opendal::Error) {
    tracing::debug!(error = %e, attempt, "object store: transient error, retrying");
    tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
}

/// The backend refused a conditional write.
fn refused(e: &opendal::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::ConditionNotMatch | ErrorKind::AlreadyExists
    )
}

/// `s3://bucket[/path]` → (`bucket`, `/path/<dir>/`).
fn bucket_and_root(warehouse: &str, dir: &str) -> Result<(String, String), ObjectError> {
    let rest = warehouse
        .strip_prefix("s3://")
        .or_else(|| warehouse.strip_prefix("s3a://"))
        .ok_or_else(|| ObjectError::Warehouse(warehouse.to_owned()))?;
    let (bucket, path) = rest.split_once('/').unwrap_or((rest, ""));
    if bucket.is_empty() {
        return Err(ObjectError::Warehouse(warehouse.to_owned()));
    }
    let path = path.trim_matches('/');
    let dir = dir.trim_matches('/');
    let root = match (path.is_empty(), dir.is_empty()) {
        (true, true) => "/".to_owned(),
        (true, false) => format!("/{dir}/"),
        (false, true) => format!("/{path}/"),
        (false, false) => format!("/{path}/{dir}/"),
    };
    Ok((bucket.to_owned(), root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_live_under_the_warehouse_path() {
        let cases = [
            ("s3://valerie-warehouse", "/objects/"),
            ("s3://valerie-warehouse/", "/objects/"),
            ("s3://valerie-warehouse/test", "/test/objects/"),
            ("s3a://valerie-warehouse/a/b/", "/a/b/objects/"),
        ];
        for (warehouse, root) in cases {
            assert_eq!(
                bucket_and_root(warehouse, OBJECTS_DIR).unwrap(),
                ("valerie-warehouse".to_owned(), root.to_owned()),
                "{warehouse}"
            );
        }
        for bad in ["file:///tmp/w", "s3://", "valerie-warehouse"] {
            assert!(bucket_and_root(bad, OBJECTS_DIR).is_err(), "{bad}");
        }
        assert_eq!(
            bucket_and_root("s3://w/test", CATALOG_DIR).unwrap().1,
            "/test/catalog/"
        );
        assert_eq!(bucket_and_root("s3://w", "auth").unwrap().1, "/auth/");
        assert_eq!(
            bucket_and_root("s3://w/test", "/auth/").unwrap().1,
            "/test/auth/"
        );
    }

    #[tokio::test]
    async fn memory_put_get_and_miss() {
        let store = ObjectStore::memory();
        assert_eq!(store.get("a/b").await.unwrap(), None);
        assert!(!store.exists("a/b").await.unwrap());
        store.put("a/b", b"hello".to_vec()).await.unwrap();
        assert_eq!(
            store.get("a/b").await.unwrap().as_deref(),
            Some(&b"hello"[..])
        );
        assert!(store.exists("a/b").await.unwrap());
        // Clones share the same objects.
        let clone = store.clone();
        assert!(clone.exists("a/b").await.unwrap());
    }

    /// Needs RustFS: `just docker-rustfs-up` and the `VALERIE_S3_*` env vars, then `just test-rustfs`.
    #[tokio::test]
    #[ignore = "requires RustFS"]
    async fn rustfs_object_round_trip() {
        let cfg = rustfs_config();
        let store = ObjectStore::open(&cfg).expect("S3 credentials set");
        let key = format!("round-trip/{}", uuid::Uuid::now_v7());
        assert_eq!(store.get(&key).await.unwrap(), None);
        store.put(&key, b"stored on RustFS".to_vec()).await.unwrap();
        assert_eq!(
            store.get(&key).await.unwrap().as_deref(),
            Some(&b"stored on RustFS"[..])
        );
        assert!(store.exists(&key).await.unwrap());
    }

    /// The catalog's commits rely on RustFS honouring `If-None-Match: *` and `If-Match`.
    #[tokio::test]
    #[ignore = "requires RustFS"]
    async fn rustfs_enforces_conditional_writes() {
        let store = ObjectStore::open_dir(&rustfs_config(), CATALOG_DIR).expect("S3 credentials");
        assert!(store.supports_if_match());
        let key = format!("conditional/{}", uuid::Uuid::now_v7());
        assert!(store.put_if_absent(&key, b"v1".to_vec()).await.unwrap());
        assert!(
            !store
                .put_if_absent(&key, b"v1 again".to_vec())
                .await
                .unwrap(),
            "If-None-Match: * on an existing key must be refused"
        );
        let (bytes, etag) = store.get_with_etag(&key).await.unwrap().unwrap();
        assert_eq!(bytes, b"v1");
        let etag = etag.expect("S3 has ETags");
        assert!(
            store
                .put_if_match(&key, b"v2".to_vec(), &etag)
                .await
                .unwrap()
        );
        assert!(
            !store
                .put_if_match(&key, b"v3".to_vec(), &etag)
                .await
                .unwrap(),
            "If-Match with a stale ETag must be refused"
        );
        assert_eq!(store.get(&key).await.unwrap().as_deref(), Some(&b"v2"[..]));
        store.delete(&key).await.unwrap();
    }

    fn rustfs_config() -> CatalogConfig {
        CatalogConfig::s3(
            std::env::var("VALERIE_TEST_WAREHOUSE")
                .unwrap_or_else(|_| "s3://valerie-warehouse/test".to_owned()),
            S3Config {
                endpoint: std::env::var("VALERIE_S3_ENDPOINT")
                    .unwrap_or_else(|_| "http://localhost:9000".to_owned()),
                region: "us-east-1".to_owned(),
                path_style: true,
            },
        )
    }

    #[tokio::test]
    async fn conditional_writes_list_and_delete() {
        for store in [
            ObjectStore::memory(),
            ObjectStore::on_disk(tempfile::tempdir().unwrap().keep().as_path()).unwrap(),
        ] {
            assert!(
                store
                    .put_if_absent("ns/a.table", b"1".to_vec())
                    .await
                    .unwrap()
            );
            assert!(
                !store
                    .put_if_absent("ns/a.table", b"2".to_vec())
                    .await
                    .unwrap()
            );
            assert_eq!(
                store.get("ns/a.table").await.unwrap().as_deref(),
                Some(&b"1"[..])
            );
            store
                .put("ns/sub/.namespace", b"{}".to_vec())
                .await
                .unwrap();
            store.put("other/.namespace", b"{}".to_vec()).await.unwrap();
            assert_eq!(store.list("ns/", false).await.unwrap(), ["ns/a.table"]);
            assert_eq!(
                store.list("", true).await.unwrap(),
                ["ns/a.table", "ns/sub/.namespace", "other/.namespace"]
            );
            assert!(store.list("missing/", true).await.unwrap().is_empty());
            let (bytes, _) = store.get_with_etag("ns/a.table").await.unwrap().unwrap();
            assert_eq!(bytes, b"1");
            assert!(store.get_with_etag("nope").await.unwrap().is_none());
            store.delete("ns/a.table").await.unwrap();
            store.delete("ns/a.table").await.unwrap();
            assert!(!store.exists("ns/a.table").await.unwrap());
        }
    }
}
