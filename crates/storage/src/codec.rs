// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Conversion between row types and Arrow record batches.
//!
//! Encoding builds columns in table-schema order against the Arrow schema derived from the
//! Iceberg schema (it carries the `PARQUET:field_id` metadata the Parquet writer matches on).
//! Decoding is name-based and casts loosely, because query results may come back with
//! different-but-compatible Arrow types (e.g. `Utf8View`, widened decimals).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use datafusion::arrow::array::{
    Array, ArrayRef, BooleanArray, Decimal128Array, Int32Array, Int64Array, StringArray,
    TimestampMicrosecondArray,
};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, SchemaRef as ArrowSchemaRef, TimeUnit};
use datafusion::arrow::error::ArrowError;
use datafusion::arrow::record_batch::RecordBatch;
use iceberg::arrow::UTC_TIME_ZONE;

use crate::table::TableDef;

/// A row type that maps onto one Iceberg table.
pub trait Row: Clone + Send + Sync + std::fmt::Debug + 'static {
    const TABLE: &'static TableDef;
    /// Columns in table-schema order.
    fn columns(rows: &[Self]) -> Result<Vec<ArrayRef>, ArrowError>;
}

pub fn to_batch<R: Row>(rows: &[R], schema: ArrowSchemaRef) -> Result<RecordBatch, ArrowError> {
    RecordBatch::try_new(schema, R::columns(rows)?)
}

/// `u64` → `i64` for a `long` column, saturating instead of wrapping.
pub fn sat(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

pub fn ts_col<T>(rows: &[T], f: impl Fn(&T) -> DateTime<Utc>) -> ArrayRef {
    Arc::new(
        TimestampMicrosecondArray::from_iter_values(rows.iter().map(|r| f(r).timestamp_micros()))
            .with_timezone(UTC_TIME_ZONE),
    )
}

pub fn str_col<T>(rows: &[T], f: impl Fn(&T) -> &str) -> ArrayRef {
    Arc::new(StringArray::from_iter_values(rows.iter().map(f)))
}

pub fn opt_str_col<T>(rows: &[T], f: impl Fn(&T) -> Option<&str>) -> ArrayRef {
    Arc::new(rows.iter().map(f).collect::<StringArray>())
}

/// A string column of `Display` values (ids and the like).
pub fn display_col<T, D: std::fmt::Display>(rows: &[T], f: impl Fn(&T) -> D) -> ArrayRef {
    Arc::new(StringArray::from_iter_values(
        rows.iter().map(|r| f(r).to_string()),
    ))
}

pub fn i64_col<T>(rows: &[T], f: impl Fn(&T) -> i64) -> ArrayRef {
    Arc::new(Int64Array::from_iter_values(rows.iter().map(f)))
}

pub fn opt_i64_col<T>(rows: &[T], f: impl Fn(&T) -> Option<i64>) -> ArrayRef {
    Arc::new(rows.iter().map(f).collect::<Int64Array>())
}

pub fn opt_i32_col<T>(rows: &[T], f: impl Fn(&T) -> Option<i32>) -> ArrayRef {
    Arc::new(rows.iter().map(f).collect::<Int32Array>())
}

pub fn opt_bool_col<T>(rows: &[T], f: impl Fn(&T) -> Option<bool>) -> ArrayRef {
    Arc::new(rows.iter().map(f).collect::<BooleanArray>())
}

/// A `decimal(precision, scale)` column from unscaled integers.
pub fn decimal_col<T>(
    rows: &[T],
    precision: u8,
    scale: i8,
    f: impl Fn(&T) -> i128,
) -> Result<ArrayRef, ArrowError> {
    Ok(Arc::new(
        Decimal128Array::from_iter_values(rows.iter().map(f))
            .with_precision_and_scale(precision, scale)?,
    ))
}

// ---------------------------------------------------------------------------
// Decoding helpers (name-based, cast-tolerant)
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("column `{0}` missing from result")]
    Missing(String),
    #[error("column `{0}`: {1}")]
    Arrow(String, ArrowError),
    #[error("column `{column}` row {row}: {msg}")]
    Value {
        column: String,
        row: usize,
        msg: String,
    },
}

/// Column accessor over one result batch.
pub struct Cols<'a>(pub &'a RecordBatch);

