//! Semi-structured values are stored as DuckDB `VARIANT` (issue #35): a table's `other_data`,
//! and each metadata field the BIDS schema types as an object or an array.
//!
//! What these pin fails silently when broken. Text written into a `VARIANT` is stored as one
//! string, so a sidecars table would hold strings of JSON that every reader has to parse again.
//! A JSON string that looks like a number (`"007"`) has to stay a string. The two tables that
//! foreign keys point at keep `JSON`, because DuckDB rewrites a `VARIANT` value by deleting
//! the row, which a referenced row refuses. And a catalog created before the change, whose
//! columns are `JSON` and `TEXT`, keeps those types and still takes a re-index.

mod common;

use std::path::Path;

use bidslake::db::BidsDb;
use bidslake::schema::Schema;
use serde_json::{Value, json};

/// A one-subject, one-session dataset whose files hold each kind of value: arrays of numbers
/// and of objects, nested objects, strings of digits, and explicit nulls. The session matters:
/// `sessions` references `participants`, which is the foreign key a `VARIANT` would break.
fn dataset(root: &Path) {
    let description = json!({
        "Name": "variant",
        "BIDSVersion": "1.10.0",
        "DatasetType": "derivative",
        "GeneratedBy": [{"Name": "pipeline", "Version": "1.0"}],
        "SourceDatasets": [{"DOI": "10.0/source"}],
        "DatasetLinks": {"raw": "../raw"},
        "Funding": null,
        "LabNotebook": {"page": 12},
    });
    common::write(
        root,
        "dataset_description.json",
        description.to_string().as_bytes(),
    );
    common::write(
        root,
        "participants.tsv",
        b"participant_id\tsite\nsub-01\t007\n",
    );
    common::write(
        root,
        "sub-01/sub-01_sessions.tsv",
        b"session_id\tnote\nses-1\t042\n",
    );
    common::write(
        root,
        "sub-01/ses-1/func/sub-01_ses-1_task-rest_bold.nii.gz",
        b"nii",
    );
    let sidecar = json!({
        "RepetitionTime": 2.0,
        "TaskName": "rest",
        "SliceTiming": [0.0, 0.5, 1.0],
        "HardwareFilters": {"Highpass": {"Cutoff": 0.1}},
        "Custom": {"nested": [1, "a", null]},
        "ZeroPadded": "007",
        "Explicit": null,
    });
    common::write(
        root,
        "sub-01/ses-1/func/sub-01_ses-1_task-rest_bold.json",
        sidecar.to_string().as_bytes(),
    );
}

/// The sidecar's keys that no column declares, as `other_data` should hold them.
fn sidecar_other_data() -> Value {
    json!({"Custom": {"nested": [1, "a", null]}, "Explicit": null, "ZeroPadded": "007"})
}

/// The DuckDB type `db` stores `table.column` as.
fn stored_type(db: &BidsDb, table: &str, column: &str) -> String {
    db.conn
        .query_row(
            "SELECT data_type FROM duckdb_columns() WHERE table_name = ? AND column_name = ?",
            [table, column],
            |r| r.get(0),
        )
        .unwrap_or_else(|e| panic!("{table}.{column}: {e}"))
}

/// The one value `sql` selects, parsed as JSON; `None` for SQL NULL.
fn json_value(db: &BidsDb, sql: &str) -> Option<Value> {
    let text: Option<String> = db
        .conn
        .query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    text.map(|t| serde_json::from_str(&t).unwrap_or_else(|e| panic!("{sql} gave {t:?}: {e}")))
}

