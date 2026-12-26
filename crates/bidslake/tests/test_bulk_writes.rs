//! How rows get into their tables in bulk.
//!
//! Most are appended. DuckDB's Appender takes no row whose primary key the table already has, so
//! what an earlier run wrote has to be cleared first. The rows of `file_registry` can't be cleared,
//! because other tables reference them, and are replaced instead
//! (`BidsDb::replace_registry_rows`). These tests pin what each of the two does with a key that is
//! there already, and what a failure says.

mod common;

use bids_schema::term_map::bundled_term_map;
use bidslake::db::{BidsDb, FileAssociation};
use bidslake::schema::{Ingestion, Schema};
use common::{assert_same_contents, ingest_with_adapters_and_ingestion_into, texts, write};
use serde_json::{Value, json};
use uuid::Uuid;

const A: Uuid = Uuid::from_u128(0xa);
const B: Uuid = Uuid::from_u128(0xb);

/// The registry row of a file.
fn file(id: Uuid, size: i64) -> Value {
    json!({
        "file_id": id.to_string(),
        "dataset_id": "ds",
        "root_uri": "file:///tmp/ds",
        "file_path": format!("sub-01/func/sub-01_task-{}_bold.nii.gz", id.simple()),
        "size_bytes": size,
    })
}

/// A catalog whose registry holds `A` and `B`.
fn catalog() -> anyhow::Result<(BidsDb, Schema)> {
    let db = BidsDb::new(":memory:")?;
    let schema = Schema::load(None)?;
    db.create_tables(&schema)?;
    db.append_rows(&schema, "file_registry", &[file(A, 1), file(B, 1)])?;
    Ok((db, schema))
}

fn sidecar(id: Uuid, metadata: Value) -> Value {
    let mut row = metadata;
    row["file_id"] = json!(id.to_string());
    row
}

/// Every `sidecars` row, by two of its columns.
fn sidecars(db: &BidsDb) -> anyhow::Result<Vec<String>> {
    texts(
        db,
        "SELECT concat_ws(' ', right(file_id::VARCHAR, 1), RepetitionTime, TaskName) \
         FROM sidecars ORDER BY file_id",
    )
}

/// What the writes of a re-index rest on: in one transaction, rows are deleted and others with the
/// same keys appended. The new row is what the file says now. It keeps nothing of the old one, and
/// other files keep theirs.
#[test]
fn a_cleared_file_can_be_written_again_in_the_same_transaction() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    let link = |source, target| FileAssociation {
        source_file_id: source,
        target_file_id: target,
        target_file_path: "events.tsv".to_string(),
        assoc_type: "events".to_string(),
    };
    db.append_rows(
        &schema,
        "sidecars",
        &[
            sidecar(A, json!({"RepetitionTime": 2.0, "TaskName": "rest"})),
            sidecar(B, json!({"RepetitionTime": 3.0, "TaskName": "nback"})),
        ],
    )?;
    db.append_file_associations(&[link(A, None), link(B, None)])?;
    db.append_bvals(&[(A, &[0.0, 1000.0, 2000.0]), (B, &[0.0])])?;
    db.append_bvecs(&[(A, &[1.0, 1.0], &[0.0, 0.0], &[0.0, 0.0])])?;

    let txn = db.conn.unchecked_transaction()?;
    db.clear_files(&schema, [A])?;
    db.append_rows(
        &schema,
        "sidecars",
        &[sidecar(A, json!({"RepetitionTime": 1.5}))],
    )?;
    db.append_file_associations(&[link(A, Some(B))])?;
    db.append_bvals(&[(A, &[5.0])])?;
    db.append_bvecs(&[(A, &[0.0], &[1.0], &[0.0])])?;
    txn.commit()?;

    assert_eq!(sidecars(&db)?, ["a 1.5", "b 3.0 nback"]);
    let links = "SELECT concat_ws(' ', right(source_file_id::VARCHAR, 1), \
                                  right(target_file_id::VARCHAR, 1)) \
                 FROM file_associations ORDER BY source_file_id";
    assert_eq!(texts(&db, links)?, ["a b", "b"]);
    let bvals = "SELECT concat_ws(' ', right(file_id::VARCHAR, 1), row_idx, b) \
                 FROM bvals ORDER BY ALL";
    assert_eq!(texts(&db, bvals)?, ["a 0 5.0", "b 0 0.0"]);
    let bvecs = "SELECT concat_ws(' ', row_idx, x, y, z) FROM bvecs ORDER BY ALL";
    assert_eq!(texts(&db, bvecs)?, ["0 0.0 1.0 0.0"]);
    Ok(())
}

