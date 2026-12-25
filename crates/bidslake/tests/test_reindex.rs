//! What a second `index` of the same root does with the rows of the first.
//!
//! Which table a file's rows go to depends on the BIDS schema, on the overlays and on the code,
//! so it can change between two runs into one catalog. The second run then has to clear a table
//! that it does not write to, and that its own schema may not even have.

mod common;

use bidslake::db::BidsDb;
use bidslake::schema::{AppliedOverlay, Ingestion, Schema};
use common::{count, ingest, ingest_with_schema, ingest_with_schema_into, write};
use rstest::rstest;
use std::path::Path;
use std::process::Command;

/// A table that BIDS has no rule for: without an overlay it is skipped.
const LAB: &str = "sub-01/func/sub-01_task-rest_lab.tsv";
const BOLD: &str = "sub-01/func/sub-01_task-rest_bold.nii.gz";
const BOLD_JSON: &str = "sub-01/func/sub-01_task-rest_bold.json";
const EVENTS: &str = "sub-01/func/sub-01_task-rest_events.tsv";
const SCANS: &str = "sub-01/sub-01_scans.tsv";
const DWI: &str = "sub-01/dwi/sub-01_dwi.nii.gz";
const BVAL: &str = "sub-01/dwi/sub-01_dwi.bval";
const BVEC: &str = "sub-01/dwi/sub-01_dwi.bvec";
const FIELDMAP_JSON: &str = "sub-01/fmap/sub-01_dir-AP_epi.json";
const MOTION: &str = "sub-01/motion/sub-01_task-walk_tracksys-imu_motion.tsv";
const CHANNELS: &str = "sub-01/motion/sub-01_task-walk_tracksys-imu_channels.tsv";

/// A dataset with a file for each way in which rows reach the catalog.
fn write_dataset(root: &Path) {
    write(
        root,
        "dataset_description.json",
        br#"{"Name": "study", "BIDSVersion": "1.11.1"}"#,
    );
    write(root, BOLD, b"");
    write(
        root,
        BOLD_JSON,
        br#"{"RepetitionTime": 2.0, "TaskName": "rest"}"#,
    );
    write(root, EVENTS, b"onset\tduration\n0\t1\n2\t1\n");
    write(
        root,
        SCANS,
        b"filename\tacq_time\nfunc/sub-01_task-rest_bold.nii.gz\t2020-01-01T00:00:00\n",
    );
    write(root, LAB, b"lab_score\trater\n1\tA\n2\tB\n");
    write(root, DWI, b"");
    write(root, BVAL, b"0 1000 1000\n");
    write(root, BVEC, b"0 1 0\n0 0 1\n1 0 0\n");
    write_fieldmap(root, BOLD);
    write(root, MOTION, b"0.1\t0.2\n0.3\t0.4\n");
    write(
        root,
        CHANNELS,
        b"name\tcomponent\ttype\ttracked_point\tunits\n\
          acc_x\tx\tACCEL\tfoot\tm/s^2\nacc_y\ty\tACCEL\tfoot\tm/s^2\n",
    );
}

/// A field map that is intended for `image`.
fn write_fieldmap(root: &Path, image: &str) {
    write(root, "sub-01/fmap/sub-01_dir-AP_epi.nii.gz", b"");
    let image = image.strip_prefix("sub-01/").expect("an image of sub-01");
    let sidecar = serde_json::json!({ "IntendedFor": image });
    write(root, FIELDMAP_JSON, sidecar.to_string().as_bytes());
}

/// An overlay whose one rule, `rule`, describes [`LAB`]. The table is called after the rule.
fn lab_overlay(rule: &str) -> serde_json::Value {
    serde_json::json!({
        "objects": {
            "columns": {
                "lab_score": {
                    "name": "lab_score",
                    "display_name": "Lab score",
                    "description": "A score only this lab records.\n",
                    "type": "integer"
                }
            }
        },
        "rules": {
            "tabular_data": {
                "lab": {
                    rule: {
                        "selectors": ["suffix == \"lab\""],
                        "columns": { "lab_score": "optional" },
                        "additional_columns": "allowed"
                    }
                }
            }
        }
    })
}

