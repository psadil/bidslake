//! BIDS writes `n/a` for a missing value, including in columns the schema types as numeric, and
//! files hold other values that their column has no place for. Each must become `NULL` rather than
//! aborting the insert — an aborted row would take every other field on it with it, and inside the
//! ingest transaction would poison the whole run.
//!
//! A date or time has a place for all but its time zone, which goes to a column of its own. A
//! decimal becomes the 64-bit float closest to it.

mod common;

use bidslake::db::BidsDb;
use bidslake::schema::{AppliedOverlay, Schema};
use common::{ingest, ingest_as, ingest_into, ingest_with_schema, texts, write};
use rstest::rstest;
use serde_json::{Value, json};
use tempfile::TempDir;

#[test]
fn na_in_a_numeric_column_becomes_null() -> anyhow::Result<()> {
    let temp_dir = TempDir::new()?;
    let db_path = temp_dir.path().join("test_na.duckdb");
    let db = BidsDb::new(db_path.to_str().unwrap())?;
    let schema = Schema::load(None).unwrap();
    db.create_tables(&schema)?;

    // `sidecars` foreign-keys into the registry, so the file has to exist first. Any
    // well-formed id will do — this test is about `n/a`, not about the key.
    let file_id = bidslake::bids::file_id(
        "ds000002",
        "file:///r",
        "sub-01/func/sub-01_task-x_run-01_bold.nii.gz",
    )
    .to_string();
    db.insert(
        &schema,
        "file_registry",
        &json!({
            "file_id": file_id,
            "dataset_id": "ds000002",
            "root_uri": "file:///r",
            "file_path": "sub-01/func/sub-01_task-x_run-01_bold.nii.gz",
        }),
    )?;

    // `RepetitionTime` is a DOUBLE; `EchoTime` beside it is a real number, so this also pins
    // that one bad value does not cost the rest of the row.
    db.insert(
        &schema,
        "sidecars",
        &json!({ "file_id": file_id, "RepetitionTime": "n/a", "EchoTime": 0.03 }),
    )?;

    let (tr, te): (Option<f64>, Option<f64>) = db.conn.query_row(
        "SELECT RepetitionTime, EchoTime FROM sidecars WHERE file_id = ?",
        [&file_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(tr, None, "`n/a` in a numeric column must store NULL");
    assert_eq!(te, Some(0.03), "and must not cost the rest of the row");
    Ok(())
}

/// A catalog that has a PET image and nothing about it yet, and the id of the image.
fn catalog_of_one_image(schema: &Schema) -> anyhow::Result<(BidsDb, String)> {
    let db = BidsDb::new(":memory:")?;
    db.create_tables(schema)?;
    let path = "sub-01/pet/sub-01_pet.nii.gz";
    let file_id = bidslake::bids::file_id("ds", "file:///r", path).to_string();
    let file = json!({
        "file_id": file_id, "dataset_id": "ds", "root_uri": "file:///r", "file_path": path,
    });
    db.append_rows(schema, "file_registry", &[file])?;
    Ok((db, file_id))
}

/// What the catalog holds for a field of a sidecar, as text, and for the `EchoTime` beside it.
fn stored(field: &str, value: Value) -> anyhow::Result<(Option<String>, Option<f64>)> {
    let schema = Schema::load(None)?;
    let (db, file_id) = catalog_of_one_image(&schema)?;

    let sidecar = json!({ "file_id": file_id, field: value, "EchoTime": 0.03 });
    db.append_rows(&schema, "sidecars", &[sidecar])?;

    Ok(db.conn.query_row(
        &format!("SELECT CAST({field} AS VARCHAR), EchoTime FROM sidecars"),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// The Appender, which writes the `sidecars` of an index, stops the run at a value it cannot cast.
#[rstest]
#[case::number_for_a_date("ScanDate", json!(20230601))]
#[case::list_for_a_date("ScanDate", json!(["2023-06-01"]))]
#[case::nan_for_an_integer("EEGChannelCount", json!("NaN"))]
#[case::infinity_for_an_integer("EEGChannelCount", json!("inf"))]
#[case::fraction_past_64_bits("EEGChannelCount", json!(1e30))]
#[case::integer_past_64_bits("EEGChannelCount", json!(9_223_372_036_854_775_808_u64))]
#[case::empty_list_for_a_number("FlipAngle", json!([]))]
#[case::two_numbers_for_one("FlipAngle", json!([12, 15]))]
#[case::list_in_a_list("FlipAngle", json!([[12]]))]
#[case::list_for_a_boolean("MTState", json!([true]))]
fn a_value_its_column_cannot_hold_is_null(
    #[case] field: &str,
    #[case] value: Value,
) -> anyhow::Result<()> {
    let got = stored(field, value)?;

    assert_eq!(got, (None, Some(0.03)));
    Ok(())
}

/// BIDS lets a field such as `FlipAngle` hold a number or a list of numbers. A field for a list or
/// for text keeps the list.
#[rstest]
#[case::number("FlipAngle", json!([12.5]), "12.5")]
#[case::number_as_text("FlipAngle", json!(["60"]), "60.0")]
#[case::integer("EEGChannelCount", json!([64]), "64")]
#[case::field_for_a_list("SliceTiming", json!([0.5]), "[0.5]")]
#[case::field_for_an_object("Levels", json!([1]), "[1]")]
#[case::field_for_text("Manufacturer", json!([1]), "[1]")]
fn a_list_with_one_number_fills_a_numeric_column(
    #[case] field: &str,
    #[case] value: Value,
    #[case] expected: &str,
) -> anyhow::Result<()> {
    let got = stored(field, value)?;

    assert_eq!(got, (Some(expected.to_string()), Some(0.03)));
    Ok(())
}

/// Text in each format for dates and times, and what the catalog holds for it: the value, and the
/// time zone from the column next to it.
const DATES_AND_TIMES: [(&str, &str, &str); 33] = [
    ("date", "2023-06-01", "2023-06-01"),
    // BIDS allows a code for the time zone. The others are common ways to write one.
    ("date", "2023-06-01UTC", "2023-06-01 UTC"),
    ("date", "2023-06-01Z", "2023-06-01 Z"),
    ("date", "2023-06-01 EST", "2023-06-01 EST"),
    ("date", "2023-06-01+02:00", "2023-06-01 +02:00"),
    ("date", "2023-06-01T23:30:00-05:00", "2023-06-01 -05:00"),
    ("date", "2023/6/1", "2023-06-01"),
    ("date", " 2023-06-01 ", "2023-06-01"),
    ("date", "2023-02-31", ""),
    ("date", "06/01/2023", ""),
    ("date", "20230601", ""),
    ("date", "n/a", ""),
    ("date", "UNKNOWN", ""),
    ("date", "", ""),
    ("time", "13:45:30", "13:45:30"),
    ("time", "9:05:00", "09:05:00"),
    ("time", "13:45", "13:45:00"),
    ("time", "13:45:30.25", "13:45:30.25"),
    // BIDS has no time zone here, so there is no column for one.
    ("time", "13:45:30+02:00", "13:45:30"),
    ("time", "13:45:30 +02:00", "13:45:30"),
    ("time", "1:45:30 PM", ""),
    ("time", "13:45:60", ""),
    ("time", "ScanStart", ""),
    ("datetime", "2023-06-01T13:45:30", "2023-06-01 13:45:30"),
    (
        "datetime",
        "2023-06-01T13:45:30.25Z",
        "2023-06-01 13:45:30.25 Z",
    ),
    (
        "datetime",
        "2023-06-01T13:45:30+02:00",
        "2023-06-01 13:45:30 +02:00",
    ),
    (
        "datetime",
        "2023-06-01T23:30:00-05",
        "2023-06-01 23:30:00 -05",
    ),
    (
        "datetime",
        "2023-06-01 13:45:30 EST",
        "2023-06-01 13:45:30 EST",
    ),
    ("datetime", "2023-06-01 13:45", "2023-06-01 13:45:00"),
    ("datetime", "2023-06-01", "2023-06-01 00:00:00"),
    ("datetime", "2023-06-01T13:45:60Z", ""),
    ("datetime", "2023-02-31T13:45:30", ""),
    ("datetime", "n/a", ""),
];

/// What BIDS lacks for the test below: two kinds of TSV with a column in each of the formats, one
/// of them a recording, and a sidecar field that is a `datetime`.
fn dates_and_times_overlay() -> AppliedOverlay {
    let term = |name: &str, format: &str| {
        json!({
            "name": name,
            "display_name": name,
            "description": "For a test.\n",
            "type": "string",
            "format": format,
        })
    };
    let rule = |suffix: &str| {
        json!({
            "selectors": [format!("suffix == \"{suffix}\""), "extension == \".tsv\""],
            "columns": { "a_date": "optional", "a_time": "optional", "a_datetime": "optional" },
            "additional_columns": "allowed",
        })
    };
    AppliedOverlay {
        source: "dates-and-times".to_string(),
        content: json!({
            "objects": {
                "columns": {
                    "a_date": term("a_date", "date"),
                    "a_time": term("a_time", "time"),
                    "a_datetime": term("a_datetime", "datetime"),
                },
                "metadata": { "ADatetime": term("ADatetime", "datetime") },
            },
            "rules": { "tabular_data": { "clocks": {
                "Clock": rule("clock"),
                "Motion": rule("motion"),
            }}},
        }),
    }
}

/// The date or time is the one that was written, and the time zone after it is not lost. Two pieces
/// of code read these, one for JSON and one for TSV files, and they agree.
#[rstest]
#[case::in_a_sidecar(
    "SELECT concat_ws(' ', ScanDate, ScanDate__timezone, TimeZero, \
                      ADatetime, ADatetime__timezone) \
     FROM sidecars JOIN file_registry USING (file_id) ORDER BY file_path"
)]
#[case::in_a_tsv(
    "SELECT concat_ws(' ', a_date, a_date__timezone, a_time, a_datetime, a_datetime__timezone) \
     FROM clock ORDER BY row_idx"
)]
#[case::in_a_recording(
    "SELECT concat_ws(' ', a_date, a_date__timezone, a_time, a_datetime, a_datetime__timezone) \
     FROM motion ORDER BY row_idx"
)]
#[tokio::test]
async fn a_date_or_time_is_stored_as_written(#[case] query: &str) -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    write(
        dir.path(),
        "dataset_description.json",
        br#"{"Name": "ds", "BIDSVersion": "1.11.1"}"#,
    );
    let mut rows = String::new();
    for (run, (format, text, _)) in DATES_AND_TIMES.iter().enumerate() {
        let (field, cells) = match *format {
            "date" => ("ScanDate", [text, "n/a", "n/a"]),
            "time" => ("TimeZero", ["n/a", text, "n/a"]),
            _ => ("ADatetime", ["n/a", "n/a", text]),
        };
        rows += &format!("{}\n", cells.join("\t"));
        let image = format!("sub-01/pet/sub-01_run-{run:02}_pet");
        write(dir.path(), &format!("{image}.nii.gz"), b"");
        let sidecar = json!({ field: text }).to_string();
        write(dir.path(), &format!("{image}.json"), sidecar.as_bytes());
    }
    let table = format!("a_date\ta_time\ta_datetime\n{rows}");
    write(dir.path(), "sub-01/pet/sub-01_clock.tsv", table.as_bytes());
    // The names of a recording's columns are in the file beside it.
    let recording = "sub-01/motion/sub-01_task-walk_tracksys-imu";
    write(
        dir.path(),
        &format!("{recording}_channels.tsv"),
        b"name\na_date\na_time\na_datetime\n",
    );
    write(
        dir.path(),
        &format!("{recording}_motion.tsv"),
        rows.as_bytes(),
    );
    let schema = Schema::load_with_overlays(None, &[dates_and_times_overlay()])?;

    let db = ingest_with_schema(dir.path(), schema).await?;

    let written = DATES_AND_TIMES.map(|(_, text, _)| text);
    let stored: Vec<(&str, String)> = written.into_iter().zip(texts(&db, query)?).collect();
    let expected = DATES_AND_TIMES.map(|(_, text, stored)| (text, stored.to_string()));
    assert_eq!(stored, expected);
    Ok(())
}