/// What every catalog, old or new, must hold for [`dataset`], read as JSON whatever the
/// column's type. `as_json` turns a column into the SQL that renders it as JSON text.
fn assert_values(db: &BidsDb, as_json: impl Fn(&str) -> String) {
    let sidecar =
        |column: &str| json_value(db, &format!("SELECT {} FROM sidecars", as_json(column)));
    assert_eq!(sidecar(r#""SliceTiming""#), Some(json!([0.0, 0.5, 1.0])));
    assert_eq!(
        sidecar(r#""HardwareFilters""#),
        Some(json!({"Highpass": {"Cutoff": 0.1}}))
    );
    assert_eq!(sidecar("other_data"), Some(sidecar_other_data()));

    let description = |column: &str| {
        json_value(
            db,
            &format!("SELECT {} FROM dataset_description", as_json(column)),
        )
    };
    assert_eq!(
        description(r#""GeneratedBy""#),
        Some(json!([{"Name": "pipeline", "Version": "1.0"}]))
    );
    assert_eq!(
        description(r#""SourceDatasets""#),
        Some(json!([{"DOI": "10.0/source"}]))
    );
    assert_eq!(
        description(r#""DatasetLinks""#),
        Some(json!({"raw": "../raw"}))
    );
    assert_eq!(
        description("other_data"),
        Some(json!({"LabNotebook": {"page": 12}}))
    );
    // A JSON null in a field of its own is no value at all.
    assert_eq!(description(r#""Funding""#), None);

    // Both TSV overflows went through `read_csv`, which reads every cell as text: a string of
    // digits stays a string.
    assert_eq!(
        json_value(
            db,
            &format!("SELECT {} FROM participants", as_json("other_data"))
        ),
        Some(json!({"site": "007"}))
    );
    assert_eq!(
        json_value(
            db,
            &format!("SELECT {} FROM sessions", as_json("other_data"))
        ),
        Some(json!({"note": "042"}))
    );
}

#[tokio::test]
async fn semi_structured_columns_are_variant() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    dataset(dir.path());
    let db = common::ingest(dir.path()).await?;

    for (table, column) in [
        ("sidecars", "other_data"),
        ("sidecars", "SliceTiming"),
        ("sidecars", "HardwareFilters"),
        ("dataset_description", "other_data"),
        ("dataset_description", "GeneratedBy"),
        ("dataset_description", "DatasetLinks"),
        ("sessions", "other_data"),
    ] {
        assert_eq!(
            stored_type(&db, table, column),
            "VARIANT",
            "{table}.{column}"
        );
    }
    // `sessions` references `participants`, so its overflow keeps JSON.
    assert_eq!(stored_type(&db, "participants", "other_data"), "JSON");
    // A field with a scalar type keeps it.
    assert_eq!(stored_type(&db, "sidecars", "RepetitionTime"), "DOUBLE");
    assert_eq!(stored_type(&db, "sidecars", "TaskName"), "VARCHAR");
    Ok(())
}

/// Each value reads back as the JSON it was written as: arrays and objects as structure, not
/// as a string holding their text, and strings as strings.
#[tokio::test]
async fn values_keep_their_json_types() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    dataset(dir.path());
    let db = common::ingest(dir.path()).await?;
    assert_values(&db, |column| format!("CAST({column} AS JSON)"));
    Ok(())
}

/// A key reads natively, with no JSON rendering of the whole value: the point of the type.
#[tokio::test]
async fn a_key_reads_without_rendering_the_value() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    dataset(dir.path());
    let db = common::ingest(dir.path()).await?;

    let (zero_padded, kind): (String, String) = db.conn.query_row(
        "SELECT variant_extract_string(other_data, 'ZeroPadded'), \
                variant_typeof(variant_extract(other_data, 'ZeroPadded')) FROM sidecars",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!((zero_padded.as_str(), kind.as_str()), ("007", "VARCHAR"));

    let second_slice: f64 = db.conn.query_row(
        r#"SELECT variant_extract("SliceTiming", 2)::DOUBLE FROM sidecars"#,
        [],
        |r| r.get(0),
    )?;
    assert_eq!(second_slice, 0.5);
    Ok(())
}

/// A second run over the same root rewrites what the first wrote: `dataset_description` by
/// `INSERT OR REPLACE`, `sidecars` by delete-then-insert, and the `participants` row the TSV
/// supplies over the stub, while a session references it.
#[tokio::test]
async fn a_reindex_rewrites_every_row() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    dataset(dir.path());
    let db = BidsDb::new(":memory:")?;
    common::ingest_inferred_into(&db, dir.path()).await?;
    common::ingest_inferred_into(&db, dir.path()).await?;

    assert_eq!(common::count(&db, "sidecars")?, 1);
    assert_eq!(common::count(&db, "participants")?, 1);
    assert_values(&db, |column| format!("CAST({column} AS JSON)"));
    Ok(())
}

/// The DDL an older bidslake emitted for `schema`: each `VARIANT` column as the type it had
/// then, `TEXT` for a metadata field typed as an array and `JSON` for any other.
fn pre_variant_ddl(schema: &Schema) -> Vec<String> {
    let bids: Value = serde_json::from_str(bids_schema::SCHEMA_JSON).expect("schema JSON");
    let metadata = bids["objects"]["metadata"]
        .as_object()
        .expect("objects.metadata");
    // The first non-null member of an `anyOf`, else the field's own `type`.
    let json_type = |def: &Value| -> Option<String> {
        let first = def["anyOf"].as_array().and_then(|members| {
            members
                .iter()
                .filter_map(|m| m["type"].as_str())
                .find(|t| *t != "null")
        });
        first.or_else(|| def["type"].as_str()).map(str::to_string)
    };
    schema
        .create_tables_sql()
        .into_iter()
        .map(|ddl| {
            let mut ddl = ddl.replace("other_data VARIANT", "other_data JSON");
            for (name, def) in metadata {
                let variant = format!("\"{name}\" VARIANT");
                if ddl.contains(&variant) {
                    let old = match json_type(def).as_deref() {
                        Some("array") => "TEXT",
                        _ => "JSON",
                    };
                    ddl = ddl.replace(&variant, &format!("\"{name}\" {old}"));
                }
            }
            assert!(
                !ddl.contains("VARIANT"),
                "a VARIANT column left over: {ddl}"
            );
            ddl
        })
        .collect()
}

/// A catalog created before these columns were `VARIANT` keeps its `JSON` and `TEXT` columns:
/// they cannot be altered in place while foreign keys point at their tables, and `compact`
/// copies types as they are. Writes and reads must work on it unchanged, twice over so that
/// every replace path runs against the old types.
#[tokio::test]
async fn a_catalog_from_before_variant_keeps_its_types_and_reindexes() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    dataset(dir.path());
    let db = BidsDb::new(":memory:")?;
    for ddl in pre_variant_ddl(&Schema::load(None)?) {
        db.conn.execute_batch(&ddl)?;
    }
    common::ingest_inferred_into(&db, dir.path()).await?;
    common::ingest_inferred_into(&db, dir.path()).await?;

    assert_eq!(stored_type(&db, "sidecars", "SliceTiming"), "VARCHAR");
    assert_eq!(stored_type(&db, "sidecars", "HardwareFilters"), "JSON");
    assert_eq!(stored_type(&db, "sidecars", "other_data"), "JSON");
    assert_eq!(
        stored_type(&db, "dataset_description", "GeneratedBy"),
        "VARCHAR"
    );
    assert_eq!(stored_type(&db, "sessions", "other_data"), "JSON");
    // Every column already holds JSON text, so it reads as it is.
    assert_values(&db, str::to_string);
    Ok(())
}
