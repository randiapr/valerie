// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Idempotent startup: create the namespace and any missing tables, and check that existing
//! tables still have every column this build writes.

use std::collections::HashMap;

use iceberg::Catalog;

use crate::table::{NAMESPACE, TableDef, namespace};

#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error(
        "creating {what} failed: {source}. If the catalog uses S3, check that the warehouse \
         bucket exists (`docker compose -f deploy/docker-compose.yml up rustfs-init`) and the \
         VALERIE_S3_* credentials are set"
    )]
    Create {
        what: String,
        #[source]
        source: Box<iceberg::Error>,
    },
    #[error("table `{table}` is missing column `{column}` (field id {id}); migrate it first")]
    SchemaDrift {
        table: &'static str,
        column: String,
        id: i32,
    },
    #[error(transparent)]
    Iceberg(Box<iceberg::Error>),
}

impl From<iceberg::Error> for BootstrapError {
    fn from(e: iceberg::Error) -> Self {
        Self::Iceberg(Box::new(e))
    }
}

/// Creates the namespace and every table in `tables` that is missing; checks the rest.
pub async fn bootstrap(catalog: &dyn Catalog, tables: &[&TableDef]) -> Result<(), BootstrapError> {
    let ns = namespace();
    if !catalog.namespace_exists(&ns).await? {
        catalog
            .create_namespace(&ns, HashMap::new())
            .await
            .map_err(|source| BootstrapError::Create {
                source: Box::new(source),
                what: format!("namespace `{NAMESPACE}`"),
            })?;
        tracing::info!(namespace = NAMESPACE, "created namespace");
    }

    for def in tables {
        if catalog.table_exists(&def.ident()).await? {
            check_schema(catalog, def).await?;
            continue;
        }
        catalog
            .create_table(&ns, def.creation()?)
            .await
            .map_err(|source| BootstrapError::Create {
                source: Box::new(source),
                what: format!("table `{}`", def.name),
            })?;
        tracing::info!(table = def.name, "created table");
    }
    Ok(())
}

async fn check_schema(catalog: &dyn Catalog, def: &TableDef) -> Result<(), BootstrapError> {
    let table = catalog.load_table(&def.ident()).await?;
    let current = table.metadata().current_schema();
    for field in def.schema().as_struct().fields() {
        match current.field_by_id(field.id) {
            Some(existing) if existing.name == field.name => {}
            _ => {
                return Err(BootstrapError::SchemaDrift {
                    table: def.name,
                    column: field.name.clone(),
                    id: field.id,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::build_catalog;
    use crate::config::CatalogConfig;
    use crate::table::tests::EXAMPLE;
    use crate::table::{req, string, timestamptz};

    #[tokio::test]
    async fn bootstrap_is_idempotent() {
        let catalog = build_catalog(&CatalogConfig::Memory).await.unwrap();
        bootstrap(catalog.as_ref(), &[&EXAMPLE]).await.unwrap();
        bootstrap(catalog.as_ref(), &[&EXAMPLE]).await.unwrap();
        assert!(catalog.table_exists(&EXAMPLE.ident()).await.unwrap());
    }

    #[tokio::test]
    async fn a_renamed_column_is_schema_drift() {
        let catalog = build_catalog(&CatalogConfig::Memory).await.unwrap();
        bootstrap(catalog.as_ref(), &[&EXAMPLE]).await.unwrap();
        let drifted = TableDef {
            fields: || vec![req(1, "renamed", string()), req(2, "ts", timestamptz())],
            ..EXAMPLE
        };
        let err = bootstrap(catalog.as_ref(), &[&drifted]).await.unwrap_err();
        assert!(
            matches!(err, BootstrapError::SchemaDrift { id: 1, .. }),
            "{err}"
        );
    }
}
