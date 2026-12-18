//! `Upsert::DeleteThenInsert`, the strategy `sidecars` is written with: what it replaces, what
//! it leaves alone, and the two places where its SQL had to be chosen with care.
//!
//! Choosing between it and `Upsert::InsertOrReplace` is meant to be a question of cost alone,
//! so every result asserted here is one the other strategy also gives.
//! `tests/test_staged_upsert_duplicates.rs` pins that strategy's side.

use bidslake::db::{BidsDb, Upsert};
use bidslake::schema::Schema;
use serde_json::{Value, json};

const A: &str = "00000000-0000-0000-0000-00000000000a";
const B: &str = "00000000-0000-0000-0000-00000000000b";

/// A catalog whose registry holds `A` and `B`, so `sidecars` rows for them satisfy the
/// foreign key.
fn catalog() -> anyhow::Result<(BidsDb, Schema)> {
    let db = BidsDb::new(":memory:")?;
    let schema = Schema::load(None)?;
    db.create_tables(&schema)?;
    let registry: Vec<Value> = [(A, "sub-01"), (B, "sub-02")]
        .into_iter()
        .map(|(id, sub)| {
            json!({
                "file_id": id,
                "dataset_id": "ds",
                "root_uri": "file:///tmp/ds",
                "file_path": format!("{sub}/func/{sub}_task-rest_bold.nii.gz"),
            })
        })
        .collect();
    db.upsert_rows(&schema, "file_registry", Upsert::InsertOrReplace, &registry)?;
    Ok((db, schema))
}

fn write_sidecars(db: &BidsDb, schema: &Schema, rows: &[Value]) -> anyhow::Result<()> {
    db.upsert_rows(schema, "sidecars", Upsert::DeleteThenInsert, rows)
}

/// `(file_id, RepetitionTime, TaskName)`: one key column and two metadata columns, enough to
/// tell a replaced row from a merged one.
type Row = (String, Option<f64>, Option<String>);

fn row(id: &str, repetition_time: f64, task: Option<&str>) -> Row {
    (
        id.to_string(),
        Some(repetition_time),
        task.map(str::to_string),
    )
}

/// Every `sidecars` row, in key order.
fn sidecars(db: &BidsDb) -> anyhow::Result<Vec<Row>> {
    let mut stmt = db.conn.prepare(
        "SELECT file_id::VARCHAR, RepetitionTime, TaskName FROM sidecars ORDER BY file_id",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<duckdb::Result<Vec<Row>>>()?;
    Ok(rows)
}

/// The point of an upsert: a row already present is replaced, and replaced **whole**. A key
/// the new sidecar no longer carries reads NULL, rather than keeping its old value as a merge
/// would.
#[test]
fn a_staged_row_replaces_the_whole_existing_row() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    write_sidecars(
        &db,
        &schema,
        &[json!({"file_id": A, "RepetitionTime": 2.0, "TaskName": "rest"})],
    )?;

    // A re-index after the sidecar was edited: a new `RepetitionTime`, and no `TaskName`.
    write_sidecars(
        &db,
        &schema,
        &[json!({"file_id": A, "RepetitionTime": 1.5})],
    )?;

    assert_eq!(sidecars(&db)?, [row(A, 1.5, None)]);
    Ok(())
}

/// The `DELETE` reaches only the staged keys, so re-indexing one file's metadata leaves
/// another file's row as it was.
#[test]
fn rows_under_other_keys_are_left_alone() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    write_sidecars(
        &db,
        &schema,
        &[
            json!({"file_id": A, "RepetitionTime": 2.0, "TaskName": "rest"}),
            json!({"file_id": B, "RepetitionTime": 3.0, "TaskName": "nback"}),
        ],
    )?;

    write_sidecars(
        &db,
        &schema,
        &[json!({"file_id": A, "RepetitionTime": 1.5, "TaskName": "rest"})],
    )?;

    assert_eq!(
        sidecars(&db)?,
        [row(A, 1.5, Some("rest")), row(B, 3.0, Some("nback"))]
    );
    Ok(())
}

/// Two staged rows sharing a key keep the first, as `INSERT OR REPLACE` does. Here that is a
/// deliberate `min(rowid)`. Without it the plain `INSERT` would fail on the duplicate key, and
/// the two strategies would disagree on the same batch.
#[test]
fn a_duplicate_within_one_batch_keeps_the_first() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    write_sidecars(
        &db,
        &schema,
        &[
            json!({"file_id": A, "RepetitionTime": 2.0}),
            json!({"file_id": A, "RepetitionTime": 9.0}),
        ],
    )?;

    assert_eq!(sidecars(&db)?, [row(A, 2.0, None)]);
    Ok(())
}

/// The case that rules out `DELETE … USING`: a batch with a duplicate key replacing rows that
/// the same transaction wrote. A join emits a row once for each staged row that matches it, so
/// the duplicate makes the `DELETE` count `A` twice. On DuckDB 1.5.5 that fails when `A` is a
/// row this transaction wrote ("Failed to delete all rows from index").
///
/// Callers dedup and the ingest writes `sidecars` once per run, so neither half happens today.
/// This test keeps the keep-first behaviour above from depending on that.
#[test]
fn a_duplicate_keeps_the_first_over_rows_written_earlier_in_the_transaction() -> anyhow::Result<()>
{
    let (db, schema) = catalog()?;
    // A committed row, as a previous run would leave it.
    write_sidecars(
        &db,
        &schema,
        &[json!({"file_id": A, "RepetitionTime": 2.0})],
    )?;

    let txn = db.conn.unchecked_transaction()?;
    for repetition_time in [1.5, 1.0] {
        write_sidecars(
            &db,
            &schema,
            &[
                json!({"file_id": A, "RepetitionTime": repetition_time}),
                json!({"file_id": A, "RepetitionTime": 9.0}),
                json!({"file_id": B, "RepetitionTime": repetition_time}),
            ],
        )?;
    }
    txn.commit()?;

    assert_eq!(sidecars(&db)?, [row(A, 1.0, None), row(B, 1.0, None)]);
    Ok(())
}

/// The `DELETE` and the `INSERT` are two statements, so a failed `INSERT` leaves the `DELETE`
/// in place until something rolls it back. Inside a transaction, the rollback does. Here the
/// batch names a file the registry lacks, so the `INSERT` fails on the foreign key after the
/// `DELETE` has removed `A`. The error has to name the table, and the rollback that the
/// ingest's `?` triggers by dropping its transaction has to bring `A` back.
#[test]
fn a_failed_insert_inside_a_transaction_loses_nothing() -> anyhow::Result<()> {
    let (db, schema) = catalog()?;
    write_sidecars(
        &db,
        &schema,
        &[json!({"file_id": A, "RepetitionTime": 2.0})],
    )?;

    let txn = db.conn.unchecked_transaction()?;
    let unregistered = "00000000-0000-0000-0000-0000000000ff";
    let err = write_sidecars(
        &db,
        &schema,
        &[
            json!({"file_id": A, "RepetitionTime": 1.5}),
            json!({"file_id": unregistered, "RepetitionTime": 1.5}),
        ],
    )
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("moving staged rows into sidecars"), "{msg}");
    assert!(msg.to_lowercase().contains("foreign key"), "{msg}");
    drop(txn);

    assert_eq!(sidecars(&db)?, [row(A, 2.0, None)]);
    Ok(())
}
