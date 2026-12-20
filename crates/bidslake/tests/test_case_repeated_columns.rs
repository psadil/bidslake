//! A TSV header can hold one column name twice, in different case. bids-examples ds002 has
//! `feedback` and `Feedback` in 68 of its 102 events files, and ds009 has `NumTRs` and
//! `numTRs` in all 24 of its scans files.
//!
//! DuckDB identifiers are case-insensitive, so the batched `read_csv` could not declare both
//! names as they are. It refused the whole batch with a binder error ("Duplicate named
//! argument"), the batch's files were recorded `failed`, and none of their rows reached the
//! catalog.
//!
//! Both columns are now kept, each under the file's own spelling. The read uses an internal
//! alias, and the catalog stores the names only where a name is a case-sensitive string: an
//! `other_data` key, a `tabular_undeclared_columns` row, or a declared column matched exactly.
//! The `sidecars` table already treats two custom keys differing only in case this way
//! (`test_other_data_case.rs`).
//!
//! An empty name (a trailing tab) is the other name DuckDB refuses as a declared column, so it
//! is read under an alias too, and never stored. A header holding one was once left to DuckDB's
//! sniffer instead; the tests of what that got wrong are here as well.

mod common;

use common::{count, ingest, ingest_with_adapters, write};
use serde_json::{Value, json};
use std::path::Path;

const DESCRIPTION: &[u8] = br#"{"Name":"case-repeated columns","BIDSVersion":"1.11.1"}"#;

/// `other_data`, as text, of each row of `table` keyed to the file at `path`, in `order_by`
/// order.
fn rows_of(
    db: &bidslake::db::BidsDb,
    table: &str,
    path: &str,
    order_by: &str,
) -> anyhow::Result<Vec<String>> {
    let sql = format!(
        "SELECT t.other_data::VARCHAR FROM {table} t \
         JOIN file_registry f ON f.file_id = t.file_id \
         WHERE f.file_path = ? ORDER BY {order_by}"
    );
    let mut stmt = db.conn.prepare(&sql)?;
    let rows = stmt
        .query_map([path], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A tabular file's registry status. A batch whose insert fails records its files `failed`,
/// so this tells a failed read from a file that simply held no rows.
fn status_of(db: &bidslake::db::BidsDb, path: &str) -> anyhow::Result<String> {
    Ok(db.conn.query_row(
        "SELECT status FROM file_registry WHERE file_path = ?",
        [path],
        |r| r.get(0),
    )?)
}

fn parsed(other_data: &str) -> Value {
    serde_json::from_str(other_data).unwrap_or_else(|e| panic!("{other_data}: {e}"))
}

/// ds002's shape: both spellings are undeclared, so both land in `other_data`, each with its
/// own column's values.
#[tokio::test]
async fn an_events_file_keeps_both_spellings() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    write(root, "dataset_description.json", DESCRIPTION);
    let events = "sub-01/func/sub-01_task-x_events.tsv";
    write(
        root,
        events,
        b"onset\tduration\tfeedback\tFeedback\n1.0\t2.0\t0.8\tR\n3.0\t2.0\t-1.2\tL\n",
    );

    let db = ingest(root).await?;

    assert_eq!(status_of(&db, events)?, "ingested");
    let rows = rows_of(&db, "events", events, "t.onset")?;
    let other: Vec<Value> = rows.iter().map(|o| parsed(o)).collect();
    assert_eq!(
        other,
        vec![
            json!({"feedback": "0.8", "Feedback": "R"}),
            json!({"feedback": "-1.2", "Feedback": "L"}),
        ]
    );
    Ok(())
}

/// ds009's shape, on a keyed table: the scans row replaces the walk's stub and carries both
/// spellings.
#[tokio::test]
async fn a_scans_file_keeps_both_spellings() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    write(root, "dataset_description.json", DESCRIPTION);
    write(root, "sub-01/func/sub-01_task-x_bold.nii.gz", b"");
    let scans = "sub-01/sub-01_scans.tsv";
    write(
        root,
        scans,
        b"filename\tnumTRs\tNumTRs\nfunc/sub-01_task-x_bold.nii.gz\t196\t200\n",
    );

    let db = ingest(root).await?;

    assert_eq!(status_of(&db, scans)?, "ingested");
    let rows = rows_of(&db, "scans", "sub-01/func/sub-01_task-x_bold.nii.gz", "1")?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(parsed(&rows[0]), json!({"numTRs": "196", "NumTRs": "200"}));
    Ok(())
}

