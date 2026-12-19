//! Integration tests for the S3 backend against public buckets: OpenNeuro's
//! (`s3://openneuro.org`, in us-east-1), the formalized successor to the old
//! `ingest_50_datasets.sh` script, and DANDI's (`s3://dandiarchive`, in us-east-2) for
//! region discovery.
//!
//! These hit the network and the DuckDB httpfs extension (installed on first
//! use), so they are `#[ignore]` — run explicitly:
//!   `cargo test -p bidslake --test s3_ingest -- --ignored`
//! Anonymous/unsigned access is used, so no AWS credentials are required.

use bidslake::{
    bids::BidsParser,
    db::BidsDb,
    fs::BidsFileSystem,
    s3::{self, S3FileSystem, SigningMode},
    schema::Schema,
};
use std::path::{Path, PathBuf};

const BUCKET: &str = "openneuro.org";

/// Ingest an OpenNeuro dataset straight from S3 into an in-memory DuckDB, wiring
/// httpfs onto both the write and preflight connections exactly as `main` does.
async fn ingest_s3(dataset: &str) -> anyhow::Result<BidsDb> {
    let db = BidsDb::new(":memory:")?;
    let schema = Schema::load(None).unwrap();
    db.create_tables(&schema)?;

    let fs = S3FileSystem::new(&db.conn, BUCKET, dataset, SigningMode::Anonymous).await?;
    let httpfs = fs.httpfs();
    s3::configure_httpfs(&db.conn, &httpfs)?;

    let mut parser = BidsParser::new(
        Box::new(fs),
        Some(dataset.to_string()),
        schema,
        Some(httpfs),
        true,
        true,
    );

    let txn = db.conn.unchecked_transaction()?;
    parser.parse(&db).await?;
    txn.commit()?;
    Ok(db)
}

/// An anonymous backend for `s3://bucket/prefix`, on a catalog of its own. The catalog is
/// returned too, though the backend's connections would keep its instance alive anyway.
async fn open(bucket: &str, prefix: &str) -> anyhow::Result<(BidsDb, S3FileSystem)> {
    let db = BidsDb::new(":memory:")?;
    let fs = S3FileSystem::new(&db.conn, bucket, prefix, SigningMode::Anonymous).await?;
    Ok((db, fs))
}

fn count(db: &BidsDb, table: &str) -> i64 {
    db.conn
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap_or(-1)
}

/// The low-level S3 methods: `walk` lists dataset-relative keys and fills the stat cache,
/// and `read_to_string` returns real file contents.
#[tokio::test]
#[ignore = "network: hits s3://openneuro.org"]
async fn s3_methods_walk_and_read() -> anyhow::Result<()> {
    let (_db, fs) = open(BUCKET, "ds000001").await?;

    let files = fs.walk(&[], true).await?;
    assert!(
        files
            .iter()
            .any(|p| p.ends_with("dataset_description.json")),
        "walk must list dataset_description.json"
    );
    assert!(
        files.iter().any(|p| p.ends_with("participants.tsv")),
        "walk must list participants.tsv"
    );
    // Keys are dataset-relative (prefix stripped), not absolute.
    assert!(
        files
            .iter()
            .all(|p| !p.to_string_lossy().starts_with("ds000001/")),
        "walk keys must be dataset-relative"
    );

    // Every listed object has its size and mtime from the listing itself.
    let stats = fs.stat_many(&files).await?;
    assert!(
        stats.iter().all(|s| s.is_some_and(|s| s.mtime_ns > 0)),
        "every listed key must carry the listing's size and mtime"
    );

    let desc = fs
        .read_to_string(Path::new("dataset_description.json"))
        .await?;
    let json: serde_json::Value = serde_json::from_str(&desc)?;
    assert!(json.get("Name").is_some(), "dataset_description has a Name");
    Ok(())
}

/// `read_head` returns exactly the leading bytes a ranged GET did, and the whole object
/// when it is shorter than the limit.
#[tokio::test]
#[ignore = "network: hits s3://openneuro.org"]
async fn read_head_is_the_leading_bytes() -> anyhow::Result<()> {
    let (_db, fs) = open(BUCKET, "ds000001").await?;
    fs.walk(&[], true).await?;
    let path = Path::new("participants.tsv");
    let whole = fs.read_to_string(path).await?;
    assert_eq!(fs.read_head(path, 10).await?, whole[..10]);
    assert_eq!(fs.read_head(path, 64 * 1024).await?, whole);
    Ok(())
}

