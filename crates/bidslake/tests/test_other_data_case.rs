//! `other_data` must keep every key that fills no column — including two that differ only in
//! case, and a second spelling of a declared field.
//!
//! BIDS names are case-sensitive: the reference validator reports a required `TaskName`
//! missing from a sidecar that spells it `taskname`. So a key fills a column only when it is
//! spelled exactly as the column is, and any other spelling is an undeclared key like any
//! other. The one exception is an alias: DuckDB cannot hold two columns whose names differ only
//! in case, so where BIDS declares such a pair, one name fills the other's column. In BIDS
//! 1.11.2 that is `MISCChannelCount`, the deprecated spelling of `MiscChannelCount`.
//!
//! BIDS metadata is CamelCase by convention, so this needs a sidecar with custom fields to
//! trigger — which is exactly what a converter or a lab pipeline writes.

use bidslake::db::BidsDb;
use bidslake::schema::Schema;
use serde_json::{Value, json};

const FILE: &str = "sub-01/func/sub-01_task-rest_bold.nii.gz";
/// Any well-formed id will do — these tests never resolve it back to a path.
const FILE_ID: &str = "00000000-0000-8000-8000-000000424242";

/// A catalog with the standard schema and the `file_registry` row `sidecars` keys against —
/// that foreign key is enforced on this insert path, so the parent has to exist first.
fn db() -> anyhow::Result<(BidsDb, Schema)> {
    let db = BidsDb::new(":memory:")?;
    let schema = Schema::load(None)?;
    db.create_tables(&schema)?;
    db.insert(
        &schema,
        "file_registry",
        &json!({
            "file_id": FILE_ID,
            "dataset_id": "d",
            "root_uri": "file:///r",
            "file_path": FILE,
        }),
    )?;
    Ok((db, schema))
}

/// Insert `metadata` as the file's sidecars row, then read back `column` (as text) and
/// `other_data` (parsed; `{}` when NULL).
fn stored(metadata: Value, column: &str) -> anyhow::Result<(Option<String>, Value)> {
    let (db, schema) = db()?;
    let mut row = metadata;
    row["file_id"] = FILE_ID.into();
    db.insert(&schema, "sidecars", &row)?;

    let (value, other): (Option<String>, Option<String>) = db.conn.query_row(
        &format!(
            r#"SELECT "{column}"::VARCHAR, other_data::VARCHAR
               FROM sidecars JOIN all_files USING (file_id) WHERE dataset_id = 'd'"#
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let other = match other {
        Some(text) => serde_json::from_str(&text)?,
        None => json!({}),
    };
    Ok((value, other))
}

/// Two undeclared keys that differ only in case are two keys, and both survive.
#[test]
fn case_colliding_undeclared_keys_both_survive() -> anyhow::Result<()> {
    let (_, other) = stored(
        json!({"CustomField": "upper", "customfield": "lower"}),
        "TaskName",
    )?;

    assert_eq!(
        other,
        json!({"CustomField": "upper", "customfield": "lower"})
    );
    Ok(())
}

/// A declared field fills its column only under its own spelling. Any other is undeclared
/// and kept verbatim, where the reference validator would also say the field is missing.
#[test]
fn a_declared_field_fills_its_column_only_under_its_exact_spelling() -> anyhow::Result<()> {
    let (rt, other) = stored(
        json!({"repetitiontime": 2.0, "OnlyCustom": 1}),
        "RepetitionTime",
    )?;

    assert_eq!(rt, None, "repetitiontime is not RepetitionTime");
    assert_eq!(other, json!({"repetitiontime": 2.0, "OnlyCustom": 1}));
    Ok(())
}

/// The regression: a second spelling of a declared field beside the real one used to vanish,
/// stored neither in the column (the exact spelling had it) nor in `other_data` (whose
/// membership test also ignored case). Inheritance produces exactly this row when a deeper
/// sidecar misspells a key a shallower one spells correctly, since the merge keeps both.
#[test]
fn a_second_spelling_of_a_declared_field_survives_in_other_data() -> anyhow::Result<()> {
    let (task, other) = stored(
        json!({"TaskName": "rest", "taskname": "deeper"}),
        "TaskName",
    )?;

    assert_eq!(task.as_deref(), Some("rest"));
    assert_eq!(other, json!({"taskname": "deeper"}));
    Ok(())
}

/// Alone, the deprecated `MISCChannelCount` fills the `MiscChannelCount` column it is an alias
/// of, and is not also kept in `other_data`.
#[test]
fn the_deprecated_alias_fills_the_column_it_stands_for() -> anyhow::Result<()> {
    let (count, other) = stored(json!({"MISCChannelCount": 3}), "MiscChannelCount")?;

    assert_eq!(count.as_deref(), Some("3"));
    assert_eq!(other, json!({}));
    Ok(())
}

/// Beside the name it stands for, the alias loses the column and is kept in `other_data`.
#[test]
fn beside_the_name_it_stands_for_the_alias_survives_in_other_data() -> anyhow::Result<()> {
    let (count, other) = stored(
        json!({"MISCChannelCount": 3, "MiscChannelCount": 7}),
        "MiscChannelCount",
    )?;

    assert_eq!(count.as_deref(), Some("7"));
    assert_eq!(other, json!({"MISCChannelCount": 3}));
    Ok(())
}