/// A declared column still matches its header name exactly, and its other spelling is stored
/// as an undeclared column. That holds for the column the identity is built from as well, even
/// when the other spelling comes first in the header.
#[tokio::test]
async fn a_declared_column_matches_exactly_and_its_other_spelling_is_kept() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    write(root, "dataset_description.json", DESCRIPTION);
    write(
        root,
        "participants.tsv",
        b"Participant_ID\tparticipant_id\tage\tAge\nS1\tsub-01\t30\tthirty\n",
    );

    let db = ingest(root).await?;

    assert_eq!(status_of(&db, "participants.tsv")?, "ingested");
    let (id, age, other): (String, Option<f64>, String) = db.conn.query_row(
        "SELECT participant_id, age, other_data::VARCHAR FROM participants",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(
        id, "sub-01",
        "the key is read from `participant_id`, not `Participant_ID`"
    );
    assert_eq!(age, Some(30.0), "`age` is typed from its own column");
    assert_eq!(
        parsed(&other),
        json!({"Participant_ID": "S1", "Age": "thirty"})
    );
    Ok(())
}

/// A header with an empty name and a repeat gives each its own alias. The sniffer, which used to
/// read every header with an empty name, renamed the repeat on its own (`Feedback_1`), so
/// `Feedback` was filled from `feedback`'s column.
#[tokio::test]
async fn a_header_with_an_empty_name_and_a_repeat_keeps_both_spellings() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    write(root, "dataset_description.json", DESCRIPTION);
    let events = "sub-01/func/sub-01_task-x_events.tsv";
    write(
        root,
        events,
        b"onset\tduration\tfeedback\tFeedback\t\n1.0\t2.0\t0.8\tR\t\n",
    );

    let db = ingest(root).await?;

    assert_eq!(status_of(&db, events)?, "ingested");
    let rows = rows_of(&db, "events", events, "t.onset")?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        parsed(&rows[0]),
        json!({"feedback": "0.8", "Feedback": "R"})
    );
    Ok(())
}

/// An empty name is read under an alias like a repeat, so a real column called what DuckDB's
/// sniffer names an empty one (`column<i>`, after its index) keeps its own values. The sniffer
/// renamed that real column `column2_1` instead, and `column2` was filled from the empty column.
#[tokio::test]
async fn an_empty_name_does_not_shadow_a_real_column() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    write(root, "dataset_description.json", DESCRIPTION);
    let events = "sub-01/func/sub-01_task-x_events.tsv";
    write(
        root,
        events,
        b"onset\tduration\t\tcolumn2\n1.0\t2.0\tE\tREAL\n",
    );

    let db = ingest(root).await?;

    assert_eq!(status_of(&db, events)?, "ingested");
    let rows = rows_of(&db, "events", events, "t.onset")?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(parsed(&rows[0]), json!({"column2": "REAL"}));
    Ok(())
}

/// A header with an empty name is read in the same dialect as any other header, so the file
/// reads as it would without the empty name. The sniffer guessed a dialect per file instead:
/// here it took `'` for the quote, so `'a<TAB>b'` was one value, where every other header's read
/// splits it at the tab.
#[tokio::test]
async fn an_empty_name_does_not_change_the_dialect() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    write(root, "dataset_description.json", DESCRIPTION);
    let plain = "sub-01/func/sub-01_task-x_events.tsv";
    let trailing = "sub-02/func/sub-02_task-x_events.tsv";
    write(
        root,
        plain,
        b"onset\tduration\tnote\n1.0\t2.0\t'a\tb'\n3.0\t2.0\t'c'\n",
    );
    write(
        root,
        trailing,
        b"onset\tduration\tnote\t\n1.0\t2.0\t'a\tb'\t\n3.0\t2.0\t'c'\t\n",
    );

    let db = ingest(root).await?;

    for events in [plain, trailing] {
        assert_eq!(status_of(&db, events)?, "ingested");
        let rows = rows_of(&db, "events", events, "t.onset")?;
        let other: Vec<Value> = rows.iter().map(|o| parsed(o)).collect();
        assert_eq!(
            other,
            vec![json!({"note": "'a"}), json!({"note": "'c'"})],
            "{events}"
        );
    }
    Ok(())
}