/// BIDS with [`lab_overlay`] for `rule`, or plain BIDS for `None`.
fn schema(rule: Option<&str>) -> anyhow::Result<Schema> {
    let overlays: Vec<AppliedOverlay> = rule
        .map(|rule| AppliedOverlay {
            source: rule.to_string(),
            content: lab_overlay(rule),
        })
        .into_iter()
        .collect();
    Schema::load_with_overlays(None, &overlays)
}

/// Every table besides the registry that holds rows of the file at `path`.
///
/// The tables come from the catalog, so that one of an earlier run's overlay counts too.
fn tables_with_rows_of(db: &BidsDb, path: &str) -> anyhow::Result<Vec<String>> {
    let tables: Vec<String> = db
        .conn
        .prepare(
            "SELECT table_name FROM duckdb_tables() \
             JOIN duckdb_columns() USING (database_name, schema_name, table_name) \
             WHERE column_name = 'file_id' AND table_name <> 'file_registry' ORDER BY ALL",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut holding = Vec::new();
    for table in tables {
        let rows: i64 = db.conn.query_row(
            &format!(
                "SELECT count(*) FROM {table} JOIN file_registry r USING (file_id) \
                 WHERE r.file_path = ?"
            ),
            [path],
            |r| r.get(0),
        )?;
        if rows > 0 {
            holding.push(table);
        }
    }
    Ok(holding)
}

/// The files that the file at `path` links to.
fn links_from(db: &BidsDb, path: &str) -> anyhow::Result<Vec<String>> {
    Ok(db
        .conn
        .prepare(
            "SELECT target_file_path FROM file_associations \
             JOIN file_registry ON file_id = source_file_id WHERE file_path = ? ORDER BY ALL",
        )?
        .query_map([path], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// A file keeps no rows in the table that an earlier run gave it. That table belongs to an overlay
/// the second run was not given, so nothing in the second run's own schema leads to it.
#[rstest]
#[case::skipped_now(None, &[])]
#[case::in_another_table_now(Some("NewLab"), &["new_lab"])]
#[tokio::test]
async fn a_reindex_clears_the_table_a_file_has_left(
    #[case] rule: Option<&str>,
    #[case] expected: &[&str],
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let db = ingest_with_schema(dir.path(), schema(Some("OldLab"))?).await?;

    ingest_with_schema_into(&db, dir.path(), schema(rule)?).await?;

    assert_eq!(tables_with_rows_of(&db, LAB)?, expected);
    Ok(())
}

/// The same for a table made under another policy. Each policy changes the columns, and columns are
/// what tells such a table from one that the user added.
#[rstest]
#[case::rows_in_no_order(r#"{ "ordered": false }"#)]
#[case::undeclared_columns_not_stored(r#"{ "undeclared": "catalog" }"#)]
#[tokio::test]
async fn a_reindex_clears_the_table_a_file_has_left_whatever_its_policy(
    #[case] policy: &str,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let ingestion = Ingestion::from_sources(&[
        bids_schema::bundled_ingestion_source("base").expect("the base ingestion policy"),
        &format!(r#"{{ "IngestionSchemaVersion": "0.1.0", "tables": {{ "old_lab": {policy} }} }}"#),
    ])?;
    let overlay = AppliedOverlay {
        source: "OldLab".to_string(),
        content: lab_overlay("OldLab"),
    };
    let first = Schema::load_full(None, &[overlay], ingestion, &[])?;
    let db = ingest_with_schema(dir.path(), first).await?;

    ingest_with_schema_into(&db, dir.path(), schema(None)?).await?;

    assert_eq!(count(&db, "old_lab")?, 0);
    Ok(())
}

/// The same when the schema has not changed but the files have, so that this run has nothing to
/// write to a table that the last run filled. A run that clears only what it writes to leaves the
/// old rows there.
#[rstest]
#[case::metadata_deleted(BOLD, BOLD_JSON, None, &["scans"])]
#[case::no_longer_in_scans_tsv(BOLD, SCANS, Some("filename\tacq_time\n"), &["sidecars"])]
#[case::table_emptied(EVENTS, EVENTS, Some(""), &[])]
#[tokio::test]
async fn a_reindex_clears_rows_the_dataset_no_longer_gives(
    #[case] file: &str,
    #[case] changed: &str,
    #[case] content: Option<&str>,
    #[case] expected: &[&str],
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let db = ingest(dir.path()).await?;
    match content {
        Some(content) => write(dir.path(), changed, content.as_bytes()),
        None => std::fs::remove_file(dir.path().join(changed))?,
    }

    ingest_with_schema_into(&db, dir.path(), schema(None)?).await?;

    assert_eq!(tables_with_rows_of(&db, file)?, expected);
    Ok(())
}

/// A gradient file has a row per volume, keyed by the volume's number. Replacing rows by key alone
/// would leave the volumes past the end of a file that got shorter.
#[rstest]
#[case::bval(BVAL, "0 1000\n", "bvals")]
#[case::bvec(BVEC, "0 1\n0 0\n1 0\n", "bvecs")]
#[tokio::test]
async fn a_reindex_clears_the_volumes_a_gradient_file_has_lost(
    #[case] file: &str,
    #[case] shorter: &str,
    #[case] table: &str,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let db = ingest(dir.path()).await?;
    write(dir.path(), file, shorter.as_bytes());

    ingest_with_schema_into(&db, dir.path(), schema(None)?).await?;

    assert_eq!(count(&db, table)?, 2);
    Ok(())
}

/// A link's key is both of its ends. Replacing links by key alone would leave the old one beside
/// the new one, and the field map would look as if it were intended for both images.
#[tokio::test]
async fn a_reindex_clears_a_link_that_a_file_no_longer_declares() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let db = ingest(dir.path()).await?;
    write_fieldmap(dir.path(), DWI);

    ingest_with_schema_into(&db, dir.path(), schema(None)?).await?;

    assert_eq!(links_from(&db, FIELDMAP_JSON)?, [DWI]);
    Ok(())
}

/// A file that an `ignore` rule claims gets no registry row, so a run does not replace the one it
/// has. What that row says about reading the file must not outlive the rows that were read.
#[tokio::test]
async fn a_cleared_file_no_longer_says_it_was_ingested() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let db = ingest(dir.path()).await?;
    let events: String = db.conn.query_row(
        "SELECT file_id::VARCHAR FROM file_registry WHERE file_path = ?",
        [EVENTS],
        |r| r.get(0),
    )?;

    db.clear_files(&schema(None)?, &[events.parse()?])?;

    let status: Option<String> = db.conn.query_row(
        "SELECT status FROM file_registry WHERE file_path = ?",
        [EVENTS],
        |r| r.get(0),
    )?;
    assert_eq!(status, None);
    Ok(())
}

/// Most tables have no key that a second copy of a row would conflict with. If the clear misses
/// one of them, a re-index doubles its rows without an error.
#[tokio::test]
async fn an_unchanged_reindex_keeps_each_row_once() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let db = ingest_with_schema(dir.path(), schema(Some("OldLab"))?).await?;
    let rows_per_table = |db: &BidsDb| -> anyhow::Result<Vec<(String, i64)>> {
        let tables: Vec<String> = db
            .conn
            .prepare("SELECT table_name FROM duckdb_tables() ORDER BY ALL")?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        tables
            .into_iter()
            .map(|table| Ok((table.clone(), count(db, &table)?)))
            .collect()
    };
    let first = rows_per_table(&db)?;

    ingest_with_schema_into(&db, dir.path(), schema(Some("OldLab"))?).await?;

    assert_eq!(rows_per_table(&db)?, first);
    Ok(())
}

