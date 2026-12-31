//! `INTERVAL`s as durations, which Polars can read.
//!
//! DuckDB exports an `INTERVAL` as Arrow's `month_day_nano_interval`, which counts months, days
//! and nanoseconds apart. Polars has no such type, and it panics instead of returning an error,
//! which Python's `except Exception` does not catch. So each `INTERVAL` becomes a duration here,
//! a single count of microseconds, before the result leaves Rust.
//!
//! A day counts as 24 hours, as in DuckDB's `epoch(...)`. A month has no fixed length, so a value
//! with months is an error. `epoch(...)` takes 30 days for one, but whoever reads a duration could
//! not tell that from an exact length. The difference of two timestamps never has months.

use std::sync::Arc;

use anyhow::{Context, bail};
use arrow::array::{ArrayData, IntervalMonthDayNanoArray, make_array};
use arrow::datatypes::{
    DataType, DurationMicrosecondType, FieldRef, IntervalMonthDayNano, IntervalUnit, Schema,
    SchemaRef, TimeUnit,
};
use arrow::record_batch::RecordBatch;

/// The result with a duration for each `INTERVAL`, also inside lists, structs and maps.
///
/// The type goes by the schema and not by the values, so a column has the same one when it is
/// empty or all `NULL`.
pub(crate) fn as_durations(
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
) -> anyhow::Result<(SchemaRef, Vec<RecordBatch>)> {
    let fields: Vec<_> = schema.fields().iter().map(readable_field).collect();
    let readable = Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()));
    if readable == schema {
        return Ok((schema, batches));
    }
    let mut converted = Vec::with_capacity(batches.len());
    for batch in batches {
        let mut columns = Vec::with_capacity(batch.num_columns());
        for (column, field) in batch.columns().iter().zip(readable.fields()) {
            let data = readable_data(column.to_data())
                .with_context(|| format!("reading column {:?}", field.name()))?;
            columns.push(make_array(data));
        }
        converted.push(RecordBatch::try_new(Arc::clone(&readable), columns)?);
    }
    Ok((readable, converted))
}

fn readable_field(field: &FieldRef) -> FieldRef {
    let data_type = readable_type(field.data_type());
    Arc::new(field.as_ref().clone().with_data_type(data_type))
}

/// `data_type` with a duration for each `INTERVAL` in it. The nested types are the ones that
/// DuckDB exports and Polars reads.
fn readable_type(data_type: &DataType) -> DataType {
    match data_type {
        DataType::Interval(IntervalUnit::MonthDayNano) => DataType::Duration(TimeUnit::Microsecond),
        DataType::List(item) => DataType::List(readable_field(item)),
        DataType::LargeList(item) => DataType::LargeList(readable_field(item)),
        DataType::FixedSizeList(item, len) => DataType::FixedSizeList(readable_field(item), *len),
        DataType::Struct(fields) => DataType::Struct(fields.iter().map(readable_field).collect()),
        DataType::Map(entries, sorted) => DataType::Map(readable_field(entries), *sorted),
        other => other.clone(),
    }
}

/// `data` in its [`readable_type`].
fn readable_data(data: ArrayData) -> anyhow::Result<ArrayData> {
    let data_type = readable_type(data.data_type());
    if data_type == *data.data_type() {
        return Ok(data);
    }
    if matches!(data.data_type(), DataType::Interval(_)) {
        // `try_unary` skips the `NULL`s, whose slots DuckDB leaves unwritten.
        let durations = IntervalMonthDayNanoArray::from(data)
            .try_unary::<_, DurationMicrosecondType, _>(microseconds)?;
        return Ok(durations.into());
    }
    let mut children = Vec::with_capacity(data.child_data().len());
    for child in data.child_data() {
        children.push(readable_data(child.clone())?);
    }
    let builder = data.into_builder().data_type(data_type);
    Ok(builder.child_data(children).build()?)
}

/// The length of one `INTERVAL`. It loses nothing, because DuckDB counts in microseconds too.
fn microseconds(interval: IntervalMonthDayNano) -> anyhow::Result<i64> {
    const PER_DAY: i64 = 24 * 60 * 60 * 1_000_000;
    if interval.months != 0 {
        bail!(
            "it has an INTERVAL with months, and a month has no fixed length. For the exact time \
             between two timestamps, subtract them (`a - b`). For seconds, select `epoch(...)` of \
             it, which counts a month as 30 days and a year as 365.25"
        );
    }
    let days = i64::from(interval.days).checked_mul(PER_DAY);
    let total = days.and_then(|days| days.checked_add(interval.nanoseconds / 1_000));
    match total {
        // DuckDB multiplies its microseconds by 1000 without a check for overflow, so 293 years
        // in hours arrive as minus 292. A remainder gives that away, up to 73,000 years.
        Some(total) if interval.nanoseconds % 1_000 == 0 => Ok(total),
        _ => bail!(
            "it has an INTERVAL that is too long for a duration. For seconds, select `epoch(...)` \
             of it"
        ),
    }
}
