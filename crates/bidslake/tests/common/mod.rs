//! Shared helpers for integration tests.
//!
//! Included via `mod common;` in each test file. Living under `tests/common/`
//! (a subdirectory) keeps Cargo from compiling it as its own test binary.
//!
//! Not every test binary uses every helper, so suppress the cross-binary
//! "never used" warnings that Cargo's per-binary compilation produces.
#![allow(dead_code)]

use anyhow::Result;
use bids_schema::descriptions::bundled_descriptions_source;
use bids_schema::term_map::{TermMap, bundled_term_map_source};
use bidslake::schema::{AppliedOverlay, Ingestion};
use bidslake::{bids::BidsParser, db::BidsDb, fs::LocalFileSystem, schema::Schema};
use std::path::{Path, PathBuf};

/// Ingest a BIDS dataset from `dataset_path` into a fresh in-memory DuckDB and
/// return the connection. Using `:memory:` avoids temp-file lifetime juggling
/// and keeps each test fully isolated.
///
/// The whole parse runs inside one transaction, exactly as `main.rs` does — so
/// tests exercise the production path, including its failure mode where a single
/// erroring statement poisons the transaction for the rest of the ingest.
pub async fn ingest(dataset_path: impl AsRef<Path>) -> Result<BidsDb> {
    let db = BidsDb::new(":memory:")?;
    let schema = Schema::load(None).unwrap();
    db.create_tables(&schema)?;

    let fs = Box::new(LocalFileSystem::new(dataset_path.as_ref().to_path_buf()));
    let mut parser = BidsParser::new(fs, None, schema, None, true, true);
    let txn = db.conn.unchecked_transaction()?;
    parser.parse(&db).await?;
    txn.commit()?;
    Ok(db)
}

/// Ingest into an existing catalog under an explicit `dataset_id`, as
/// `bidslake index --dataset-id` does — for tests about accumulating datasets across
/// runs, where the id and the root are asserted rather than inferred.
pub async fn ingest_into(
    db: &BidsDb,
    dataset_path: impl AsRef<Path>,
    dataset_id: &str,
) -> Result<()> {
    let schema = Schema::load(None).unwrap();
    db.create_tables(&schema)?;
    let fs = Box::new(LocalFileSystem::new(dataset_path.as_ref().to_path_buf()));
    let mut parser = BidsParser::new(fs, Some(dataset_id.to_string()), schema, None, true, true);
    let txn = db.conn.unchecked_transaction()?;
    parser.parse(db).await?;
    txn.commit()?;
    Ok(())
}

/// Ingest into an existing catalog with **no** `--dataset-id`, so the id is inferred from
/// `dataset_description.json`'s `Name` (or the directory basename). The distinction from
/// [`ingest_into`] is load-bearing for a second root: an asserted id is the user's claim
/// that this root belongs to that dataset, an inferred one is only a `Name`, which
/// pipelines reuse across every study they process (docs/adr/0005).
pub async fn ingest_inferred_into(db: &BidsDb, dataset_path: impl AsRef<Path>) -> Result<()> {
    let schema = Schema::load(None).unwrap();
    db.create_tables(&schema)?;
    let fs = Box::new(LocalFileSystem::new(dataset_path.as_ref().to_path_buf()));
    let mut parser = BidsParser::new(fs, None, schema, None, true, true);
    let txn = db.conn.unchecked_transaction()?;
    parser.parse(db).await?;
    txn.commit()?;
    Ok(())
}

/// A fresh catalog holding one dataset, ingested under an explicit `dataset_id`.
pub async fn ingest_as(dataset_path: impl AsRef<Path>, dataset_id: &str) -> Result<BidsDb> {
    let db = BidsDb::new(":memory:")?;
    ingest_into(&db, dataset_path, dataset_id).await?;
    Ok(db)
}

/// Like [`ingest`], but with a caller-provided schema — e.g. one built via
/// `Schema::load_with_overlays` so tests can exercise overlay-augmented indexing.
pub async fn ingest_with_schema(dataset_path: impl AsRef<Path>, schema: Schema) -> Result<BidsDb> {
    let db = BidsDb::new(":memory:")?;
    ingest_with_schema_into(&db, dataset_path, schema).await?;
    Ok(db)
}