/// A file that is gone from disk keeps its rows. Whether it should be there is for the user to
/// say, and `bidslake verify` is what tells them (docs/adr/0007).
#[tokio::test]
async fn a_reindex_leaves_the_rows_of_a_deleted_file() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let db = ingest_with_schema(dir.path(), schema(Some("OldLab"))?).await?;
    std::fs::remove_file(dir.path().join(LAB))?;

    ingest_with_schema_into(&db, dir.path(), schema(None)?).await?;

    assert_eq!(tables_with_rows_of(&db, LAB)?, ["old_lab"]);
    Ok(())
}

/// The same for its links, even to a file that is still there. A link goes with the file that it
/// starts from.
#[tokio::test]
async fn a_reindex_leaves_the_links_of_a_deleted_file() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let db = ingest(dir.path()).await?;
    std::fs::remove_file(dir.path().join(FIELDMAP_JSON))?;

    ingest_with_schema_into(&db, dir.path(), schema(None)?).await?;

    assert_eq!(links_from(&db, FIELDMAP_JSON)?, [BOLD]);
    Ok(())
}

/// Indexing one root says nothing about the files of another, even in a dataset that has both and
/// where they hold the same paths (docs/adr/0005).
#[tokio::test]
async fn a_reindex_leaves_the_rows_of_another_root() -> anyhow::Result<()> {
    let (indexed_again, other) = (tempfile::tempdir()?, tempfile::tempdir()?);
    write_dataset(indexed_again.path());
    write_dataset(other.path());
    let db = ingest_with_schema(indexed_again.path(), schema(Some("OldLab"))?).await?;
    ingest_with_schema_into(&db, other.path(), schema(Some("OldLab"))?).await?;

    ingest_with_schema_into(&db, indexed_again.path(), schema(None)?).await?;

    assert_eq!(count(&db, "old_lab")?, 2);
    Ok(())
}