/// A name repeated in exactly the same spelling cannot be stored twice under that name, so its
/// first column is the one kept. The other must not become a duplicate key in the JSON text.
#[tokio::test]
async fn an_exact_repeat_keeps_its_first_column() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    write(root, "dataset_description.json", DESCRIPTION);
    let events = "sub-01/func/sub-01_task-x_events.tsv";
    write(root, events, b"onset\tduration\tfoo\tfoo\n1.0\t2.0\ta\tb\n");

    let db = ingest(root).await?;

    assert_eq!(status_of(&db, events)?, "ingested");
    let rows = rows_of(&db, "events", events, "t.onset")?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0], r#"{"foo":"a"}"#);
    Ok(())
}

/// The ordered read projects the columns it uses inside a subquery, so an aliased column has to
/// be projected under its alias. `asl_context` is ordered: its rows must also keep their line
/// order.
#[tokio::test]
async fn an_ordered_table_keeps_both_spellings_in_line_order() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    write(root, "dataset_description.json", DESCRIPTION);
    let context = "sub-01/perf/sub-01_aslcontext.tsv";
    write(
        root,
        context,
        b"volume_type\tnote\tNote\ncontrol\ta\tA\nlabel\tb\tB\nm0scan\tc\tC\n",
    );

    let db = ingest(root).await?;

    assert_eq!(status_of(&db, context)?, "ingested");
    let rows = rows_of(&db, "asl_context", context, "t.row_idx")?;
    let other: Vec<Value> = rows.iter().map(|o| parsed(o)).collect();
    assert_eq!(
        other,
        vec![
            json!({"note": "a", "Note": "A"}),
            json!({"note": "b", "Note": "B"}),
            json!({"note": "c", "Note": "C"}),
        ]
    );
    Ok(())
}

/// Under `undeclared: catalog` the values are not stored, but both names are recorded.
#[tokio::test]
async fn a_cataloging_table_records_both_spellings() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    write(
        root,
        "dataset_description.json",
        br#"{"Name":"fMRIPrep","BIDSVersion":"1.11.1","DatasetType":"derivative","GeneratedBy":[{"Name":"fMRIPrep","Version":"23.2.0"}]}"#,
    );
    let confounds = "sub-01/func/sub-01_task-rest_desc-confounds_timeseries.tsv";
    write(
        root,
        confounds,
        b"trans_x\ta_comp_cor_00\tA_COMP_COR_00\n0.1\t1\t2\n0.2\t3\t4\n",
    );

    let db = ingest_with_adapters(root, &["fmriprep"]).await?;

    assert_eq!(status_of(&db, confounds)?, "ingested");
    assert_eq!(count(&db, "fmriprep_confounds")?, 2);
    let mut stmt = db.conn.prepare(
        "SELECT name FROM tabular_undeclared_columns \
         WHERE table_name = 'fmriprep_confounds' ORDER BY name",
    )?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(names, vec!["A_COMP_COR_00", "a_comp_cor_00"]);
    Ok(())
}

fn write_motion_tree(root: &Path, channels: [&str; 2]) {
    write(root, "dataset_description.json", DESCRIPTION);
    let stem = "sub-01/motion/sub-01_task-walk_tracksys-imu";
    write(
        root,
        &format!("{stem}_channels.tsv"),
        format!(
            "name\tcomponent\ttype\ttracked_point\tunits\n\
             {}\tx\tPOS\tLeftFoot\tm\n\
             {}\tx\tPOS\tRightFoot\tm\n",
            channels[0], channels[1]
        )
        .as_bytes(),
    );
    write(
        root,
        &format!("{stem}_motion.tsv"),
        b"10.0\t11.0\n20.0\t21.0\n",
    );
    write(
        root,
        &format!("{stem}_motion.json"),
        br#"{"SamplingFrequency":100,"TaskName":"walk"}"#,
    );
}

/// A headerless recording takes its column names from outside the file — a motion file's from
/// its channels file — and declares them to `read_csv` the same way. A repeat there used to
/// fail the read's preflight, which left the file recorded `ingested` with no rows.
#[tokio::test]
async fn a_recording_keeps_both_spellings() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_motion_tree(dir.path(), ["pos_x", "POS_X"]);

    let db = ingest(dir.path()).await?;

    let motion = "sub-01/motion/sub-01_task-walk_tracksys-imu_motion.tsv";
    assert_eq!(status_of(&db, motion)?, "ingested");
    let rows = rows_of(&db, "motion", motion, "t.row_idx")?;
    let other: Vec<Value> = rows.iter().map(|o| parsed(o)).collect();
    assert_eq!(
        other,
        vec![
            json!({"pos_x": "10.0", "POS_X": "11.0"}),
            json!({"pos_x": "20.0", "POS_X": "21.0"}),
        ]
    );
    Ok(())
}
