#![allow(missing_docs)] // `criterion_main!` generates an undocumented `main`.

//! Semi-structured columns: what storing `other_data` and the object- and array-typed metadata
//! as `VARIANT` costs and saves, against the `JSON` and `TEXT` they replaced (issue #35).
//!
//! Three generated shapes, each one a case that one storage choice wins or loses:
//!
//! - `arrays_long`: sidecars shaped like A2CPS's (about 3.5 MB and 58 keys each), where three
//!   custom keys hold 60,000 numbers of full double precision.
//! - `arrays_short`: the same keys holding short numbers (`17.25`, `3.5`). As text these are
//!   denser than the 8 bytes a `VARIANT` stores per value.
//! - `events_wide`: 40,000 `events` rows with twelve undeclared columns, enough rows in one
//!   row group for DuckDB to shred `other_data` into typed sub-columns at checkpoint. A
//!   sidecars table never has that many rows, so only this shape shows shredding.
//!
//! For each shape it prints the catalog's size once, before timing anything: the file after a
//! checkpoint, and the storage blocks each semi-structured column occupies. It then times the
//! ingest (into a file, checkpoint included) and a few reads of the stored values.
//!
//! The reads are spelled for whichever type the catalog stores, so this same file benchmarks
//! a catalog from before `VARIANT`: copy it into a checkout of the older tree, run both in one
//! sitting, and compare the absolute times (or with `--save-baseline` / `--baseline`).
//!
//! Run with `cargo bench -p bidslake --bench semi_structured`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use bidslake::{bids::BidsParser, db::BidsDb, fs::LocalFileSystem, schema::Schema};
use criterion::{Criterion, SamplingMode, criterion_group, criterion_main};
use serde_json::{Map, Value, json};

/// Sidecars in each array shape. Four runs per subject.
const SIDECARS: usize = 24;
/// Numbers in each of the three big custom arrays of a sidecar.
const SERIES_LEN: usize = 60_000;
/// Events files, and rows in each: 40,000 rows, above the 30,000 that DuckDB needs in a row
/// group before it shreds a `VARIANT` (`variant_minimum_shredding_size`).
const EVENTS_FILES: usize = 100;
const EVENTS_ROWS: usize = 400;

/// A deterministic stream of numbers in `[0, 1)`, so every tree holds the same bytes.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
    std::fs::write(path, content).expect("write");
}

fn write_description(root: &Path) {
    write(
        root,
        "dataset_description.json",
        r#"{"Name": "semi-structured", "BIDSVersion": "1.10.0"}"#,
    );
}

/// Sidecars with ~15 declared scalar fields, 40 custom scalars, a declared `SliceTiming`, and
/// three custom arrays of [`SERIES_LEN`] numbers. `long` picks full-precision numbers over
/// short ones.
fn write_array_tree(root: &Path, long: bool) {
    write_description(root);
    let mut rng = Lcg(42);
    for i in 0..SIDECARS {
        let sub = format!("sub-{:02}", i / 4 + 1);
        let stem = format!("{sub}/func/{sub}_task-rest_run-{}_bold", i % 4 + 1);
        write(root, &format!("{stem}.nii.gz"), "nii");
        let mut sidecar = Map::new();
        for (key, value) in [
            ("RepetitionTime", json!(0.8)),
            ("EchoTime", json!(0.037)),
            ("FlipAngle", json!(52)),
            ("TaskName", json!("rest")),
            ("Manufacturer", json!("Siemens")),
            ("ManufacturersModelName", json!("Prisma")),
            ("MagneticFieldStrength", json!(3)),
            ("PhaseEncodingDirection", json!("j-")),
            ("EffectiveEchoSpacing", json!(0.00058)),
            ("TotalReadoutTime", json!(0.0516)),
            ("SliceThickness", json!(2.4)),
            ("MultibandAccelerationFactor", json!(8)),
            ("InstitutionName", json!("Site")),
            ("SoftwareVersions", json!("syngo MR XA30")),
            ("ParallelReductionFactorInPlane", json!(2)),
        ] {
            sidecar.insert(key.to_string(), value);
        }
        for k in 0..40 {
            sidecar.insert(
                format!("CustomScalar{k:02}"),
                json!(format!("value-{}", (k * 7 + i) % 13)),
            );
        }
        let slices: Vec<f64> = (0..60).map(|s| f64::from(s) * 0.0125).collect();
        sidecar.insert("SliceTiming".to_string(), json!(slices));
        for s in 0..3 {
            let series: Vec<f64> = (0..SERIES_LEN)
                .map(|_| {
                    let x = rng.next();
                    if long {
                        x * 100.0
                    } else {
                        (x * 1000.0).round() / 4.0
                    }
                })
                .collect();
            sidecar.insert(format!("CustomSeries{s}"), json!(series));
        }
        let text = serde_json::to_string(&Value::Object(sidecar)).expect("serialize");
        write(root, &format!("{stem}.json"), &text);
    }
}