/// A file has one row of metadata. A second one is a bug in the ingest, and must not pass for one
/// of the two.
#[test]
fn a_key_that_is_there_already_is_refused() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    let row = sidecar(A, json!({"RepetitionTime": 2.0}));

    let err = db
        .append_rows(&schema, "sidecars", &[row.clone(), row])
        .expect_err("two rows for one file");

    let msg = format!("{err:#}");
    assert!(msg.contains("sidecars"), "{msg}");
    assert!(msg.contains("duplicate key"), "{msg}");
    Ok(())
}

/// The error names the table, and rolling back the transaction, as the ingest does when it stops,
/// brings back what had been cleared.
#[test]
fn a_failed_write_loses_nothing() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    db.append_rows(
        &schema,
        "sidecars",
        &[sidecar(A, json!({"RepetitionTime": 2.0}))],
    )?;

    let txn = db.conn.unchecked_transaction()?;
    db.clear_files(&schema, [A])?;
    let unregistered = Uuid::from_u128(0xff);
    let err = db
        .append_rows(
            &schema,
            "sidecars",
            &[sidecar(unregistered, json!({"RepetitionTime": 1.5}))],
        )
        .expect_err("metadata of a file that is not registered");
    drop(txn);

    let msg = format!("{err:#}");
    assert!(msg.contains("sidecars"), "{msg}");
    assert!(msg.to_lowercase().contains("foreign key"), "{msg}");
    assert_eq!(sidecars(&db)?, ["a 2.0"]);
    Ok(())
}

/// Metadata can be large, and what the appender holds can't be moved to disk. So it is handed to
/// the table when there is much of it, and not at the end only.
#[test]
fn large_rows_do_not_pile_up_in_the_appender() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    let count = || common::count(&db, "sidecars");
    let mut rows = db.row_appender(&schema, "sidecars")?;

    rows.append(&sidecar(A, json!({"TaskName": "x".repeat(20 << 20)})))?;
    assert_eq!(count()?, 1, "large enough to be written at once");
    rows.append(&sidecar(B, json!({"TaskName": "rest"})))?;
    assert_eq!(count()?, 1);
    rows.finish()?;

    assert_eq!(count()?, 2);
    Ok(())
}

/// The registry row of a file that is indexed again is replaced as a whole, though the file's
/// metadata references it.
#[test]
fn a_registry_row_that_others_reference_can_be_replaced() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    db.append_rows(
        &schema,
        "sidecars",
        &[sidecar(A, json!({"RepetitionTime": 2.0}))],
    )?;
    let mut without_size = file(A, 0);
    without_size.as_object_mut().unwrap().remove("size_bytes");

    db.replace_registry_rows(&schema, &[without_size])?;

    let sizes = "SELECT concat_ws(' ', right(file_id::VARCHAR, 1), size_bytes) \
                 FROM file_registry ORDER BY file_id";
    assert_eq!(texts(&db, sizes)?, ["a", "b 1"]);
    assert_eq!(sidecars(&db)?, ["a 2.0"]);
    Ok(())
}

/// A first index appends the rows of the registry. A second one replaces them, and hands them to
/// DuckDB in another way. What is stored has to be the same, whatever a file is called.
#[test]
fn a_replaced_row_is_what_an_appended_one_is() -> anyhow::Result<()> {
    let names = [
        r#"it's "quoted""#,
        r"back\slash and \u0041",
        "line\nbreak and\ttab",
        "Größe 研究 🧠",
        "\u{1}",
        "null",
        "$.name",
    ];
    let row = |(id, name): (u128, &&str)| {
        let mut row = file(Uuid::from_u128(id), i64::MAX);
        row["file_path"] = json!(name);
        row["mtime_ns"] = json!(-1);
        row["status"] = json!("ingested");
        row["projected"] = json!({"suffix": name, "entities": {"desc": name}});
        row
    };
    let files: Vec<Value> = (1..).zip(&names).map(row).collect();
    // Only an adapter that labels files gives the registry its column `projected`.
    let labels = [bundled_term_map("freesurfer").unwrap()];
    let schema = Schema::load_full(None, &[], Ingestion::base(), &labels)?;
    let (appended, replaced) = (BidsDb::new(":memory:")?, BidsDb::new(":memory:")?);
    appended.create_tables(&schema)?;
    replaced.create_tables(&schema)?;
    appended.append_rows(&schema, "file_registry", &files)?;
    let old: Vec<Value> = (1..=names.len() as u128)
        .map(|id| file(Uuid::from_u128(id), 1))
        .collect();
    replaced.append_rows(&schema, "file_registry", &old)?;

    replaced.replace_registry_rows(&schema, &files)?;

    let paths = "SELECT file_path FROM file_registry ORDER BY file_id";
    assert_eq!(texts(&replaced, paths)?, names);
    assert_same_contents(&appended, &replaced)
}