/// A catalog is a DuckDB file, so people can keep tables of their own in it. One that is keyed the
/// way bidslake keys its own is still not bidslake's to clear.
#[rstest]
#[case::a_rating_per_file("SELECT file_id, 'good' AS rating FROM file_registry")]
#[case::a_flag_per_volume("SELECT file_id, row_idx, b > 0 AS weighted FROM bvals")]
#[tokio::test]
async fn a_reindex_leaves_a_table_that_bidslake_did_not_make(
    #[case] select: &str,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let db = ingest(dir.path()).await?;
    db.conn
        .execute_batch(&format!("CREATE TABLE mine AS {select}"))?;
    let before = count(&db, "mine")?;

    ingest_with_schema_into(&db, dir.path(), schema(None)?).await?;

    assert_eq!(count(&db, "mine")?, before);
    Ok(())
}

/// `bidslake index` over `root` into `catalog`, with [`lab_overlay`] for `rule` if there is one.
/// Returns what the run wrote to stderr.
fn index(root: &Path, catalog: &Path, rule: Option<&str>) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bidslake"));
    command.arg("index").arg("-i").arg(root);
    command.arg("-o").arg(catalog);
    if let Some(rule) = rule {
        let overlay = catalog.with_file_name("overlay.json");
        std::fs::write(&overlay, lab_overlay(rule).to_string()).expect("write the overlay");
        command.arg("--overlay").arg(overlay);
    }
    let output = command.output().expect("run bidslake");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "index failed: {stderr}");
    stderr
}

/// Rows that are gone after a run have to be named. Leaving out an `--adapter` or `--overlay` by
/// mistake removes all that it had added for the dataset, and nothing else would say so.
#[rstest]
#[case::what_was_lost("old_lab: 2 row(s) of 1 file(s)")]
#[case::why_it_may_be_a_mistake("This run's schema has no table old_lab.")]
fn a_reindex_names_the_rows_it_did_not_replace(#[case] message: &str) {
    let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    write_dataset(dir.path());
    let catalog = out.path().join("catalog.duckdb");
    index(dir.path(), &catalog, Some("OldLab"));

    let stderr = index(dir.path(), &catalog, None);

    assert!(
        stderr.contains(message),
        "should say {message:?}:\n{stderr}"
    );
}

/// A run that writes every row again has removed nothing worth a word. Every re-index deletes rows
/// on its way, so a message that counted those would appear each time and soon be ignored.
#[test]
fn an_unchanged_reindex_reports_nothing_removed() {
    let (dir, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    write_dataset(dir.path());
    let catalog = out.path().join("catalog.duckdb");
    index(dir.path(), &catalog, Some("OldLab"));

    let stderr = index(dir.path(), &catalog, Some("OldLab"));

    assert!(
        !stderr.contains("Removed"),
        "nothing changed, so nothing was removed:\n{stderr}"
    );
}