/// A query can compare a number from a sidecar with one from a TSV, so both have to be read as the
/// same float. Without `float_roundtrip`, `serde_json` reads this one as `9.015002776235423`.
#[tokio::test]
async fn a_decimal_is_stored_as_written() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    write(dir.path(), "sub-01/func/sub-01_task-rest_bold.nii.gz", b"");
    write(
        dir.path(),
        "sub-01/func/sub-01_task-rest_bold.json",
        br#"{"RecordingDuration": 9.015002776235425, "SliceTiming": [9.015002776235425],
             "MyField": 9.015002776235425}"#,
    );
    write(
        dir.path(),
        "participants.tsv",
        b"participant_id\tage\nsub-01\t9.015002776235425\n",
    );

    let db = ingest(dir.path()).await?;

    let stored = texts(
        &db,
        "SELECT concat_ws(' ', age, RecordingDuration, SliceTiming, s.other_data) \
         FROM participants, sidecars s",
    )?;
    let expected =
        r#"9.015002776235425 9.015002776235425 [9.015002776235425] {"MyField":9.015002776235425}"#;
    assert_eq!(stored, [expected]);
    Ok(())
}

/// An index writes its sidecars with the Appender. The other three bind the same values to a
/// statement, which leaves them as they are.
#[rstest]
#[case::append_rows(|db: &BidsDb, schema: &Schema, row: &Value| {
    db.append_rows(schema, "sidecars", std::slice::from_ref(row))
})]
#[case::insert(|db: &BidsDb, schema: &Schema, row: &Value| db.insert(schema, "sidecars", row))]
#[case::insert_or_replace(|db: &BidsDb, schema: &Schema, row: &Value| {
    db.insert_or_replace(schema, "sidecars", row)
})]
#[case::insert_many_if_absent(|db: &BidsDb, schema: &Schema, row: &Value| {
    db.insert_many_if_absent(schema, "sidecars", std::slice::from_ref(row))
})]
fn every_writer_stores_dates_and_times(
    #[case] store: fn(&BidsDb, &Schema, &Value) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let schema = Schema::load_with_overlays(None, &[dates_and_times_overlay()])?;
    let (db, file_id) = catalog_of_one_image(&schema)?;
    let sidecar = json!({
        "file_id": file_id,
        "ScanDate": "2023-06-01UTC",
        "TimeZero": "13:45:30",
        "ADatetime": "2023-06-01T13:45:30.25Z",
    });

    store(&db, &schema, &sidecar)?;

    let stored = texts(
        &db,
        "SELECT concat_ws(' ', ScanDate, ScanDate__timezone, TimeZero, \
                          ADatetime, ADatetime__timezone) FROM sidecars",
    )?;
    assert_eq!(stored, ["2023-06-01 UTC 13:45:30 2023-06-01 13:45:30.25 Z"]);
    Ok(())
}

