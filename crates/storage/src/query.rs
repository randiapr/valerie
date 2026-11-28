// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Read side: DataFusion SQL over the Iceberg tables.
//!
//! All values from callers go in as bound parameters (`$1`, `$2`, ...), never spliced into SQL.
//! DataFusion stays behind [`Query`] so the query engine can be swapped for native
//! `table.scan()` calls if `iceberg-datafusion` stops tracking iceberg releases.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::prelude::SessionContext;
use datafusion::scalar::ScalarValue;
use iceberg::Catalog;
use iceberg::arrow::UTC_TIME_ZONE;
use iceberg_datafusion::IcebergCatalogProvider;

use crate::table::NAMESPACE;

/// Name the Iceberg catalog is registered under in the DataFusion session.
const CATALOG: &str = "iceberg";

#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error(transparent)]
    DataFusion(Box<datafusion::error::DataFusionError>),
    #[error(transparent)]
    Iceberg(Box<iceberg::Error>),
}

impl From<datafusion::error::DataFusionError> for QueryError {
    fn from(e: datafusion::error::DataFusionError) -> Self {
        Self::DataFusion(Box::new(e))
    }
}

impl From<iceberg::Error> for QueryError {
    fn from(e: iceberg::Error) -> Self {
        Self::Iceberg(Box::new(e))
    }
}

/// The fully qualified SQL name of table `name`.
pub fn table(name: &str) -> String {
    format!("{CATALOG}.{NAMESPACE}.{name}")
}

/// A `timestamptz` parameter.
pub fn ts_param(ts: DateTime<Utc>) -> ScalarValue {
    ScalarValue::TimestampMicrosecond(Some(ts.timestamp_micros()), Some(UTC_TIME_ZONE.into()))
}

pub struct Query {
    ctx: SessionContext,
}

impl Query {
    /// Must be created after bootstrap: the catalog provider lists namespaces and tables up
    /// front, so a table created later is invisible to this `Query` (build another one).
    pub async fn new(catalog: Arc<dyn Catalog>) -> Result<Self, QueryError> {
        let provider = IcebergCatalogProvider::try_new(catalog).await?;
        let ctx = SessionContext::new();
        ctx.register_catalog(CATALOG, Arc::new(provider));
        Ok(Self { ctx })
    }

    /// Runs `sql` with `params` bound to `$1`, `$2`, ….
    pub async fn sql(
        &self,
        sql: &str,
        params: Vec<ScalarValue>,
    ) -> Result<Vec<RecordBatch>, QueryError> {
        let df = self.ctx.sql(sql).await?;
        let df = if params.is_empty() {
            df
        } else {
            df.with_param_values(params)?
        };
        Ok(df.collect().await?)
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use datafusion::arrow::array::ArrayRef;
    use datafusion::arrow::error::ArrowError;

    use super::*;
    use crate::catalog::build_catalog;
    use crate::codec::{Cols, Row, i64_col, str_col, ts_col};
    use crate::config::CatalogConfig;
    use crate::table::TableDef;
    use crate::table::tests::EXAMPLE;
    use crate::writer::{TableWriter, WriterConfig};
    use crate::{bootstrap, codec::opt_str_col};

    #[derive(Debug, Clone)]
    struct Example {
        id: &'static str,
        n: i64,
    }

    impl Row for Example {
        const TABLE: &'static TableDef = &EXAMPLE;
        fn columns(rows: &[Self]) -> Result<Vec<ArrayRef>, ArrowError> {
            Ok(vec![
                str_col(rows, |r| r.id),
                ts_col(rows, |_| Utc::now()),
                opt_str_col(rows, |_| None),
                i64_col(rows, |r| r.n),
            ])
        }
    }

    #[tokio::test]
    async fn written_rows_are_queryable_after_a_flush() {
        let catalog = build_catalog(&CatalogConfig::Memory).await.unwrap();
        bootstrap(catalog.as_ref(), &[&EXAMPLE]).await.unwrap();
        let (writer, task) =
            TableWriter::<Example>::spawn(catalog.clone(), WriterConfig::default());
        let query = Query::new(catalog).await.unwrap();
        let sum = || async {
            let sql = format!(
                "SELECT SUM(n) AS total FROM {} WHERE id = $1",
                table("example")
            );
            let batches = query
                .sql(&sql, vec![ScalarValue::Utf8(Some("a".into()))])
                .await
                .unwrap();
            batches
                .iter()
                .map(|b| Cols(b).i64_or_zero("total").unwrap().iter().sum::<i64>())
                .sum::<i64>()
        };

        writer
            .append(vec![
                Example { id: "a", n: 2 },
                Example { id: "b", n: 9 },
                Example { id: "a", n: 3 },
            ])
            .await
            .unwrap();
        assert_eq!(sum().await, 0, "nothing visible before the commit");
        writer.flush().await.unwrap();
        assert_eq!(sum().await, 5);
        task.abort();
    }
}