/// [`ingest_with_schema`] into an *existing* catalog — for tests in which the schema changes
/// between two runs over the same dataset.
pub async fn ingest_with_schema_into(
    db: &BidsDb,
    dataset_path: impl AsRef<Path>,
    schema: Schema,
) -> Result<()> {
    db.create_tables(&schema)?;
    let fs = Box::new(LocalFileSystem::new(dataset_path.as_ref().to_path_buf()));
    let mut parser = BidsParser::new(fs, None, schema, None, true, true);
    let txn = db.conn.unchecked_transaction()?;
    parser.parse(db).await?;
    txn.commit()?;
    Ok(())
}

/// Ingest a standardized *non-BIDS* dataset with one or more bundled adapters (e.g.
/// `freesurfer`), mirroring `main::run_indexer`: each adapter contributes an overlay
/// (tables), a term map (projection), and an ingestion fragment (read/catalog policy),
/// which the schema-driven pipeline uses. Provenance is stamped.
pub async fn ingest_with_adapters(
    dataset_path: impl AsRef<Path>,
    adapter_names: &[&str],
) -> Result<BidsDb> {
    let db = BidsDb::new(":memory:")?;
    ingest_with_adapters_into(&db, dataset_path, adapter_names, None).await?;
    Ok(db)
}

/// A fresh adapter catalog holding one dataset under an explicit `dataset_id`.
pub async fn ingest_with_adapters_as(
    dataset_path: impl AsRef<Path>,
    adapter_names: &[&str],
    dataset_id: &str,
) -> Result<BidsDb> {
    let db = BidsDb::new(":memory:")?;
    ingest_with_adapters_into(&db, dataset_path, adapter_names, Some(dataset_id)).await?;
    Ok(db)
}

/// Ingest with adapters into an *existing* catalog — for tests about re-indexing, where the
/// second run must rebuild what the first wrote rather than append to it.
pub async fn ingest_with_adapters_into(
    db: &BidsDb,
    dataset_path: impl AsRef<Path>,
    adapter_names: &[&str],
    dataset_id: Option<&str>,
) -> Result<()> {
    ingest_with_adapters_and_ingestion_into(db, dataset_path, adapter_names, dataset_id, &[]).await
}

/// [`ingest_with_adapters_into`] with extra ingestion fragments merged after the adapters' own,
/// as `--ingestion` merges them — for a policy no bundled adapter sets, such as an unordered
/// `matrix` table.
pub async fn ingest_with_adapters_and_ingestion_into(
    db: &BidsDb,
    dataset_path: impl AsRef<Path>,
    adapter_names: &[&str],
    dataset_id: Option<&str>,
    extra_ingestion: &[&str],
) -> Result<()> {
    let adapters: Vec<Adapter> = adapter_names.iter().map(|n| Adapter::bundled(n)).collect();
    ingest_with_documents_into(db, dataset_path, &adapters, dataset_id, extra_ingestion).await
}

/// The documents of one adapter.
///
/// Each is optional, as it is for `--adapter` itself (`main::resolve_adapters`): a producer whose
/// files are BIDS-named needs no term map (`fmriprep`), and one that only scopes a policy needs no
/// overlay (`dcmstack`). Requiring all of them here would make the helper stricter than the CLI
/// and put a legitimate adapter combination out of test reach.
///
/// A test may write its own, to show what the pipeline does with an adapter whatever a bundled one
/// says.
#[derive(Clone, Default)]
pub struct Adapter {
    pub name: String,
    pub overlay: Option<serde_json::Value>,
    pub term_map: Option<serde_json::Value>,
    pub ingestion: Option<serde_json::Value>,
    /// The meaning of its `desc` labels, as a `descriptions.tsv`.
    pub descriptions: Option<String>,
}

impl Adapter {
    /// The one that `--adapter <name>` selects.
    pub fn bundled(name: &str) -> Self {
        let json = |source: &str| serde_json::from_str(source).unwrap();
        Self {
            name: name.to_string(),
            overlay: bids_schema::overlay::bundled_overlay(name),
            term_map: bundled_term_map_source(name).map(json),
            ingestion: bids_schema::bundled_ingestion_source(name).map(json),
            descriptions: bundled_descriptions_source(name).map(str::to_string),
        }
    }

    fn compile_term_map(&self) -> Option<TermMap> {
        let file = serde_json::from_value(self.term_map.clone()?).unwrap();
        let descriptions = self
            .descriptions
            .as_deref()
            .unwrap_or("desc_id\tdescription");
        let term_map = TermMap::from_file(file).unwrap();
        Some(term_map.with_descriptions(descriptions.parse().unwrap()))
    }
}