/// Unlike an append, a replacement says nothing of two rows with one key. It keeps the first. Its
/// caller has to see to it that there are none, and this test is here to fail if DuckDB ever
/// starts to refuse them, or to let both through.
#[test]
fn of_two_rows_for_one_file_the_first_is_kept_silently() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;

    db.replace_registry_rows(&schema, &[file(A, 10), file(A, 20)])?;

    let sizes = "SELECT size_bytes::VARCHAR FROM file_registry ORDER BY file_id";
    assert_eq!(texts(&db, sizes)?, ["10", "1"]);
    Ok(())
}

/// A re-index replaces the row of every file in one transaction. DuckDB keeps the rows of a
/// temporary table until its end, even if the table is dropped. If the new rows went through one,
/// that would be a copy of the whole registry.
#[test]
fn replaced_rows_leave_no_copy_in_memory() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    // More than are handed to DuckDB at a time.
    let files: Vec<Value> = (0..5_001).map(|i| file(Uuid::from_u128(i), 1)).collect();
    let memory = || -> anyhow::Result<i64> {
        let sql = "SELECT sum(memory_usage_bytes)::BIGINT FROM duckdb_memory()";
        Ok(db.conn.query_row(sql, [], |r| r.get(0))?)
    };
    let txn = db.conn.unchecked_transaction()?;
    db.replace_registry_rows(&schema, &files)?;
    let once = memory()?;

    for _ in 0..10 {
        db.replace_registry_rows(&schema, &files)?;
    }

    let each = (memory()? - once) / (10 * files.len() as i64);
    assert!(each < 50, "{each} bytes for each row");
    txn.commit()?;
    assert_eq!(common::count(&db, "file_registry")?, 5_001);
    Ok(())
}

#[test]
fn nothing_to_write_is_no_error_and_leaves_nothing_behind() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    let tables = "SELECT table_name FROM duckdb_tables() ORDER BY ALL";
    let before = texts(&db, tables)?;

    db.append_rows(&schema, "sidecars", &[])?;
    db.append_file_associations(&[])?;
    db.append_bvals(&[])?;
    db.append_bvecs(&[])?;
    db.replace_registry_rows(&schema, &[])?;
    assert_eq!(texts(&db, tables)?, before);

    db.replace_registry_rows(&schema, &[file(A, 2)])?;
    assert_eq!(texts(&db, tables)?, before, "no temporary table stays");
    Ok(())
}

/// The columns of `sidecars` depend on the adapters of the run that made the table. MRIQC's adds
/// its image quality metrics. A dataset that is indexed into the same catalog without the adapter
/// leaves them NULL.
#[tokio::test]
async fn a_table_can_have_columns_that_this_run_does_not_know() -> anyhow::Result<()> {
    let db = BidsDb::new(":memory:")?;
    for (dataset, adapters) in [("quality", &["mriqc"][..]), ("raw", &[])] {
        let dir = tempfile::tempdir()?;
        let image = "sub-01/anat/sub-01_T1w";
        write(dir.path(), &format!("{image}.nii.gz"), b"");
        write(
            dir.path(),
            &format!("{image}.json"),
            br#"{"FlipAngle": 9, "cjv": 0.5}"#,
        );
        ingest_with_adapters_and_ingestion_into(&db, dir.path(), adapters, Some(dataset), &[])
            .await?;
    }

    let metadata = "SELECT concat_ws(' ', dataset_id, FlipAngle, cjv) \
                    FROM sidecars JOIN file_registry USING (file_id) ORDER BY dataset_id";
    assert_eq!(texts(&db, metadata)?, ["quality 9.0 0.5", "raw 9.0"]);
    Ok(())
}
