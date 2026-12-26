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
use rstest::rstest;
use std::path::{Path, PathBuf};

const BUCKET: &str = "openneuro.org";

/// Ingest an OpenNeuro dataset straight from S3 into an in-memory DuckDB, wiring
/// httpfs onto both the write and preflight connections exactly as `main` does.
async fn ingest_s3(dataset: &str) -> anyhow::Result<BidsDb> {
    let db = BidsDb::new(":memory:")?;
    ingest_s3_into(&db, dataset, true, None).await?;
    Ok(db)
}

/// `stat_files` is false for `--no-stat`. `part_files` is the size of the parts that the dataset is
/// indexed in, if not the default.
async fn ingest_s3_into(
    db: &BidsDb,
    dataset: &str,
    stat_files: bool,
    part_files: Option<usize>,
) -> anyhow::Result<()> {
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
        stat_files,
    );
    if let Some(files) = part_files {
        parser = parser.with_part_files(files);
    }

    let txn = db.conn.unchecked_transaction()?;
    parser.parse(db).await?;
    txn.commit()?;
    Ok(())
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

/// The low-level S3 methods: `walk` lists dataset-relative keys, `stat_many` tells their sizes,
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

    let stats = fs.stat_many(&files).await?;
    assert!(
        stats.iter().all(|s| s.is_some_and(|s| s.mtime_ns > 0)),
        "every listed key must have a size and mtime"
    );

    let desc = fs
        .read_to_string(Path::new("dataset_description.json"))
        .await?;
    let json: serde_json::Value = serde_json::from_str(&desc)?;
    assert!(json.get("Name").is_some(), "dataset_description has a Name");
    Ok(())
}

/// A prefix without a file is most likely mistyped.
#[tokio::test]
#[ignore = "network: hits s3://openneuro.org"]
async fn a_prefix_without_files_is_an_error() -> anyhow::Result<()> {
    let (_db, fs) = open(BUCKET, "ds000001-mistyped").await?;
    let err = fs.walk(&[], true).await.expect_err("nothing to index");
    assert!(format!("{err:#}").contains("no files under"), "{err:#}");
    Ok(())
}

/// The sizes of ds000117 (some 2,000 files) come from several listings. They are those that one
/// listing of everything reports, in the order of the paths that were asked for. A path that S3
/// doesn't have gets none.
#[tokio::test]
#[ignore = "network: hits s3://openneuro.org"]
async fn sizes_are_the_same_in_several_listings() -> anyhow::Result<()> {
    let (db, fs) = open(BUCKET, "ds000117").await?;
    let mut files = fs.walk(&[], true).await?;
    files.reverse();
    files.insert(7, PathBuf::from("sub-01/no-such-file.json"));
    files.insert(8, PathBuf::from("no-such-file.json"));

    let stats = fs.stat_many(&files).await?;

    let root = fs.root();
    db.conn.execute_batch(&format!(
        "CREATE SECRET listing (TYPE S3, PROVIDER config, KEY_ID '', SECRET '', \
         REGION 'us-east-1', URL_STYLE 'path', URL_COMPATIBILITY_MODE false, SCOPE '{root}**'); \
         SET s3_allow_recursive_globbing = false;"
    ))?;
    let listed: std::collections::HashMap<String, (u64, i64)> = db
        .conn
        .prepare(&format!(
            "SELECT filename, size, epoch_ns(last_modified) FROM read_blob('{root}**')"
        ))?
        .query_map([], |r| {
            let url: String = r.get(0)?;
            Ok((url[root.len()..].to_string(), (r.get(1)?, r.get(2)?)))
        })?
        .collect::<Result<_, _>>()?;
    assert!(listed.len() > 1000, "more than S3 lists with one request");
    assert_eq!(files.len(), listed.len() + 2);
    for (file, stat) in files.iter().zip(&stats) {
        let stat = stat.map(|s| (s.size_bytes, s.mtime_ns));
        let expected = listed.get(file.to_str().unwrap()).copied();
        assert_eq!(stat, expected, "{}", file.display());
    }
    Ok(())
}

/// `read_head` returns exactly the leading bytes a ranged GET did, and the whole object
/// when it is shorter than the limit, whether the file's size is known already or not.
#[tokio::test]
#[ignore = "network: hits s3://openneuro.org"]
async fn read_head_is_the_leading_bytes() -> anyhow::Result<()> {
    let (_db, fs) = open(BUCKET, "ds000001").await?;
    let path = Path::new("participants.tsv");
    let whole = fs.read_to_string(path).await?;
    let stat = fs.stat_many(&[path.to_path_buf()]).await?[0];
    assert!(stat.is_some());
    for stat in [stat, None] {
        assert_eq!(fs.read_head(path, 10, stat).await?, whole[..10]);
        assert_eq!(fs.read_head(path, 64 * 1024, stat).await?, whole);
    }
    Ok(())
}

/// An ingest asks for each object that it reads once, and for all of it. The header of a TSV and its
/// rows are two reads. Between the parts of a dataset the fetched objects are forgotten, so for
/// `participants.tsv`, whose rows are read after the last part, the header has to wait as well.
///
/// That takes the sizes, so a run that is not to record them (`--no-stat`) asks for them too.
#[rstest]
#[case::with_sizes(true)]
#[case::no_stat(false)]
#[tokio::test]
#[ignore = "network: hits s3://openneuro.org"]
async fn each_object_takes_one_request(#[case] stat_files: bool) -> anyhow::Result<()> {
    let db = BidsDb::new(":memory:")?;
    db.conn
        .execute_batch("CALL enable_logging('HTTP', storage = 'memory')")?;
    ingest_s3_into(&db, "ds000001", stat_files, Some(20)).await?;

    let requests: Vec<(String, String)> = db
        .conn
        .prepare(
            "SELECT request.url, string_agg(request.type, ' ') FROM duckdb_logs_parsed('HTTP') \
             WHERE contains(request.url, 'ds000001/') GROUP BY ALL ORDER BY ALL",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let tsv = |(url, _): &&(String, String)| url.ends_with(".tsv");
    assert!(requests.iter().filter(tsv).count() > 40, "{requests:?}");
    for (url, requests) in &requests {
        assert_eq!(requests, "GET", "{url}");
    }

    let recorded: (i64, i64) = db.conn.query_row(
        "SELECT count(size_bytes), count(mtime_ns) FROM file_registry",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let expected = if stat_files {
        count(&db, "file_registry")
    } else {
        0
    };
    assert_eq!(recorded, (expected, expected));
    Ok(())
}

/// A key is read as the object it names, never as a glob pattern. ds000001's root holds
/// two `.json` files, which `*.json` would match if it were expanded.
#[tokio::test]
#[ignore = "network: hits s3://openneuro.org"]
async fn keys_are_read_literally() -> anyhow::Result<()> {
    let (_db, fs) = open(BUCKET, "ds000001").await?;
    for pattern in ["*.json", "[dt]*.json", "?articipants.tsv"] {
        for read in [
            fs.read_to_string(Path::new(pattern)),
            fs.read_head(Path::new(pattern), 10, None),
        ] {
            assert!(
                read.await.is_err(),
                "{pattern} must be read as a key, and no object has that key"
            );
        }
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