/// `events.tsv` files with the declared `onset`, `duration` and `trial_type`, and twelve
/// columns no schema declares, which land in `other_data`.
fn write_events_tree(root: &Path) {
    write_description(root);
    let mut rng = Lcg(7);
    let undeclared = [
        "cond", "block", "rt_z", "stim_id", "side", "accuracy", "x0", "x1", "x2", "x3", "x4", "x5",
    ];
    for i in 0..EVENTS_FILES {
        let sub = format!("sub-{:03}", i / 2 + 1);
        let stem = format!("{sub}/func/{sub}_task-gamble_run-{}", i % 2 + 1);
        write(root, &format!("{stem}_bold.nii.gz"), "nii");
        let mut tsv = format!("onset\tduration\ttrial_type\t{}\n", undeclared.join("\t"));
        for r in 0..EVENTS_ROWS {
            let x = rng.next();
            tsv.push_str(&format!(
                "{:.2}\t1.5\t{}\t{}\t{}\t{:.4}\tstim{:03}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{}\t{}\t{}\n",
                r as f64 * 2.0,
                ["gain", "loss"][r % 2],
                ["easy", "hard", "neutral"][r % 3],
                r / 50,
                (x - 0.5) * 4.0,
                (r * 7) % 120,
                ["left", "right"][(r / 3) % 2],
                u8::from(x > 0.2),
                x,
                x * 2.0,
                x * 3.0,
                r % 5,
                r % 11,
                (r * 13) % 17,
            ));
        }
        write(root, &format!("{stem}_events.tsv"), &tsv);
    }
}

/// Ingest `tree` into a database file at `db_path` as `bidslake index` does, closing with a
/// checkpoint so the stored layout (shredded or not) is the one measured.
fn ingest(tree: &Path, db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    let _ = std::fs::remove_file(db_path.with_extension("duckdb.wal"));
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(async {
        let db = BidsDb::new(db_path.to_str().expect("utf-8 path")).expect("open db");
        let schema = Schema::load(None).expect("load schema");
        db.create_tables(&schema).expect("create tables");
        let fs = Box::new(LocalFileSystem::new(tree.to_path_buf()));
        let mut parser = BidsParser::new(fs, None, schema, None, true, true);
        let txn = db.conn.unchecked_transaction().expect("begin");
        parser.parse(&db).await.expect("parse");
        txn.commit().expect("commit");
        db.conn.execute_batch("CHECKPOINT").expect("checkpoint");
    });
}

/// The type `db` stores `table.column` as.
fn stored_type(db: &BidsDb, table: &str, column: &str) -> String {
    db.conn
        .query_row(
            "SELECT data_type FROM duckdb_columns() WHERE table_name = ? AND column_name = ?",
            [table, column],
            |r| r.get(0),
        )
        .expect("column type")
}

/// Print the catalog's size: the file, the blocks in use, and per semi-structured column
/// the distinct storage blocks its segments sit in (overflow blocks included).
fn report_size(shape: &str, db_path: &Path, columns: &[(&str, &str)]) {
    let db = BidsDb::new(db_path.to_str().expect("utf-8 path")).expect("open db");
    let used: i64 = db
        .conn
        .query_row(
            "SELECT used_blocks * block_size FROM pragma_database_size()",
            [],
            |r| r.get(0),
        )
        .expect("database size");
    let file = std::fs::metadata(db_path).expect("db file").len();
    eprintln!("[{shape}] file {file} B, used blocks {used} B");
    for (table, column) in columns {
        let blocks: i64 = db
            .conn
            .query_row(
                &format!(
                    "SELECT count(DISTINCT b) FROM ( \
                       SELECT unnest(list_prepend(block_id, coalesce(additional_block_ids, []))) AS b \
                       FROM pragma_storage_info('{table}') \
                       WHERE column_name = '{column}' AND block_id >= 0)"
                ),
                [],
                |r| r.get(0),
            )
            .expect("storage info");
        let ty = stored_type(&db, table, column);
        eprintln!("[{shape}]   {table}.{column} ({ty}): {blocks} blocks");
    }
}

