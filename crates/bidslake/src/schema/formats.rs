//! The formats BIDS gives a value, and how a value in each is stored.
//!
//! A definition in the schema says how its values are written with a `format`, or, for the few
//! columns that have no `type`, with the `Format` in their `definition`. Both use the names on one
//! list, which the metaschema spells out (`definitions.enums.formats`). [`FORMATS`] has a column
//! type for each of them. A test compares the two lists, because nothing else would notice a format
//! that is missing here: its values would be stored as text.
//!
//! Dates and times are the formats whose text has to be read before DuckDB gets it. BIDS allows a
//! time zone after a date, which DuckDB cannot cast, and a sidecar can hold any text at all.
//! [`read`] does it for the values of a JSON file, and `typed_cell` in [`crate::bids`] for the cells
//! of a TSV.
//!
//! The value is stored as it is written, and the time zone after it in a column of its own (see
//! [`timezone_column`]).

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use duckdb::types::{TimeUnit, Value};
use regex::Regex;
use std::sync::LazyLock;

/// Every format BIDS has, and the DuckDB type of a column whose values are in it.
const FORMATS: &[(&str, &str)] = &[
    ("boolean", "BOOLEAN"),
    ("integer", "BIGINT"),
    ("number", "DOUBLE"),
    ("date", "DATE"),
    ("datetime", "TIMESTAMP"),
    ("time", "TIME"),
    // Not a number: `run-01` and `run-1` are different names.
    ("index", "TEXT"),
    ("label", "TEXT"),
    ("string", "TEXT"),
    ("unit", "TEXT"),
    ("hed_version", "TEXT"),
    ("rrid", "TEXT"),
    ("uri", "TEXT"),
    ("bids_uri", "TEXT"),
    ("dataset_relative", "TEXT"),
    ("file_relative", "TEXT"),
    ("participant_relative", "TEXT"),
    ("stimuli_relative", "TEXT"),
];

/// The type of a column whose definition names `format`. Text if it names none, or one that is not
/// in [`FORMATS`], as the schema of a later release may (`--schema`).
pub(super) fn sql_type(format: Option<&serde_json::Value>) -> &'static str {
    let name = format.and_then(serde_json::Value::as_str);
    FORMATS
        .iter()
        .find(|(known, _)| Some(*known) == name)
        .map_or("TEXT", |(_, sql_type)| sql_type)
}

/// The time zone after a date. BIDS has a code there, `2023-06-01UTC`.
pub(crate) const AFTER_A_DATE: &str = " *(Z|[A-Z]{2,}|[+-][0-9]{2}:?[0-9]{2}) *$";

/// The time zone after a time. BIDS has `Z` or an offset there, `2023-06-01T13:45:30+02:00`. A code
/// needs three letters here, because `PM` is not a time zone.
///
/// The end of the time is in the pattern, because the end of `2023-06-01` looks like an offset too.
const AFTER_A_TIME: &str = ":[0-9.]+ *(Z|[A-Z]{3,}|[+-][0-9]{2}(?::?[0-9]{2})?) *$";

/// The pattern whose first group is the time zone in the text for a column of type `sql_type`, for
/// both DuckDB and [`read`]. `None` if BIDS has no time zone there, as in a `TIME`.
pub(crate) fn timezone(sql_type: &str) -> Option<&'static str> {
    match sql_type {
        "DATE" => Some(AFTER_A_DATE),
        "TIMESTAMP" => Some(AFTER_A_TIME),
        _ => None,
    }
}

/// The column for the time zones of the values in `column`, if their type can have one. It has the
/// text that is in the file, and is NULL where the file gives no time zone.
///
/// Despite its name, a `TIMESTAMPTZ` could not have done this. It has a moment in UTC, and most
/// values name none: without a time zone, BIDS means "the local time of the dataset viewer", which
/// nobody knows while indexing.
pub(crate) fn timezone_column(column: &str, sql_type: &str) -> Option<String> {
    timezone(sql_type).map(|_| format!("{column}__timezone"))
}

