//! Headerless continuous recordings: the `_motion.tsv` path end to end.
//!
//! A recording has no header row, so its column names come from outside the file —
//! for `motion`, from the `name` column of the `_channels.tsv` beside it, in that
//! file's line order. That correspondence is the whole contract: column N of the
//! recording is channel N of the channels file, and nothing in the recording itself
//! records which is which.
//!
//! The vendored corpus cannot cover this — every `*_motion.tsv` in `bids-examples` is
//! a 1-byte placeholder — so the tree is synthetic, as in `test_overlay.rs`.

mod common;

use common::{count, ingest, texts, write};
use rstest::rstest;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Channel names in deliberately non-alphabetical order, so "in line order" is
/// actually being tested rather than coincidentally matching a sort.
const CHANNELS: [&str; 3] = ["t_z", "t_x", "t_y"];

fn write_motion_tree(root: &Path) {
    let motion = root.join("sub-01/motion");
    fs::create_dir_all(&motion).unwrap();
    fs::write(
        root.join("dataset_description.json"),
        r#"{"Name":"motion test","BIDSVersion":"1.11.1"}"#,
    )
    .unwrap();

    let stem = "sub-01_task-walk_tracksys-imu";
    fs::write(
        motion.join(format!("{stem}_channels.tsv")),
        format!(
            "name\tcomponent\ttype\ttracked_point\tunits\n\
             {}\tz\tPOS\tLeftFoot\tm\n\
             {}\tx\tPOS\tLeftFoot\tm\n\
             {}\ty\tPOS\tLeftFoot\tm\n",
            CHANNELS[0], CHANNELS[1], CHANNELS[2]
        ),
    )
    .unwrap();

    // Headerless: the first line is already data. Values are chosen so each cell
    // identifies its (row, column) unambiguously.
    fs::write(
        motion.join(format!("{stem}_motion.tsv")),
        "10.0\t11.0\t12.0\n20.0\t21.0\t22.0\n30.0\t31.0\t32.0\n",
    )
    .unwrap();
    fs::write(
        motion.join(format!("{stem}_motion.json")),
        r#"{"SamplingFrequency":100,"TaskName":"walk"}"#,
    )
    .unwrap();
}

/// The recording's columns are the channels file's `name` column, in its line order,
/// and row N of the recording is sample N. A folder that is called like a column says nothing of
/// what is in it.
#[rstest]
#[case::plain("dataset")]
#[case::folder_named_after_a_channel("t_x=99")]
#[case::folder_named_line("line=99")]
#[tokio::test]
async fn a_motion_recording_is_keyed_by_its_channels_file(
    #[case] folder: &str,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join(folder);
    write_motion_tree(&root);
    let db = ingest(&root).await?;

    assert_eq!(count(&db, "motion_channels")?, 3, "3 channels ingested");
    assert_eq!(count(&db, "motion")?, 3, "3 samples ingested");

    // `motion` is a bare table: no schema-declared columns, so every value lands in
    // `other_data` keyed by channel name.
    let rows: Vec<(i64, String)> = {
        let mut stmt = db
            .conn
            .prepare("SELECT row_idx, other_data::VARCHAR FROM motion ORDER BY row_idx")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    assert_eq!(
        rows.iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![0, 1, 2],
        "row_idx records the recording's line order"
    );

    // The key set is exactly the channel names — not a positional `column_0`, and not
    // the channels file's own header.
    let first: HashMap<String, String> = serde_json::from_str(&rows[0].1)?;
    let mut keys: Vec<&String> = first.keys().collect();
    keys.sort();
    let mut expected: Vec<&str> = CHANNELS.to_vec();
    expected.sort();
    assert_eq!(keys, expected, "columns are named by the channels file");

    // ...and in the channels file's *line* order, which is the load-bearing part:
    // `t_z` is channel 0, so it takes the first column of every sample.
    assert_eq!(first["t_z"], "10.0");
    assert_eq!(first["t_x"], "11.0");
    assert_eq!(first["t_y"], "12.0");

    let last: HashMap<String, String> = serde_json::from_str(&rows[2].1)?;
    assert_eq!(last["t_z"], "30.0", "row 2 is the third sample");

    Ok(())
}

/// Nothing else names a recording's columns. So its samples are left out if the channels file is
/// missing, and its status says that they were.
#[tokio::test]
async fn a_recording_without_its_channels_file_is_skipped() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_motion_tree(dir.path());
    fs::write(
        dir.path()
            .join("sub-01/motion/sub-01_task-walk_tracksys-optical_motion.tsv"),
        "1.0\t2.0\n",
    )?;

    let db = ingest(dir.path()).await?;

    let recordings = texts(
        &db,
        "SELECT concat_ws(' ', tracksys, status, (SELECT count(*) FROM motion \
         WHERE file_id = f.file_id)) FROM all_files f \
         WHERE suffix = 'motion' AND extension = '.tsv' ORDER BY 1",
    )?;
    assert_eq!(recordings, ["imu ingested 3", "optical skipped 0"]);
    Ok(())
}