/// One read, spelled for each type the column can be stored as.
struct Read {
    name: &'static str,
    /// For a `JSON` or `TEXT` column.
    text: &'static str,
    /// For a `VARIANT` column.
    variant: &'static str,
}

const SIDECAR_READS: &[Read] = &[
    Read {
        name: "scalar_key",
        text: "SELECT count(DISTINCT json_extract_string(other_data, '$.CustomScalar07')) FROM sidecars",
        variant: "SELECT count(DISTINCT variant_extract_string(other_data, 'CustomScalar07')) FROM sidecars",
    },
    Read {
        name: "array_element",
        text: "SELECT sum(json_extract(other_data, '$.CustomSeries0[1000]')::DOUBLE) FROM sidecars",
        variant: "SELECT sum(variant_extract(variant_extract(other_data, 'CustomSeries0'), 1001)::DOUBLE) FROM sidecars",
    },
    Read {
        name: "slice_timing_element",
        text: r#"SELECT sum(json_extract("SliceTiming", '$[1]')::DOUBLE) FROM sidecars"#,
        variant: r#"SELECT sum(variant_extract("SliceTiming", 2)::DOUBLE) FROM sidecars"#,
    },
    Read {
        name: "whole_value_as_json",
        text: "SELECT sum(length(other_data)) FROM sidecars",
        variant: "SELECT sum(length(CAST(other_data AS JSON))) FROM sidecars",
    },
];

const EVENTS_READS: &[Read] = &[
    Read {
        name: "string_key",
        text: "SELECT count(DISTINCT json_extract_string(other_data, '$.cond')) FROM events",
        variant: "SELECT count(DISTINCT variant_extract_string(other_data, 'cond')) FROM events",
    },
    Read {
        name: "numeric_key",
        text: "SELECT avg(TRY_CAST(json_extract_string(other_data, '$.rt_z') AS DOUBLE)) FROM events",
        variant: "SELECT avg(TRY_CAST(variant_extract_string(other_data, 'rt_z') AS DOUBLE)) FROM events",
    },
    Read {
        name: "whole_value_as_json",
        text: "SELECT sum(length(other_data)) FROM events",
        variant: "SELECT sum(length(CAST(other_data AS JSON))) FROM events",
    },
];

/// Generate one shape, report its size, then time its ingest and `reads`.
fn bench_shape(
    c: &mut Criterion,
    shape: &str,
    write_tree: impl Fn(&Path),
    columns: &[(&str, &str)],
    reads: &[Read],
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let tree = dir.path().join("tree");
    write_tree(&tree);
    let db_path: PathBuf = dir.path().join("catalog.duckdb");
    ingest(&tree, &db_path);
    report_size(shape, &db_path, columns);

    let mut group = c.benchmark_group(shape);
    group.sample_size(10);
    group.sampling_mode(SamplingMode::Flat);
    group.measurement_time(Duration::from_secs(20));
    let scratch = dir.path().join("timed.duckdb");
    group.bench_function("ingest", |b| b.iter(|| ingest(&tree, &scratch)));

    let db = BidsDb::new(db_path.to_str().expect("utf-8 path")).expect("open db");
    let (table, column) = columns[0];
    let variant = stored_type(&db, table, column) == "VARIANT";
    for read in reads {
        let sql = if variant { read.variant } else { read.text };
        let mut stmt = db.conn.prepare(sql).expect("prepare read");
        group.bench_function(read.name, |b| {
            b.iter(|| {
                stmt.query_row([], |r| r.get::<_, Option<f64>>(0))
                    .expect("read")
            })
        });
    }
    group.finish();
}

fn bench_semi_structured(c: &mut Criterion) {
    let sidecar_columns: &[(&str, &str)] =
        &[("sidecars", "other_data"), ("sidecars", "SliceTiming")];
    bench_shape(
        c,
        "arrays_long",
        |root| write_array_tree(root, true),
        sidecar_columns,
        SIDECAR_READS,
    );
    bench_shape(
        c,
        "arrays_short",
        |root| write_array_tree(root, false),
        sidecar_columns,
        SIDECAR_READS,
    );
    bench_shape(
        c,
        "events_wide",
        write_events_tree,
        &[("events", "other_data")],
        EVENTS_READS,
    );
}

criterion_group!(benches, bench_semi_structured);
criterion_main!(benches);