/// Read `text` as a value of a `DATE`, `TIME` or `TIMESTAMP` column, and the time zone after it.
/// `None` if it is not one, as `n/a` is not, so that the column gets NULL.
pub(super) fn read<'text>(text: &'text str, sql_type: &str) -> Option<(Value, Option<&'text str>)> {
    static DATE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(AFTER_A_DATE).expect("a valid pattern"));
    static TIME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(AFTER_A_TIME).expect("a valid pattern"));

    let text = text.trim();
    let pattern = if sql_type == "DATE" { &DATE } else { &TIME };
    let zone = pattern.captures(text).and_then(|found| found.get(1));
    let written = zone.map_or(text, |zone| text[..zone.start()].trim_end());

    let value = match sql_type {
        "DATE" => Value::Date32(datetime(written)?.date().to_epoch_days()),
        "TIME" => {
            let of_day = time(written)?.signed_duration_since(NaiveTime::MIN);
            Value::Time64(TimeUnit::Microsecond, of_day.num_microseconds()?)
        }
        "TIMESTAMP" => {
            let micros = datetime(written)?.and_utc().timestamp_micros();
            Value::Timestamp(TimeUnit::Microsecond, micros)
        }
        _ => return None,
    };
    Some((value, zone.map(|zone| zone.as_str())))
}

/// A date, and a time of day if there is one. Without one it is midnight, as it is to DuckDB.
fn datetime(text: &str) -> Option<NaiveDateTime> {
    let (date, rest) = ["%Y-%m-%d", "%Y/%m/%d"]
        .iter()
        .find_map(|shape| NaiveDate::parse_and_remainder(text, shape).ok())?;
    let time = match rest {
        "" => NaiveTime::MIN,
        _ => time(rest.strip_prefix(['T', ' '])?)?,
    };
    Some(date.and_time(time))
}

fn time(text: &str) -> Option<NaiveTime> {
    ["%H:%M:%S%.f", "%H:%M"]
        .iter()
        .find_map(|shape| NaiveTime::parse_from_str(text, shape).ok())
        // `:60` is a leap second to chrono, and DuckDB has none.
        .filter(|time| time.nanosecond() < 1_000_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    /// A format that only BIDS has would be stored as text without a word, as `time` was. One that
    /// only this list has is never used, as `float` was not.
    #[test]
    fn the_formats_are_those_of_the_metaschemas() {
        let metaschemas: Vec<serde_json::Value> = bids_schema::metaschema::METASCHEMAS
            .iter()
            .map(|metaschema| serde_json::from_str(metaschema.json).unwrap())
            .collect();
        let of_bids: BTreeSet<&str> = metaschemas
            .iter()
            .flat_map(|metaschema| {
                metaschema["definitions"]["enums"]["formats"]["enum"]
                    .as_array()
                    .expect("a metaschema lists the formats")
            })
            .filter_map(serde_json::Value::as_str)
            .collect();

        let ours: BTreeSet<&str> = FORMATS.iter().map(|(name, _)| *name).collect();

        assert_eq!(ours, of_bids);
    }

    /// Any text that the bundled schema's pattern for `format` matches.
    fn allowed(format: &'static str) -> impl Strategy<Value = String> {
        let schema: serde_json::Value = serde_json::from_str(bids_schema::SCHEMA_JSON).unwrap();
        let pattern = &schema["objects"]["formats"][format]["pattern"];
        prop::string::string_regex(pattern.as_str().expect("the format has a pattern")).unwrap()
    }

    /// `text` on the first of June. The patterns also match days that do not exist, such as
    /// `2023-99-99`.
    fn on_a_real_day(text: String) -> String {
        format!("{}06-01{}", &text[..5], &text[10..])
    }

    /// Text that BIDS allows in a temporal format, and the type of its column.
    fn dates_and_times() -> impl Strategy<Value = (String, &'static str)> {
        prop_oneof![
            allowed("date").prop_map(|text| (on_a_real_day(text), "DATE")),
            allowed("time").prop_map(|text| (text, "TIME")),
            // BIDS allows a leap second, and DuckDB has none.
            allowed("datetime")
                .prop_map(|text| (on_a_real_day(text).replace(":60", ":59"), "TIMESTAMP")),
        ]
    }

    proptest! {
        /// Drawn from the schema's own patterns, so that a release that allows more than this can
        /// read fails here. The time zone is what follows the ten characters of a date, or the
        /// nineteen of a datetime and its fraction. A time has none, and no column for one.
        #[test]
        fn whatever_bids_allows_is_kept((text, sql_type) in dates_and_times()) {
            let width = match sql_type { "DATE" => 10, "TIMESTAMP" => 19, _ => text.len() };
            let zone = text[width..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
            let expected = (!zone.is_empty()).then_some(zone);

            let kept = read(&text, sql_type).map(|(_, zone)| zone);

            prop_assert_eq!(kept, Some(expected));
        }
    }
}