/// A row of the channels file that is not UTF-8 is lost, and every name after it would move one
/// column to the left. DuckDB fits any number of names to any number of columns, so nothing but the
/// two counts tells. Most recordings in `bids-examples` hold an empty line or nothing.
#[rstest]
#[case::a_channel_is_not_utf8(
    b"name\tunits\nt_z\tm\nt_x\t\xb5m\nt_y\tm\n",
    b"1\t2\t3\n",
    "failed 0"
)]
#[case::a_channel_has_no_name(b"name\nt_z\nn/a\nt_y\n", b"1\t2\t3\n", "failed 0")]
#[case::a_column_is_missing(b"name\nt_z\nt_x\n", b"n/a\n", "failed 0")]
#[case::two_columns_have_no_name(b"name\nt_z\n", b"1\t2\t\n", "failed 0")]
#[case::a_column_without_a_name_begins_empty(b"name\nt_z\nt_x\n", b"1\t2\t\n3\t4\t5\n", "failed 0")]
#[case::some_lines_end_in_a_tab(b"name\nt_z\nt_x\n", b"1\t2\t\n3\t4\n", "ingested 2")]
#[case::the_last_value_is_empty(b"name\nt_z\nt_x\n", b"1\t\n", "ingested 1")]
#[case::no_line_is_a_comment(b"name\nt_z\nt_x\n", b"1#\t2\n", "ingested 1")]
#[case::lines_end_differently(b"name\nt_z\nt_x\n", b"1\t2\r\n3\t4\n", "ingested 2")]
#[case::a_sample_is_not_utf8(b"name\nt_z\nt_x\n", b"1\t2\n3\t\xb5\n", "ingested 1")]
#[case::an_empty_line(b"name\nt_z\nt_x\n", b"\n", "ingested 0")]
#[case::an_empty_file(b"name\nt_z\nt_x\n", b"", "ingested 0")]
#[tokio::test]
async fn a_recording_needs_a_name_for_each_column(
    #[case] channels: &[u8],
    #[case] samples: &[u8],
    #[case] expected: &str,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let stem = "sub-01/motion/sub-01_task-walk_tracksys-imu";
    write(dir.path(), &format!("{stem}_channels.tsv"), channels);
    write(dir.path(), &format!("{stem}_motion.tsv"), samples);

    let db = ingest(dir.path()).await?;

    let recordings = texts(
        &db,
        "SELECT concat_ws(' ', status, (SELECT count(*) FROM motion)) FROM all_files \
         WHERE suffix = 'motion'",
    )?;
    assert_eq!(recordings, [expected]);
    Ok(())
}

/// The sidecar names the columns of every other recording.
#[tokio::test]
async fn a_recording_needs_a_name_for_each_column_in_its_sidecar() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let stem = "sub-01/func/sub-01_task-rest_physio";
    let sidecar = br#"{"Columns": ["cardiac", "trigger"]}"#;
    write(dir.path(), &format!("{stem}.json"), sidecar);
    write(dir.path(), &format!("{stem}.tsv"), b"1\t2\t3\n");

    let db = ingest(dir.path()).await?;

    let recordings = texts(
        &db,
        "SELECT concat_ws(' ', status, (SELECT count(*) FROM physio)) FROM all_files \
         WHERE suffix = 'physio' AND extension = '.tsv'",
    )?;
    assert_eq!(recordings, ["failed 0"]);
    Ok(())
}

/// The recording table carries no typed columns of its own — the property that makes
/// it "bare", and the reason its values are JSON strings rather than DOUBLEs.
#[tokio::test]
async fn a_bare_recording_table_has_only_its_structural_columns() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_motion_tree(dir.path());
    let db = ingest(dir.path()).await?;

    let cols: Vec<String> = {
        let mut stmt = db.conn.prepare(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = 'motion' ORDER BY ordinal_position",
        )?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?
    };
    assert_eq!(cols, vec!["file_id", "row_idx", "other_data"]);
    Ok(())
}
