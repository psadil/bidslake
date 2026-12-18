//! The ingest's tolerance for per-file failures, inside its single transaction.
//!
//! `bidslake index` runs the whole ingest in one transaction (`main.rs`; the `tests/common`
//! helpers mirror it), and a handful of per-file failures are logged and skipped rather than
//! abandoning the dataset. That works only while those failures leave the transaction usable.
//! DuckDB 2.0 made *every* error abort the transaction it happens in
//! (`ALL_ERRORS_INVALIDATE_TRANSACTION`), where 1.5.5 exempted parser, binder and catalog
//! errors; `BidsDb` restores the 1.5.5 rule. These tests pin both halves of it — what
//! survives, and what still poisons — and the one tolerated failure the ingest is documented
//! to rely on.

mod common;

use bids_schema::term_map::bundled_term_map;
use bidslake::schema::{AppliedOverlay, Ingestion, Schema};
use bidslake::{bids::BidsParser, db::BidsDb, fs::LocalFileSystem};
use common::{count, write};

/// A catalog error (a table that does not exist) and a binder error (a column that does not)
/// each fail their own statement and leave the transaction committable.
#[test]
fn catalog_and_binder_errors_leave_the_transaction_usable() -> anyhow::Result<()> {
    let db = BidsDb::new(":memory:")?;
    db.conn.execute_batch("CREATE TABLE t (i INTEGER)")?;

    let txn = db.conn.unchecked_transaction()?;
    assert!(db.conn.execute("DELETE FROM no_such_table", []).is_err());
    assert!(
        db.conn
            .execute("INSERT INTO t (no_such_column) VALUES (1)", [])
            .is_err()
    );
    db.conn.execute("INSERT INTO t VALUES (1)", [])?;
    txn.commit()?;

    assert_eq!(count(&db, "t")?, 1);
    Ok(())
}

/// The restored rule is 1.5.5's, not a blanket pass: an error raised while a statement runs —
/// here an IO error, reading a file that is not there — still aborts the transaction. It
/// always did, which is why the ingest pre-flights each `read_csv` on a separate connection.
#[test]
fn an_io_error_still_aborts_the_transaction() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let missing = dir.path().join("missing.tsv");
    let db = BidsDb::new(":memory:")?;

    let _txn = db.conn.unchecked_transaction()?;
    let read = format!("SELECT count(*) FROM read_csv('{}')", missing.display());
    assert!(
        db.conn
            .query_row(&read, [], |r| r.get::<_, i64>(0))
            .is_err()
    );

    let after = db
        .conn
        .query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
        .expect_err("an IO error must still abort the transaction");
    assert!(
        after.to_string().contains("aborted"),
        "expected an aborted-transaction error, got: {after}"
    );
    Ok(())
}

/// `aseg.stats` with `# Measure` lines, which the `fs_stats` reader routes to
/// `freesurfer_measures` by name, and per-structure rows, which go to `freesurfer_aseg`.
const ASEG_STATS: &str = "\
# Title Segmentation Statistics
#
# Measure BrainSeg, BrainSegVol, Brain Segmentation Volume, 1200000.000000, mm^3
# Measure EstimatedTotalIntraCranialVol, eTIV, Estimated Total Intracranial Volume, 1500000.000000, mm^3
# ColHeaders  Index SegId NVoxels Volume_mm3 StructName normMean normStdDev normMin normMax normRange
  1   4   5000   5100.0  Left-Lateral-Ventricle   35.0  10.0  10  90  80
  2  43   4800   4900.5  Right-Lateral-Ventricle  36.0  11.0  12  92  80
";

/// End to end, through the failure `flush_reader_table` exists to tolerate: a reader names a
/// table the schema does not declare. The bundled FreeSurfer overlay, minus
/// `freesurfer_measures`, leaves the `fs_stats` reader's `# Measure` rows with nowhere to
/// go — a catalog error, logged and dropped — while the file's per-structure rows, its
/// registry status and the commit must all go through.
#[tokio::test]
async fn a_reader_table_the_schema_does_not_declare_does_not_abort_the_ingest() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    write(dir.path(), "sub-01/stats/aseg.stats", ASEG_STATS.as_bytes());

    let mut overlay =
        bids_schema::overlay::bundled_overlay("freesurfer").expect("bundled freesurfer overlay");
    overlay["rules"]["tabular_data"]["freesurfer"]
        .as_object_mut()
        .expect("the freesurfer overlay's tabular rules")
        .remove("freesurfer_measures")
        .expect("the bundled overlay declares freesurfer_measures");
    let overlays = [AppliedOverlay {
        source: "freesurfer without freesurfer_measures".to_string(),
        content: overlay,
    }];
    let ingestion = Ingestion::from_sources(&[
        bids_schema::bundled_ingestion_source("base").expect("bundled base ingestion"),
        bids_schema::bundled_ingestion_source("freesurfer").expect("bundled freesurfer ingestion"),
    ])?;
    let term_maps = vec![bundled_term_map("freesurfer").expect("bundled freesurfer term map")];
    let schema = Schema::load_full(None, &overlays, ingestion, &term_maps)?;

    let db = BidsDb::new(":memory:")?;
    db.create_tables(&schema)?;
    let fs = Box::new(LocalFileSystem::new(dir.path().to_path_buf()));
    let mut parser = BidsParser::new(fs, None, schema, None, true, true).with_term_maps(term_maps);
    let txn = db.conn.unchecked_transaction()?;
    parser.parse(&db).await?;
    txn.commit()?;

    let declared: i64 = db.conn.query_row(
        "SELECT count(*) FROM information_schema.tables WHERE table_name = 'freesurfer_measures'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        declared, 0,
        "the overlay must not declare freesurfer_measures, or nothing here fails"
    );
    assert_eq!(count(&db, "freesurfer_aseg")?, 2);
    let status: String = db.conn.query_row(
        "SELECT status FROM file_registry WHERE file_path = 'sub-01/stats/aseg.stats'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(status, "ingested");
    Ok(())
}