/// Ingest with adapters given by their documents, as `main::run_indexer` does once it has resolved
/// them.
pub async fn ingest_with_documents_into(
    db: &BidsDb,
    dataset_path: impl AsRef<Path>,
    adapters: &[Adapter],
    dataset_id: Option<&str>,
    extra_ingestion: &[&str],
) -> Result<()> {
    ingest_adjusted(
        db,
        dataset_path,
        adapters,
        dataset_id,
        extra_ingestion,
        |parser| parser,
    )
    .await
}

/// Ingest `part_files` files at a time (`BidsParser::with_part_files`).
pub async fn ingest_in_parts_into(
    db: &BidsDb,
    dataset_path: impl AsRef<Path>,
    adapter_names: &[&str],
    part_files: usize,
) -> Result<()> {
    let adapters: Vec<Adapter> = adapter_names.iter().map(|n| Adapter::bundled(n)).collect();
    ingest_adjusted(
        db,
        dataset_path,
        &adapters,
        Some("dataset"),
        &[],
        |parser| parser.with_part_files(part_files),
    )
    .await
}

/// [`ingest_with_documents_into`], with a last change to the parser before it runs.
async fn ingest_adjusted(
    db: &BidsDb,
    dataset_path: impl AsRef<Path>,
    adapters: &[Adapter],
    dataset_id: Option<&str>,
    extra_ingestion: &[&str],
    adjust: impl FnOnce(BidsParser) -> BidsParser,
) -> Result<()> {
    fn named(
        adapters: &[Adapter],
        document: fn(&Adapter) -> Option<&serde_json::Value>,
    ) -> Vec<(String, serde_json::Value)> {
        adapters
            .iter()
            .filter_map(|a| Some((a.name.clone(), document(a)?.clone())))
            .collect()
    }
    let overlays: Vec<AppliedOverlay> = named(adapters, |a| a.overlay.as_ref())
        .into_iter()
        .map(|(source, content)| AppliedOverlay { source, content })
        .collect();
    let term_maps: Vec<TermMap> = adapters
        .iter()
        .filter_map(Adapter::compile_term_map)
        .collect();
    let ingestion_documents = named(adapters, |a| a.ingestion.as_ref());
    let base = bids_schema::bundled_ingestion_source("base").unwrap();
    let ingestion_sources: Vec<String> = [base.to_string()]
        .into_iter()
        .chain(ingestion_documents.iter().map(|(_, doc)| doc.to_string()))
        .chain(extra_ingestion.iter().map(|s| s.to_string()))
        .collect();
    let ingestion = Ingestion::from_sources(
        &ingestion_sources
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    )?;
    // Term maps must reach schema generation, not just the parser: they decide which
    // concept columns fall back from a stored projection, and that is a DDL question.
    let schema = Schema::load_full(None, &overlays, ingestion, &term_maps)?;

    db.create_tables(&schema)?;
    db.stamp_term_maps(&named(adapters, |a| a.term_map.as_ref()))?;
    db.stamp_ingestion(&ingestion_documents)?;

    let fs = Box::new(LocalFileSystem::new(dataset_path.as_ref().to_path_buf()));
    let parser = BidsParser::new(fs, dataset_id.map(str::to_string), schema, None, true, true)
        .with_term_maps(term_maps);
    let mut parser = adjust(parser);
    let txn = db.conn.unchecked_transaction()?;
    parser.parse(db).await?;
    txn.commit()?;
    Ok(())
}

/// Write `content` to `root/rel`, creating the parent directories.
///
/// Panics rather than returning, because a fixture that cannot be written is a broken test
/// rather than a failing one — the Arrange phase, where a failure should error.
pub fn write(root: &Path, rel: &str, content: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("a relative path has a parent"))
        .unwrap_or_else(|e| panic!("mkdir for {}: {e}", path.display()));
    std::fs::write(&path, content).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

/// The rows of a query with one column of text.
pub fn texts(db: &BidsDb, sql: &str) -> Result<Vec<String>> {
    Ok(db
        .conn
        .prepare(sql)?
        .query_map([], |r| r.get(0))?
        .collect::<duckdb::Result<_>>()?)
}

/// Every row of every table, as text. A table that is not in the list is empty.
pub fn contents(db: &BidsDb) -> Result<Vec<(String, Vec<String>)>> {
    let mut tables = Vec::new();
    for table in texts(db, "SELECT table_name FROM duckdb_tables() ORDER BY ALL")? {
        let rows = texts(
            db,
            &format!("SELECT CAST(t AS VARCHAR) FROM \"{table}\" t ORDER BY ALL"),
        )?;
        if !rows.is_empty() {
            tables.push((table, rows));
        }
    }
    Ok(tables)
}

