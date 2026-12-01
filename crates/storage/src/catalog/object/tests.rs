// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::sync::Arc;

use datafusion::arrow::array::ArrayRef;
use datafusion::arrow::error::ArrowError;
use iceberg::io::{FileIOBuilder, MemoryStorageFactory};
use jiff::Timestamp;

use super::*;
use crate::codec::{Cols, Row, i64_col, opt_str_col, str_col, ts_col};
use crate::query::{Query, table as sql_table};
use crate::table::TableDef;
use crate::table::tests::EXAMPLE;
use crate::writer::{TableWriter, WriterConfig};

fn memory_catalog() -> ObjectCatalog {
    ObjectCatalog::new(
        ObjectStore::memory(),
        FileIOBuilder::new(Arc::new(MemoryStorageFactory)).build(),
        "memory:///w",
    )
    .unwrap()
}

fn ns(parts: &[&str]) -> NamespaceIdent {
    NamespaceIdent::from_strs(parts).unwrap()
}

fn kind<T: std::fmt::Debug>(r: Result<T>) -> ErrorKind {
    r.expect_err("an error").kind()
}

#[tokio::test]
async fn namespaces() {
    let c = memory_catalog();
    let (a, ab, b) = (ns(&["a"]), ns(&["a", "b"]), ns(&["b"]));
    assert!(c.list_namespaces(None).await.unwrap().is_empty());
    assert!(!c.namespace_exists(&a).await.unwrap());

    let props = HashMap::from([("owner".to_owned(), "valerie".to_owned())]);
    c.create_namespace(&a, props.clone()).await.unwrap();
    assert_eq!(
        kind(c.create_namespace(&a, HashMap::new()).await),
        ErrorKind::NamespaceAlreadyExists
    );
    assert_eq!(
        kind(c.create_namespace(&ns(&["x", "y"]), HashMap::new()).await),
        ErrorKind::NamespaceNotFound,
        "a nested namespace needs its parent"
    );
    c.create_namespace(&ab, HashMap::new()).await.unwrap();
    c.create_namespace(&b, HashMap::new()).await.unwrap();

    assert_eq!(
        c.list_namespaces(None).await.unwrap(),
        [a.clone(), b.clone()]
    );
    assert_eq!(
        c.list_namespaces(Some(&a)).await.unwrap(),
        std::slice::from_ref(&ab)
    );
    assert!(c.list_namespaces(Some(&ab)).await.unwrap().is_empty());
    assert_eq!(c.get_namespace(&a).await.unwrap().properties(), &props);

    c.update_namespace(&b, props.clone()).await.unwrap();
    assert_eq!(c.get_namespace(&b).await.unwrap().properties(), &props);
    assert_eq!(
        kind(c.update_namespace(&ns(&["nope"]), HashMap::new()).await),
        ErrorKind::NamespaceNotFound
    );

    assert!(
        c.drop_namespace(&a).await.is_err(),
        "a has a child namespace"
    );
    c.drop_namespace(&ab).await.unwrap();
    c.drop_namespace(&a).await.unwrap();
    assert_eq!(c.list_namespaces(None).await.unwrap(), [b]);

    for bad in [&["bad/name"][..], &[".hidden"], &[""]] {
        assert_eq!(
            kind(c.create_namespace(&ns(bad), HashMap::new()).await),
            ErrorKind::DataInvalid,
            "{bad:?}"
        );
    }
}

#[tokio::test]
async fn tables() {
    let c = memory_catalog();
    let v = ns(&["valerie"]);
    assert_eq!(
        kind(c.create_table(&v, EXAMPLE.creation().unwrap()).await),
        ErrorKind::NamespaceNotFound
    );
    c.create_namespace(&v, HashMap::new()).await.unwrap();

    let created = c
        .create_table(&v, EXAMPLE.creation().unwrap())
        .await
        .unwrap();
    let ident = TableIdent::new(v.clone(), "example".into());
    assert_eq!(created.identifier(), &ident);
    assert_eq!(
        created.metadata().location(),
        "memory:///w/tables/valerie/example",
        "new tables go under <warehouse>/tables/"
    );
    assert!(c.table_exists(&ident).await.unwrap());
    assert_eq!(
        kind(c.create_table(&v, EXAMPLE.creation().unwrap()).await),
        ErrorKind::TableAlreadyExists
    );
    assert_eq!(
        c.list_tables(&v).await.unwrap(),
        std::slice::from_ref(&ident)
    );

    let loaded = c.load_table(&ident).await.unwrap();
    assert_eq!(loaded.metadata_location(), created.metadata_location());
    assert_eq!(
        loaded
            .metadata()
            .current_schema()
            .as_struct()
            .fields()
            .len(),
        4
    );
    assert!(
        c.drop_namespace(&v).await.is_err(),
        "a namespace with tables can't be dropped"
    );

    // Register a second name for the same metadata, then rename it.
    let alias = TableIdent::new(v.clone(), "alias".into());
    let location = created.metadata_location().unwrap().to_owned();
    c.register_table(&alias, location.clone()).await.unwrap();
    let renamed = TableIdent::new(v.clone(), "renamed".into());
    c.rename_table(&alias, &renamed).await.unwrap();
    assert!(!c.table_exists(&alias).await.unwrap());
    assert_eq!(
        c.load_table(&renamed).await.unwrap().metadata_location(),
        Some(location.as_str())
    );

    c.drop_table(&renamed).await.unwrap();
    assert_eq!(kind(c.load_table(&renamed).await), ErrorKind::TableNotFound);
    assert_eq!(kind(c.drop_table(&renamed).await), ErrorKind::TableNotFound);
    assert_eq!(c.list_tables(&v).await.unwrap(), [ident]);

    let hidden = TableIdent::new(v, ".hidden".into());
    assert_eq!(kind(c.table_exists(&hidden).await), ErrorKind::DataInvalid);
}