/// A catalog from before the columns for time zones gets them from the next index, which fills them
/// for the files it reads.
#[rstest]
#[case::sidecars("sidecars", "ScanDate__timezone")]
#[case::scans("scans", "acq_time__timezone")]
#[case::sessions("sessions", "acq_time__timezone")]
#[tokio::test]
async fn an_older_catalog_gains_the_time_zones(
    #[case] table: &str,
    #[case] column: &str,
) -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let image = "sub-01/ses-1/pet/sub-01_ses-1_pet";
    write(dir.path(), &format!("{image}.nii.gz"), b"");
    write(
        dir.path(),
        &format!("{image}.json"),
        br#"{"ScanDate": "2023-06-01Z"}"#,
    );
    write(
        dir.path(),
        "sub-01/ses-1/sub-01_ses-1_scans.tsv",
        b"filename\tacq_time\npet/sub-01_ses-1_pet.nii.gz\t2023-06-01T13:45:30Z\n",
    );
    write(
        dir.path(),
        "sub-01/sub-01_sessions.tsv",
        b"session_id\tacq_time\nses-1\t2023-06-01T13:45:30Z\n",
    );
    let db = ingest_as(dir.path(), "ds").await?;
    db.conn
        .execute(&format!("ALTER TABLE {table} DROP COLUMN {column}"), [])?;

    ingest_into(&db, dir.path(), "ds").await?;

    let zones = texts(&db, &format!("SELECT {column} FROM {table}"))?;
    assert_eq!(zones, ["Z"]);
    Ok(())
}