/// Fail unless `actual` has the same rows in the same tables as `expected`.
pub fn assert_same_contents(expected: &BidsDb, actual: &BidsDb) -> Result<()> {
    let (expected, actual) = (contents(expected)?, contents(actual)?);
    let names = |tables: &[(String, Vec<String>)]| -> Vec<String> {
        tables.iter().map(|(name, _)| name.clone()).collect()
    };
    assert_eq!(names(&actual), names(&expected), "the tables with rows");
    for ((table, expected), (_, actual)) in expected.iter().zip(&actual) {
        // Both are sorted.
        if expected != actual {
            let missing = expected.iter().filter(|r| !actual.contains(r)).take(3);
            let added = actual.iter().filter(|r| !expected.contains(r)).take(3);
            panic!(
                "{table} has {} rows, not {}\n missing {:#?}\n added {:#?}",
                actual.len(),
                expected.len(),
                missing.collect::<Vec<_>>(),
                added.collect::<Vec<_>>(),
            );
        }
    }
    Ok(())
}

/// Fail unless every file that an `IntendedFor` names is linked exactly if the catalog has it.
/// Returns how many are linked and how many are not.
pub fn assert_intended_files_are_linked(db: &BidsDb) -> Result<(usize, usize)> {
    let named = |condition: &str| {
        texts(
            db,
            &format!(
                "SELECT target_file_path FROM file_associations \
                 WHERE association_type IN ('intended_for', 'fieldmap') AND {condition} \
                 ORDER BY ALL"
            ),
        )
    };
    let registered = "target_file_path IN (SELECT file_path FROM file_registry)";
    let nothing: [&str; 0] = [];
    let wrong = named(&format!("(target_file_id IS NOT NULL) <> ({registered})"))?;
    assert_eq!(
        wrong, nothing,
        "linked though not in the catalog, or the opposite"
    );
    let linked = named("target_file_id IS NOT NULL")?.len();
    Ok((linked, named("target_file_id IS NULL")?.len()))
}

/// `COUNT(*)` for a table.
pub fn count(db: &BidsDb, table: &str) -> Result<i64> {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    Ok(db.conn.query_row(&sql, [], |r| r.get(0))?)
}

/// `table`'s primary-key columns, in key order. Empty for a table without a primary key.
pub fn primary_key(db: &BidsDb, table: &str) -> Result<Vec<String>> {
    let mut stmt = db.conn.prepare(
        "SELECT unnest(constraint_column_names) FROM duckdb_constraints() \
         WHERE table_name = ? AND constraint_type = 'PRIMARY KEY'",
    )?;
    let columns = stmt.query_map([table], |r| r.get(0))?;
    Ok(columns.collect::<duckdb::Result<_>>()?)
}