#[derive(Debug, Clone)]
struct Example {
    id: String,
    n: i64,
}

impl Row for Example {
    const TABLE: &'static TableDef = &EXAMPLE;
    fn columns(rows: &[Self]) -> std::result::Result<Vec<ArrayRef>, ArrowError> {
        Ok(vec![
            str_col(rows, |r| &r.id),
            ts_col(rows, |_| Timestamp::now()),
            opt_str_col(rows, |_| None),
            i64_col(rows, |r| r.n),
        ])
    }
}

fn row(id: &str, n: i64) -> Example {
    Example { id: id.into(), n }
}

async fn total(catalog: Arc<dyn Catalog>) -> i64 {
    let query = Query::new(catalog).await.unwrap();
    let sql = format!("SELECT SUM(n) AS total FROM {}", sql_table("example"));
    query
        .sql(&sql, vec![])
        .await
        .unwrap()
        .iter()
        .map(|b| Cols(b).i64_or_zero("total").unwrap().iter().sum::<i64>())
        .sum()
}

/// What one process committed is what the next one finds, on local disk standing in for S3.
#[tokio::test]
async fn commits_survive_reopening_the_catalog() {
    let dir = tempfile::tempdir().unwrap();
    {
        let catalog: Arc<dyn Catalog> = Arc::new(ObjectCatalog::on_disk(dir.path()).unwrap());
        crate::bootstrap(catalog.as_ref(), &[&EXAMPLE])
            .await
            .unwrap();
        let (writer, task) =
            TableWriter::<Example>::spawn(catalog.clone(), WriterConfig::default());
        writer.append(vec![row("a", 2), row("b", 3)]).await.unwrap();
        writer.flush().await.unwrap();
        writer.append(vec![row("c", 5)]).await.unwrap();
        writer.flush().await.unwrap();
        task.abort();
        assert_eq!(total(catalog).await, 10);
    }

    let reopened: Arc<dyn Catalog> = Arc::new(ObjectCatalog::on_disk(dir.path()).unwrap());
    crate::bootstrap(reopened.as_ref(), &[&EXAMPLE])
        .await
        .unwrap();
    let table = reopened.load_table(&EXAMPLE.ident()).await.unwrap();
    assert_eq!(
        table.metadata().snapshots().count(),
        2,
        "one snapshot per flush"
    );
    assert_eq!(total(reopened).await, 10);
    assert!(
        dir.path().join("tables/valerie/example/metadata").is_dir(),
        "table files under <warehouse>/tables/"
    );
    assert!(dir.path().join("catalog/valerie/example.table").is_file());
}

/// Two writers committing to one table at once: the loser's commit conflicts, is retried by
/// `Transaction::commit`, and lands on top of the winner's.
#[tokio::test]
async fn concurrent_commits_both_land() {
    let catalog: Arc<dyn Catalog> = Arc::new(memory_catalog());
    crate::bootstrap(catalog.as_ref(), &[&EXAMPLE])
        .await
        .unwrap();
    let (a, task_a) = TableWriter::<Example>::spawn(catalog.clone(), WriterConfig::default());
    let (b, task_b) = TableWriter::<Example>::spawn(catalog.clone(), WriterConfig::default());
    a.append(vec![row("a", 1)]).await.unwrap();
    b.append(vec![row("b", 10)]).await.unwrap();
    let (ra, rb) = tokio::join!(a.flush(), b.flush());
    ra.unwrap();
    rb.unwrap();
    task_a.abort();
    task_b.abort();
    assert_eq!(total(catalog).await, 11);
}

/// Needs RustFS (`just docker-rustfs-up`, `VALERIE_S3_*`): `just test-rustfs`. A commit through the S3
/// catalog is found by a freshly built one.
#[tokio::test]
#[ignore = "requires RustFS"]
async fn rustfs_catalog_round_trip() {
    use crate::config::{CatalogConfig, S3Config};

    let cfg = CatalogConfig::s3(
        std::env::var("VALERIE_TEST_WAREHOUSE")
            .unwrap_or_else(|_| "s3://valerie-warehouse/test".to_owned()),
        S3Config {
            endpoint: std::env::var("VALERIE_S3_ENDPOINT")
                .unwrap_or_else(|_| "http://localhost:9000".to_owned()),
            region: "us-east-1".to_owned(),
            path_style: true,
        },
    );
    let catalog = crate::catalog::build_catalog(&cfg)
        .await
        .expect("RustFS reachable");
    crate::bootstrap(catalog.as_ref(), &[&EXAMPLE])
        .await
        .unwrap();
    let id = uuid::Uuid::now_v7().to_string();
    let (writer, task) = TableWriter::<Example>::spawn(catalog, WriterConfig::default());
    writer.append(vec![row(&id, 7)]).await.unwrap();
    writer.flush().await.unwrap();
    task.abort();

    let reopened = crate::catalog::build_catalog(&cfg).await.unwrap();
    let query = Query::new(reopened).await.unwrap();
    let sql = format!(
        "SELECT SUM(n) AS total FROM {} WHERE id = $1",
        sql_table("example")
    );
    let batches = query
        .sql(&sql, vec![datafusion::scalar::ScalarValue::Utf8(Some(id))])
        .await
        .unwrap();
    let total: i64 = batches
        .iter()
        .map(|b| Cols(b).i64_or_zero("total").unwrap().iter().sum::<i64>())
        .sum();
    assert_eq!(total, 7);
}
