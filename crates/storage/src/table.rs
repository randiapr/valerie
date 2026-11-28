// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! [`TableDef`]: how one table is laid out. Every table lives in the [`NAMESPACE`] namespace,
//! has a `ts` timestamp column and is partitioned by `day(ts)`.
//!
//! Field ids are fixed forever: add new fields with new ids and never reuse or renumber an id
//! ([`crate::bootstrap`] refuses to start on a table that lost one).

use iceberg::spec::{
    NestedField, NestedFieldRef, NullOrder, PrimitiveType, Schema, SortDirection, SortField,
    SortOrder, Transform, Type, UnboundPartitionSpec,
};
use iceberg::{NamespaceIdent, TableCreation, TableIdent};

pub const NAMESPACE: &str = "valerie";

pub fn namespace() -> NamespaceIdent {
    NamespaceIdent::new(NAMESPACE.to_owned())
}

/// One table: its name, columns, the field id of its `ts` column and its advisory sort order.
#[derive(Debug, Clone, Copy)]
pub struct TableDef {
    pub name: &'static str,
    /// Field id of the `ts` column the table is partitioned by (`day(ts)`).
    pub ts_field_id: i32,
    /// Field ids the table is sorted by (advisory metadata for readers and compaction).
    pub sort_by: &'static [i32],
    /// Columns in schema order.
    pub fields: fn() -> Vec<NestedFieldRef>,
}

impl TableDef {
    pub fn ident(&self) -> TableIdent {
        TableIdent::new(namespace(), self.name.to_owned())
    }

    pub fn schema(&self) -> Schema {
        Schema::builder()
            .with_schema_id(0)
            .with_fields((self.fields)())
            .build()
            .expect("static valerie schema is valid")
    }

    pub fn creation(&self) -> iceberg::Result<TableCreation> {
        let schema = self.schema();
        let partition_spec = UnboundPartitionSpec::builder()
            .with_spec_id(0)
            .add_partition_field(self.ts_field_id, "ts_day", Transform::Day)?
            .build();

        // Rows are written in arrival order; the sort order only documents the intended
        // clustering.
        let mut sort = SortOrder::builder();
        sort.with_order_id(1);
        for &id in self.sort_by {
            sort.with_sort_field(asc(id));
        }
        let sort_order = sort.build(&schema)?;

        Ok(TableCreation::builder()
            .name(self.name.to_owned())
            .schema(schema)
            .partition_spec(partition_spec)
            .sort_order(sort_order)
            .properties([
                (
                    "write.parquet.compression-codec".to_owned(),
                    "zstd".to_owned(),
                ),
                ("valerie.table-version".to_owned(), "1".to_owned()),
            ])
            .build())
    }
}

pub fn req(id: i32, name: &str, ty: Type) -> NestedFieldRef {
    NestedField::required(id, name, ty).into()
}

pub fn opt(id: i32, name: &str, ty: Type) -> NestedFieldRef {
    NestedField::optional(id, name, ty).into()
}

pub fn string() -> Type {
    Type::Primitive(PrimitiveType::String)
}

pub fn long() -> Type {
    Type::Primitive(PrimitiveType::Long)
}

pub fn int() -> Type {
    Type::Primitive(PrimitiveType::Int)
}

pub fn boolean() -> Type {
    Type::Primitive(PrimitiveType::Boolean)
}

pub fn timestamptz() -> Type {
    Type::Primitive(PrimitiveType::Timestamptz)
}

pub fn decimal(precision: u32, scale: u32) -> Type {
    Type::Primitive(PrimitiveType::Decimal { precision, scale })
}

fn asc(source_id: i32) -> SortField {
    SortField {
        source_id,
        transform: Transform::Identity,
        direction: SortDirection::Ascending,
        null_order: NullOrder::First,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const EXAMPLE: TableDef = TableDef {
        name: "example",
        ts_field_id: 2,
        sort_by: &[1, 2],
        fields: || {
            vec![
                req(1, "id", string()),
                req(2, "ts", timestamptz()),
                opt(3, "note", string()),
                req(4, "n", long()),
            ]
        },
    };

    #[test]
    fn creation_partitions_by_day_of_ts_and_sorts() {
        let c = EXAMPLE.creation().unwrap();
        assert_eq!(c.name, "example");
        assert_eq!(c.schema.field_by_name("ts").unwrap().id, 2);
        let spec = c.partition_spec.expect("partitioned");
        assert_eq!(spec.fields()[0].source_id, 2);
        assert_eq!(spec.fields()[0].transform, Transform::Day);
        let order = c.sort_order.expect("sorted");
        let ids: Vec<i32> = order.fields.iter().map(|f| f.source_id).collect();
        assert_eq!(ids, [1, 2]);
        assert_eq!(
            c.properties
                .get("write.parquet.compression-codec")
                .map(String::as_str),
            Some("zstd")
        );
    }
}