/// How many primary **data files** the catalog holds.
///
/// The thing tests used to spell `count(db, "scans")`, then `WHERE kind = 'data'`. Since
/// docs/adr/0006 `scans` is the wrong relation twice over: the registry holds every walked
/// file, and `scans` holds only the data files a `scans.tsv` describes — none at all for a
/// dataset that ships no `scans.tsv`, which is most fixtures. With the `kind` column gone,
/// this restates the walk's own classification in SQL:
///
/// - a data file sits in a datatype directory (`parent_datatype`, as a regex over
///   `file_path`) and is not one of the [`bidslake::bids::COMPANION_EXTENSIONS`] — the same
///   list the walk's `is_primary_data` reads, imported rather than copied so the two cannot
///   drift;
/// - plus the metadata-only records (MRIQC's metrics, a `coordsystem.json`): a `.json` that owns
///   its own `sidecars` row is a record rather than a sidecar — an ordinary sidecar's `sidecars`
///   row is keyed by the image it describes, never by the `.json` itself.
///
/// The datatype set comes from the same schema the walk classifies with. Term-mapped
/// (adapter) data files are not counted — no caller ingests through an adapter; extend
/// with `projected` if one ever does.
#[allow(dead_code)]
pub fn count_data_files(db: &BidsDb) -> Result<i64> {
    let schema: serde_json::Value = serde_json::from_str(bids_schema::SCHEMA_JSON)?;
    let datatypes = bids_schema::datatypes::datatypes(&schema).join("|");
    let companions = bidslake::bids::COMPANION_EXTENSIONS
        .iter()
        .map(|e| format!("'{e}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT COUNT(*) FROM all_files f \
         WHERE (regexp_matches(f.file_path, '(?:^|/)({datatypes})/[^/]+$') \
                AND (f.extension IS NULL OR f.extension NOT IN ({companions}))) \
            OR (f.extension = '.json' \
                AND EXISTS (SELECT 1 FROM sidecars sc WHERE sc.file_id = f.file_id))"
    );
    Ok(db.conn.query_row(&sql, [], |r| r.get(0))?)
}

/// Every file under `root` that ingest would *see* — the set the file registry is meant to
/// mirror (docs/adr/0006).
///
/// Uses the very same `bids_core::filetree::read_file_tree` walker as ingestion, so the
/// expected set applies dotfile, `.bidsignore` (including nested ones) and always-ignore
/// rules exactly as the walk does and cannot drift from it. Paths are dataset-relative,
/// matching `file_registry.file_path`.
pub fn walk_all(root: &Path) -> Vec<String> {
    let schema: serde_json::Value = serde_json::from_str(bids_schema::SCHEMA_JSON).unwrap();
    let pseudo_exts = bids_schema::pseudo_file_extensions(&schema);
    let tree = bids_core::filetree::read_file_tree(root, &pseudo_exts, true)
        .unwrap_or_else(|e| panic!("read_file_tree({}) failed: {e}", root.display()));
    tree.walk_files()
        .map(|f| f.path.trim_start_matches('/').to_string())
        .collect()
}

/// Every tabular file (`.tsv`/`.tsv.gz`) under `root` that ingest would *see*.
/// Uses the very same `bids_core::filetree::read_file_tree` walker as ingestion —
/// which applies dotfile, `.bidsignore` (including nested ones), and always-ignore
/// (`.git`/`.datalad`/…) rules during the walk — so this expected set cannot drift
/// from what ingest actually walks. Paths are root-relative, matching
/// `file_registry.file_path`.
pub fn walk_tabular(root: &Path) -> Vec<String> {
    let schema: serde_json::Value = serde_json::from_str(bids_schema::SCHEMA_JSON).unwrap();
    let pseudo_exts = bids_schema::pseudo_file_extensions(&schema);
    let tree = bids_core::filetree::read_file_tree(root, &pseudo_exts, true)
        .unwrap_or_else(|e| panic!("read_file_tree({}) failed: {e}", root.display()));
    tree.walk_files()
        .map(|f| f.path.trim_start_matches('/').to_string())
        .filter(|p| p.ends_with(".tsv") || p.ends_with(".tsv.gz"))
        .collect()
}

/// Absolute path to the vendored `bids-examples` submodule.
pub fn bids_examples_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/bids-examples")
}

/// Path to a single dataset inside `bids-examples`.
pub fn bids_example(name: &str) -> PathBuf {
    bids_examples_dir().join(name)
}

/// Datasets deliberately excluded from ingestion. `genetics_ukbb` carries
/// genetic/UK-Biobank-style data that we do not process.
pub const EXCLUDED_DATASETS: &[&str] = &["genetics_ukbb"];

/// Whether a dataset name is on the exclusion list (see [`EXCLUDED_DATASETS`]).
pub fn is_excluded(name: &str) -> bool {
    EXCLUDED_DATASETS.contains(&name) || name.starts_with("genetics")
}

/// Every dataset directory in `bids-examples` — i.e. immediate subdirectories
/// that contain a `dataset_description.json` and are not excluded. Returns
/// `(name, path)` sorted by name. Empty (with a clear panic) if the submodule
/// has not been checked out.
pub fn all_datasets() -> Vec<(String, PathBuf)> {
    let root = bids_examples_dir();
    let entries = std::fs::read_dir(&root).unwrap_or_else(|e| {
        panic!(
            "cannot read bids-examples at {} ({e}). Run `git submodule update --init`.",
            root.display()
        )
    });

    let mut datasets: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.join("dataset_description.json").is_file())
        .filter_map(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| (n.to_string(), p.clone()))
        })
        .filter(|(name, _)| !is_excluded(name))
        .collect();

    assert!(
        !datasets.is_empty(),
        "no datasets found under {}. Run `git submodule update --init`.",
        root.display()
    );

    datasets.sort_by(|a, b| a.0.cmp(&b.0));
    datasets
}