impl Cols<'_> {
    fn column(&self, name: &str, to: &DataType) -> Result<ArrayRef, DecodeError> {
        let col = self
            .0
            .column_by_name(name)
            .ok_or_else(|| DecodeError::Missing(name.to_owned()))?;
        if col.data_type() == to {
            Ok(col.clone())
        } else {
            cast(col, to).map_err(|e| DecodeError::Arrow(name.to_owned(), e))
        }
    }

    pub fn opt_str(&self, name: &str) -> Result<Vec<Option<String>>, DecodeError> {
        let col = self.column(name, &DataType::Utf8)?;
        let arr = col
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("cast to Utf8 yields StringArray");
        Ok(arr.iter().map(|v| v.map(str::to_owned)).collect())
    }

    pub fn str(&self, name: &str) -> Result<Vec<String>, DecodeError> {
        self.opt_str(name)?
            .into_iter()
            .enumerate()
            .map(|(row, v)| v.ok_or_else(|| null(name, row)))
            .collect()
    }

    pub fn opt_i64(&self, name: &str) -> Result<Vec<Option<i64>>, DecodeError> {
        let col = self.column(name, &DataType::Int64)?;
        let arr = col
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cast to Int64 yields Int64Array");
        Ok(arr.iter().collect())
    }

    /// Non-null integers; nulls (e.g. from an empty `SUM`) read as 0.
    pub fn i64_or_zero(&self, name: &str) -> Result<Vec<i64>, DecodeError> {
        Ok(self
            .opt_i64(name)?
            .into_iter()
            .map(Option::unwrap_or_default)
            .collect())
    }

    pub fn u64_or_zero(&self, name: &str) -> Result<Vec<u64>, DecodeError> {
        Ok(self
            .i64_or_zero(name)?
            .into_iter()
            .map(|v| u64::try_from(v).unwrap_or_default())
            .collect())
    }

    pub fn opt_i32(&self, name: &str) -> Result<Vec<Option<i32>>, DecodeError> {
        let col = self.column(name, &DataType::Int32)?;
        let arr = col
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("cast to Int32 yields Int32Array");
        Ok(arr.iter().collect())
    }

    pub fn opt_bool(&self, name: &str) -> Result<Vec<Option<bool>>, DecodeError> {
        let col = self.column(name, &DataType::Boolean)?;
        let arr = col
            .as_any()
            .downcast_ref::<BooleanArray>()
            .expect("cast to Boolean yields BooleanArray");
        Ok(arr.iter().collect())
    }

    pub fn ts(&self, name: &str) -> Result<Vec<DateTime<Utc>>, DecodeError> {
        let col = self.column(
            name,
            &DataType::Timestamp(TimeUnit::Microsecond, Some(UTC_TIME_ZONE.into())),
        )?;
        let arr = col
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("cast to Timestamp(us) yields TimestampMicrosecondArray");
        arr.iter()
            .enumerate()
            .map(|(row, v)| {
                let micros = v.ok_or_else(|| null(name, row))?;
                DateTime::from_timestamp_micros(micros).ok_or_else(|| DecodeError::Value {
                    column: name.to_owned(),
                    row,
                    msg: format!("timestamp {micros} out of range"),
                })
            })
            .collect()
    }

    /// A `decimal(_, scale)` column as its unscaled integers, e.g. micro-dollars for scale 6
    /// (nulls read as 0).
    pub fn decimal_unscaled(&self, name: &str, scale: i8) -> Result<Vec<i64>, DecodeError> {
        let col = self.column(name, &DataType::Decimal128(38, scale))?;
        let arr = col
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .expect("cast to Decimal128 yields Decimal128Array");
        Ok(arr
            .iter()
            .map(|v| v.map_or(0, |v| i64::try_from(v).unwrap_or(i64::MAX)))
            .collect())
    }

    /// Non-null strings parsed into `T` (ids, enums).
    pub fn parsed<T: std::str::FromStr>(&self, name: &str) -> Result<Vec<T>, DecodeError>
    where
        T::Err: std::fmt::Display,
    {
        self.str(name)?
            .into_iter()
            .enumerate()
            .map(|(row, s)| parse_value(name, row, &s))
            .collect()
    }

    /// Nullable strings parsed into `T`.
    pub fn opt_parsed<T: std::str::FromStr>(
        &self,
        name: &str,
    ) -> Result<Vec<Option<T>>, DecodeError>
    where
        T::Err: std::fmt::Display,
    {
        self.opt_str(name)?
            .into_iter()
            .enumerate()
            .map(|(row, s)| s.map(|s| parse_value(name, row, &s)).transpose())
            .collect()
    }
}

fn parse_value<T: std::str::FromStr>(column: &str, row: usize, s: &str) -> Result<T, DecodeError>
where
    T::Err: std::fmt::Display,
{
    s.parse().map_err(|e: T::Err| DecodeError::Value {
        column: column.to_owned(),
        row,
        msg: e.to_string(),
    })
}

fn null(column: &str, row: usize) -> DecodeError {
    DecodeError::Value {
        column: column.to_owned(),
        row,
        msg: "unexpected null".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::tests::EXAMPLE;
    use iceberg::arrow::schema_to_arrow_schema;

    #[derive(Debug, Clone, PartialEq)]
    struct Example {
        id: String,
        ts: DateTime<Utc>,
        note: Option<String>,
        n: u64,
    }

    impl Row for Example {
        const TABLE: &'static TableDef = &EXAMPLE;
        fn columns(rows: &[Self]) -> Result<Vec<ArrayRef>, ArrowError> {
            Ok(vec![
                str_col(rows, |r| &r.id),
                ts_col(rows, |r| r.ts),
                opt_str_col(rows, |r| r.note.as_deref()),
                i64_col(rows, |r| sat(r.n)),
            ])
        }
    }

    #[test]
    fn rows_round_trip_through_arrow() {
        let rows = vec![
            Example {
                id: "a".into(),
                ts: DateTime::from_timestamp_micros(1_764_000_000_123_456).unwrap(),
                note: Some("x".into()),
                n: 7,
            },
            Example {
                id: "b".into(),
                ts: DateTime::from_timestamp_micros(1_764_000_000_000_001).unwrap(),
                note: None,
                n: u64::MAX,
            },
        ];
        let schema = Arc::new(schema_to_arrow_schema(&EXAMPLE.schema()).unwrap());
        let batch = to_batch(&rows, schema).unwrap();
        let c = Cols(&batch);
        assert_eq!(c.str("id").unwrap(), ["a", "b"]);
        assert_eq!(c.ts("ts").unwrap(), [rows[0].ts, rows[1].ts]);
        assert_eq!(c.opt_str("note").unwrap(), [Some("x".to_owned()), None]);
        assert_eq!(c.i64_or_zero("n").unwrap(), [7, i64::MAX], "saturates");
        assert_eq!(c.parsed::<String>("id").unwrap(), ["a", "b"]);
        assert!(matches!(c.str("missing"), Err(DecodeError::Missing(_))));
    }
}