/// A key is read as the object it names, never as a glob pattern. ds000001's root holds
/// two `.json` files, which `*.json` would match if it were expanded.
#[tokio::test]
#[ignore = "network: hits s3://openneuro.org"]
async fn keys_are_read_literally() -> anyhow::Result<()> {
    let (_db, fs) = open(BUCKET, "ds000001").await?;
    fs.walk(&[], true).await?;
    for pattern in ["*.json", "[dt]*.json"] {
        assert!(
            fs.read_to_string(Path::new(pattern)).await.is_err(),
            "{pattern} must be read as a key, and no object has that key"
        );
    }
    Ok(())
}

/// The region is the bucket's own, whatever the environment guessed: one probe finds
/// DANDI's us-east-2 and OpenNeuro's us-east-1.
#[tokio::test]
#[ignore = "network: hits s3://dandiarchive and s3://openneuro.org"]
async fn region_is_the_buckets_own() -> anyhow::Result<()> {
    let (_db, dandi) = open("dandiarchive", "dandisets").await?;
    assert_eq!(dandi.region(), "us-east-2");
    let (_db, openneuro) = open(BUCKET, "ds000001").await?;
    assert_eq!(openneuro.region(), "us-east-1");
    Ok(())
}

/// A full ingest from S3 populates the tabular tables (the httpfs path), and no
/// rows are dropped: each events file's DB row count equals its raw line count.
#[tokio::test]
#[ignore = "network: hits s3://openneuro.org"]
async fn s3_full_ingest_ds000001() -> anyhow::Result<()> {
    let db = ingest_s3("ds000001").await?;

    assert_eq!(count(&db, "dataset_description"), 1);
    assert!(count(&db, "participants") > 0, "participants ingested");
    assert!(count(&db, "events") > 0, "events ingested via httpfs");

    // Every tabular file must be recorded as ingested (materialize no longer fails).
    // Scoped to the tabular extensions explicitly: a file bidslake never tried to read has a
    // NULL `status`, and `NULL <> 'ingested'` would silently exclude it rather than fail.
    // (`all_files`, not `file_registry`: `extension` is a select item of the view.)
    let skipped: i64 = db
        .conn
        .query_row(
            "SELECT count(*) FROM all_files \
             WHERE extension IN ('.tsv', '.tsv.gz') AND status IS DISTINCT FROM 'ingested' \
                                    AND status IS DISTINCT FROM 'on_disk'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(-1);
    assert_eq!(skipped, 0, "no tabular file should be skipped over S3");

    // No rows dropped: compare a sample events file's DB count to its raw S3 lines.
    let (_raw_db, fs) = open(BUCKET, "ds000001").await?;
    // The per-row tables key on `file_id`; the path lives once, on the registry.
    let sample: String = db.conn.query_row(
        "SELECT any_value(f.file_path) FROM events e JOIN all_files f USING (file_id) \
         GROUP BY e.file_id ORDER BY e.file_id LIMIT 1",
        [],
        |r| r.get(0),
    )?;
    let raw = fs.read_to_string(&PathBuf::from(&sample)).await?;
    let raw_rows = raw.lines().filter(|l| !l.is_empty()).count() as i64 - 1; // minus header
    let db_rows: i64 = db.conn.query_row(
        "SELECT count(*) FROM events JOIN all_files USING (file_id) WHERE file_path = ?",
        [&sample],
        |r| r.get(0),
    )?;
    assert_eq!(
        db_rows, raw_rows,
        "events row count must match raw for {sample}"
    );

    // Structural associations resolve over S3 too (docs/adr/0003). They used to be
    // local-only, because `resolve_structural_associations` needed the walked `FileTree` and
    // the S3 backend has none; it now builds one from the registry path set, which both
    // backends populate. Without this the `describes` views — `diffusion` above all — would
    // be empty on every S3 catalog while the payload tables looked fine.
    let (events_edges, dangling): (i64, i64) = db.conn.query_row(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE target_file_id IS NULL) \
         FROM file_associations WHERE association_type = 'events'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert!(
        events_edges > 0,
        "ds000001 ships events files beside its runs; their edges must resolve over S3"
    );
    assert_eq!(
        dangling, 0,
        "a structural target comes from the registry path set, so it cannot dangle"
    );

    // And both endpoints are registry rows, as they are locally.
    let orphans: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM file_associations a \
         LEFT JOIN file_registry f ON f.file_id = a.source_file_id \
         WHERE f.file_id IS NULL",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(orphans, 0);
    Ok(())
}
