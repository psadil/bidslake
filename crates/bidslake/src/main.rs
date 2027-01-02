//! `bidslake` — the command line over a BIDS catalog.
//!
//! One binary, one DuckDB file. `index` builds that file from a BIDS dataset (a local
//! directory or an `s3://` prefix), consolidating what is scattered across JSON sidecars,
//! `.tsv` tables and filename entities into tables you query with SQL, while the imaging data
//! stays where it is. Every other subcommand acts on a catalog that already exists.
//!
//! This crate is argument parsing plus the verbs that are not the ingest; the pipeline itself
//! is the `bidslake` library ([`bidslake::bids::BidsParser`] driven by a
//! [`bidslake::schema::Schema`]), which the binary consumes as a dependency rather than
//! recompiling.
//!
//! - **`index`** walks a dataset and writes its metadata. `--overlay` and `--adapter` extend
//!   the BIDS vocabulary so a producer that writes its own layout (fMRIPrep, FreeSurfer, FEAT)
//!   is cataloged as well (ADR 0001, ADR 0002); `--dry-run` reports how each tabular file would
//!   be routed and writes nothing. Re-indexing a dataset replaces that dataset's rows, and a
//!   dataset that spans several roots is indexed once per root under one `--dataset-id`
//!   (ADR 0005). `--managed` is the one flag that changes what the catalog *claims*: it takes
//!   ownership of the root's storage instead of merely describing it (ADR 0007).
//! - **`schema`** prints the tables and columns an index would build — or with `--diff`, only
//!   what the overlays add. It opens no catalog and touches no dataset, so it is the cheap way
//!   to check an overlay before running it.
//! - **`verify`** re-stats the files a catalog names and reports what is missing or has
//!   changed since it was indexed, exiting nonzero when anything has, so it drops into cron or
//!   CI without parsing its output. An attached root is somebody else's tree, and this is what
//!   makes its rows safe to act on (ADR 0007).
//! - **`compact`** rewrites a catalog into a fresh file. Re-indexing deletes and re-inserts
//!   rows, and DuckDB reuses the vacated blocks but never hands them back to the OS.
//! - **`link`** manages cross-dataset statements on an existing catalog (ADR 0003): `add`
//!   declares provenance ("came from"), `alias` declares naming ("here, `freesurfer` means
//!   that dataset"), `init` backfills both from descriptions already stored, and `list` shows
//!   what resolves, what dangles, and where two datasets differ only by version.
//! - **`transcode`** is the managed-mode verb for rewriting stored files, and is not yet
//!   implemented.
//!
//! `--version` reports the build's commit and not just the package version: a binary is
//! usually copied to wherever it runs, so that is the only way to tell which source a given
//! copy came from.

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

// The CLI is a consumer of the library, not a second copy of it. Declaring these as
// `mod` here would compile every one of them a second time, in parallel with the lib
// and invisible to it.
use bidslake::{links, s3, schema};

use bidslake::bids::BidsParser;
use bidslake::db::BidsDb;
use bidslake::fs::{BidsFileSystem, LocalFileSystem};
use bidslake::schema::Schema;
use bidslake::timing;

#[derive(Parser)]
#[command(name = "bidslake")]
#[command(about = "Convert BIDS datasets to DuckDB lakehouse format")]
// The commit, not just the package version: a binary is usually copied to wherever it
// runs, and `--version` is the only way to tell which source that copy came from.
#[command(version = bidslake::BUILD)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Index a BIDS dataset into a DuckDB database.
    ///
    /// The catalog records what the walk saw, and does not own the tree it saw it in.
    /// `--managed` is what changes that, handing bidslake ownership of the root's storage
    /// (docs/adr/0007).
    Index {
        /// Input BIDS dataset directory or S3 URI (e.g., s3://bucket/prefix)
        #[arg(short, long)]
        input: String,

        /// Output DuckDB file path
        #[arg(short, long, default_value = "bidslake.duckdb")]
        output: String,

        /// Dataset ID (optional, inferred from dataset_description.json if not provided).
        ///
        /// A dataset may span several ingest roots — subject-sharded pipeline output is
        /// one dataset with one root per subject — so naming the same id on a second
        /// `--input` adds that root rather than being refused (docs/adr/0005). Naming it
        /// is also how you say two roots belong together when the inferred name cannot:
        /// a pipeline writes its own name into `Name`, identically for every study.
        #[arg(short, long)]
        dataset_id: Option<String>,

        /// Read an `s3://` input anonymously, with no AWS credentials, as public buckets
        /// like OpenNeuro's allow. Without it, requests are signed with credentials from the
        /// AWS credential chain (environment, `~/.aws`, SSO, instance role). Ignored for a
        /// local input.
        #[arg(long)]
        no_sign_request: bool,

        /// Path to BIDS schema JSON file (optional, uses embedded schema if not provided)
        #[arg(long)]
        schema_path: Option<PathBuf>,

        /// Path to a schema overlay JSON file, merged onto the base schema so bidslake
        /// can index vocabulary it does not ship. Repeatable, in any order.
        /// For a pipeline or layout bidslake already knows, use `--adapter <name>`.
        ///
        /// Name the same overlays when you index a dataset again. Leaving one out removes the
        /// rows that it had added for the dataset's files; the run lists them. It does not list
        /// the values of columns that the overlay had added to a table of BIDS. They move to the
        /// table's `other_data`.
        #[arg(long = "overlay")]
        overlay: Vec<String>,

        /// Everything bidslake bundles for a data producer, by name (`fmriprep`,
        /// `mriqc`, `qsiprep`, `freesurfer`, `feat`, `hcp`, `dcmstack`): any of a schema overlay
        /// (vocabulary), a BEP-043 term map (path→concept projection, for layouts whose
        /// filenames carry no BIDS entities), an ingestion fragment (read/catalog policy), and
        /// descriptions of the `desc` labels that the term map gives. Which of the four exist
        /// varies by producer. Repeatable.
        ///
        /// Where two adapters have a rule for one file, the adapter named first decides. Name
        /// `feat` last: its rules list every functional or anatomical file that they do not
        /// read, so nothing named after it gets to read one.
        ///
        /// The set describes the CATALOG, not the dataset being added. Name every adapter
        /// the catalog uses on every run, and the order of the runs stops mattering: a run
        /// needing the term-map projection column an existing registry lacks is refused rather
        /// than silently dropping it, and a run *narrower* than the catalog redefines the
        /// `all_files` view without the concepts the wider one added. Indexing a dataset again
        /// without one of its adapters also removes the rows that the adapter had added for the
        /// dataset's files; the run lists them. It does not list the values of columns that the
        /// adapter had added to a table of BIDS, such as MRIQC's metrics in `sidecars`. They
        /// move to `other_data`.
        #[arg(long = "adapter")]
        adapter: Vec<String>,

        /// Walk and route the dataset without writing a database, then report how
        /// each tabular file would be handled (ingested vs skipped). Use it to check
        /// whether an overlay captures the files you expect.
        #[arg(long)]
        dry_run: bool,

        /// Ignore the dataset's `.bidsignore` and walk every file. Pipelines like
        /// fMRIPrep hide their non-standard outputs (e.g. `*_timeseries.tsv`,
        /// `*_xfm.*`) in `.bidsignore`; pass this alongside `--overlay` to index them.
        #[arg(long)]
        no_bidsignore: bool,

        /// Do not record each file's size and modification time in the registry.
        ///
        /// Those two columns are what lets a consumer ask "has this changed since I looked"
        /// — a workflow engine's staleness check, and what `verify` compares against. They
        /// cost roughly two microseconds per file locally; the stats are issued concurrently
        /// so that a parallel filesystem's per-file latency is overlapped rather than paid in
        /// turn. On S3 the files are listed a second time for them, which takes up to as long as
        /// listing their names did. This option does not change that, because the sizes save a
        /// request for each table that is read.
        ///
        /// Mostly here for measuring what that pass costs. With it, `size_bytes` and
        /// `mtime_ns` are NULL, and `verify` falls back to checking presence alone.
        #[arg(long)]
        no_stat: bool,

        /// Take ownership of this root's storage: `tenure = 'managed'` (docs/adr/0007).
        ///
        /// The default, `attached`, is bidslake reading somebody else's tree — the right tier
        /// for a downloaded dataset or a colleague's derivatives, and a permanent one. Opting
        /// in says bidslake is the writer here, which is what makes the catalog's rows current
        /// by construction rather than a record of the last time it looked, and what will
        /// unlock the verbs that move or rewrite files.
        ///
        /// Asserted per run and never withdrawn by omission: a later re-index without this
        /// flag leaves an already-managed root managed.
        #[arg(long)]
        managed: bool,

        /// Declare that this dataset derives from a source: a DOI, URL, filesystem/S3 path,
        /// or another catalog dataset's id (`dataset:<id>` or a bare id). The escape hatch
        /// for datasets whose `dataset_description.json` has no `SourceDatasets` DOI to link
        /// on. Repeatable (docs/adr/0003).
        #[arg(long = "source-dataset")]
        source_dataset: Vec<String>,

        /// Where DuckDB spills to disk when a query exceeds its memory limit.
        /// Defaults to the platform temp directory — deliberately *not* alongside
        /// `--output`, which is where DuckDB would otherwise put it, because a
        /// catalog on a network filesystem would then spill over the network.
        #[arg(long)]
        temp_dir: Option<PathBuf>,

        /// How many directory reads and file stats to keep in flight (default 16).
        ///
        /// The dial for a *metadata* server — the MDS on Lustre, whatever answers attributes
        /// on NFS. More is not always faster: past the point that server saturates, extra
        /// concurrent requests queue and the walk gets slower, so on a busy shared mount this
        /// wants turning **down**. Tune it by bisection with `BIDSLAKE_TIMING=1` and watch the
        /// `walk` and `stat` lines. On S3 it is for the file sizes alone, because the names come
        /// from one listing.
        ///
        /// `BIDSLAKE_METADATA_CONCURRENCY` sets the same thing per site, and is also what
        /// tunes a `bids-validator` run, which walks the same trees but has no flags of its
        /// own. This flag wins where both are given.
        #[arg(long, value_name = "N")]
        metadata_concurrency: Option<usize>,

        /// How many file-body and header reads to keep in flight (default 16).
        ///
        /// The dial for *data* servers — the OSSes on Lustre — covering JSON sidecars,
        /// `.bval`/`.bvec`, adapter-read files and TSV header sniffs. Separate from
        /// `--metadata-concurrency` because the two saturate independently: throttling reads
        /// to protect a metadata server, or widening them and hammering it, are both mistakes
        /// a single dial would force.
        ///
        /// `BIDSLAKE_READ_CONCURRENCY` sets the same thing per site; this flag wins.
        #[arg(long, value_name = "N")]
        read_concurrency: Option<usize>,
    },

    /// Print the DuckDB schema bidslake would build from the BIDS schema (plus any
    /// overlays), or — with `--diff` — only what the overlays add. Writes no database;
    /// for previewing how an overlay changes the catalog.
    Schema {
        /// Path to a schema overlay JSON file to merge. Repeatable, in any order. For a
        /// bundled producer, use `--adapter <name>`.
        #[arg(long = "overlay")]
        overlay: Vec<String>,

        /// Bundled adapter whose tables to include, by name. Repeatable.
        #[arg(long = "adapter")]
        adapter: Vec<String>,

        /// Show only the tables and columns the overlays add versus the base schema.
        #[arg(long)]
        diff: bool,
    },

    /// Is every file the catalog records still there, and does it still look the way it did?
    ///
    /// An `attached` root is somebody else's tree, so its rows describe what was true at
    /// index time. This passing is what lets a caller act on them without re-checking the
    /// files itself (docs/adr/0007).
    Verify {
        /// bidslake DuckDB database
        #[arg(short, long, default_value = "bidslake.duckdb")]
        database: String,
    },

    /// (Managed mode, not yet implemented) Change the on-disk storage format of
    /// managed files (e.g. recompress .nii.gz -> .nii.zst), updating catalog
    /// storage pointers.
    Transcode {
        /// bidslake DuckDB database
        #[arg(short, long, default_value = "bidslake.duckdb")]
        database: String,

        /// Target storage format (e.g. "zst")
        #[arg(long)]
        to: String,
    },

    /// Rewrite a catalog into a fresh file, reclaiming space that re-indexing left
    /// behind.
    ///
    /// Re-indexing a dataset DELETEs its rows and re-inserts them; DuckDB reuses those
    /// blocks for later writes but never returns them to the OS, and `CHECKPOINT` does
    /// not shrink the file. Only a full rewrite does. A profiled catalog was 28% free
    /// blocks — 478 MB of a 1.74 GB file.
    Compact {
        /// bidslake DuckDB database to compact
        #[arg(short, long, default_value = "bidslake.duckdb")]
        database: String,

        /// Write here instead of replacing `database` in place.
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Manage cross-dataset links in an existing catalog: co-derivatives that share a
    /// source, resolved at query time from each dataset's `SourceDatasets` (docs/adr/0003).
    Link {
        #[command(subcommand)]
        action: LinkAction,
    },
}

#[derive(Subcommand)]
enum LinkAction {
    /// Create the cross-dataset link tables and both resolver views — `dataset_relations`
    /// (provenance) and `dataset_link_targets` (naming) — on an existing catalog, and
    /// backfill declarations from the stored `dataset_description` rows, so a catalog
    /// indexed before either existed gains them without a re-index.
    Init {
        #[arg(short, long, default_value = "bidslake.duckdb")]
        database: String,
    },
    /// Declare that a catalog dataset derives from a source. Repeatable `--source-dataset`.
    ///
    /// This is a *provenance* statement — "came from". To say "the name `freesurfer` means
    /// that dataset", which is what a query names, use `link alias`.
    Add {
        #[arg(short, long, default_value = "bidslake.duckdb")]
        database: String,
        /// The catalog dataset that derives from the source(s).
        #[arg(long)]
        dataset: String,
        /// A source reference: a DOI, URL, path, or `dataset:<id>` (repeatable).
        #[arg(long = "source-dataset", required = true)]
        source_dataset: Vec<String>,
    },
    /// Name another dataset, so a query can refer to it without hardcoding a `dataset_id`.
    ///
    /// The hand-written counterpart of BIDS `DatasetLinks`, and a *naming* statement rather
    /// than a provenance one: it creates no `dataset_relations` edge, because pointing at a
    /// dataset is not deriving from it. Resolved through the `dataset_link_targets` view, so
    /// naming a target that is not indexed yet is fine — it starts resolving when the target
    /// arrives, with no re-index. Survives re-indexing, like `link add`.
    Alias {
        #[arg(short, long, default_value = "bidslake.duckdb")]
        database: String,
        /// The catalog dataset the name is being defined *in*.
        #[arg(long)]
        dataset: String,
        /// The name a query will use, e.g. `freesurfer`.
        #[arg(long = "as", value_name = "NAME")]
        name: String,
        /// What it refers to: a DOI, URL, path, or `dataset:<id>` (or a bare dataset id).
        #[arg(long)]
        target: String,
    },
    /// List resolved relations, named links, dangling declarations, and any version drift.
    List {
        #[arg(short, long, default_value = "bidslake.duckdb")]
        database: String,
    },
    /// Remove a link this catalog's user added: a `--source-dataset` declaration, or — with
    /// `--as` — a name created by `link alias`.
    Rm {
        #[arg(short, long, default_value = "bidslake.duckdb")]
        database: String,
        #[arg(long)]
        dataset: String,
        #[arg(long = "source-dataset")]
        source_dataset: Vec<String>,
        /// Remove the named link created by `link alias --as NAME`.
        #[arg(long = "as", value_name = "NAME")]
        name: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Index {
            input,
            output,
            dataset_id,
            no_sign_request,
            schema_path,
            overlay,
            adapter,
            dry_run,
            no_bidsignore,
            no_stat,
            managed,
            source_dataset,
            temp_dir,
            metadata_concurrency,
            read_concurrency,
        } => {
            // Before anything walks or reads: the walk's width lives in `bids-core`, which has
            // no view of this CLI, so it is pushed there rather than pulled.
            bidslake::concurrency::configure(metadata_concurrency, read_concurrency);
            let schema_path_str = schema_path
                .as_deref()
                .map(|p| {
                    p.to_str()
                        .ok_or_else(|| anyhow::anyhow!("--schema path is not valid UTF-8: {p:?}"))
                })
                .transpose()?;
            // A dataset can self-describe with a `.bidslake/overlay.json` at its root
            // (local datasets), which counts as one more `--overlay`. The order of the
            // overlays is moot for the result; this one goes first to keep provenance in
            // dataset-then-flag order.
            let overlay = discover_embedded_overlay(&input, overlay);
            let mut overlays = resolve_overlays(&overlay)?;
            // `--adapter <name>` contributes whichever of an overlay (tables), a term
            // map (projection), and an ingestion fragment (read/catalog policy) bidslake
            // bundles under that name; a dataset can supply its own fragment too.
            let embedded_ingestion = discover_embedded(&input, "ingestion.json");
            let bundle = resolve_adapters(&adapter, embedded_ingestion.as_deref())?;
            overlays.extend(bundle.overlays);
            let schema = {
                let _t = timing::scope(timing::Phase::SchemaLoad);
                Schema::load_full(
                    schema_path_str,
                    &overlays,
                    bundle.ingestion,
                    &bundle.term_maps,
                )?
            };
            run_indexer(
                input,
                output,
                dataset_id,
                no_sign_request,
                schema,
                bundle.term_maps,
                bundle.term_map_provenance,
                bundle.ingestion_provenance,
                dry_run,
                !no_bidsignore,
                !no_stat,
                if managed {
                    schema::Tenure::Managed
                } else {
                    schema::Tenure::Attached
                },
                source_dataset,
                temp_dir,
            )
            .await
        }
        Commands::Schema {
            overlay,
            adapter,
            diff,
        } => {
            let mut overlays = resolve_overlays(&overlay)?;
            let bundle = resolve_adapters(&adapter, None)?;
            overlays.extend(bundle.overlays);
            let augmented =
                Schema::load_full(None, &overlays, bundle.ingestion, &bundle.term_maps)?;
            if diff {
                // Adapter overlays add tables/columns, so a diff against a base *without*
                // them shows the adapter's additions.
                print_schema_diff(&Schema::load(None)?, &augmented)
            } else {
                print_schema(&augmented)
            }
        }
        Commands::Verify { database } => {
            let problems = bidslake::verify::run(&database).await?;
            if problems > 0 {
                // A nonzero exit, so this composes into a cron job or a CI step without
                // anyone having to grep the output for the word "missing".
                std::process::exit(1);
            }
            Ok(())
        }
        Commands::Transcode { database, to } => {
            anyhow::bail!(
                "`transcode` is not yet implemented (managed mode). \
                 See docs/roadmap.md on managed mode. (database: {database}, to: {to})"
            )
        }
        Commands::Compact { database, output } => run_compact(&database, output.as_deref()),
        Commands::Link { action } => run_link(action),
    }
}

/// `bidslake link` — manage cross-dataset links in an existing catalog (docs/adr/0003).
fn run_link(action: LinkAction) -> Result<()> {
    match action {
        LinkAction::Init { database } => {
            let db = BidsDb::new(&database)?;
            ensure_link_tables(&db)?;
            // All or nothing: a dataset that has links for some of its roots is left alone.
            let txn = db.conn.unchecked_transaction()?;
            let n = backfill_links(&db)?;
            txn.commit()?;
            println!(
                "Initialized cross-dataset links in {database}: backfilled {n} dataset(s) from \
                 stored dataset_description rows."
            );
            Ok(())
        }
        LinkAction::Add {
            database,
            dataset,
            source_dataset,
        } => {
            let db = BidsDb::new(&database)?;
            ensure_link_tables(&db)?;
            for reference in &source_dataset {
                db.record_dataset_link(
                    &dataset,
                    "",
                    "declared",
                    "",
                    reference,
                    &links::canonicalize(reference),
                )?;
            }
            println!("Declared {} source(s) for {dataset}.", source_dataset.len());
            Ok(())
        }
        LinkAction::Alias {
            database,
            dataset,
            name,
            target,
        } => {
            if name.trim().is_empty() {
                anyhow::bail!("`--as` must be a non-empty name");
            }
            let db = BidsDb::new(&database)?;
            ensure_link_tables(&db)?;
            db.record_dataset_link(
                &dataset,
                "",
                "alias",
                &name,
                &target,
                &links::canonicalize(&target),
            )?;
            // Report whether it resolves *now*, without implying it must: an unresolved
            // alias is a legitimate forward reference that starts working when its target
            // is indexed, so this is information rather than a warning.
            let resolved: Option<String> = db
                .conn
                .query_row(
                    "SELECT target_dataset_id FROM dataset_link_targets \
                     WHERE from_dataset_id = ? AND link_name = ?",
                    duckdb::params![dataset, name],
                    |r| r.get(0),
                )
                .unwrap_or(None);
            match resolved {
                Some(target_id) => println!("{dataset}: `{name}` -> {target_id}"),
                None => println!(
                    "{dataset}: `{name}` -> {target} (not in this catalog yet; \
                     it will resolve once that dataset is indexed)"
                ),
            }
            Ok(())
        }
        LinkAction::Rm {
            database,
            dataset,
            source_dataset,
            name,
        } => {
            if source_dataset.is_empty() && name.is_none() {
                anyhow::bail!("`link rm` needs `--source-dataset <ref>` or `--as <name>`");
            }
            let db = BidsDb::new(&database)?;
            let mut removed = 0usize;
            for reference in &source_dataset {
                let identity = links::canonicalize(reference);
                removed += db.conn.execute(
                    "DELETE FROM dataset_links \
                     WHERE dataset_id = ? AND link_type = 'declared' AND identity = ?",
                    duckdb::params![dataset, identity.value],
                )?;
            }
            if let Some(name) = &name {
                removed += db.conn.execute(
                    "DELETE FROM dataset_links \
                     WHERE dataset_id = ? AND link_type = 'alias' AND link_name = ?",
                    duckdb::params![dataset, name],
                )?;
            }
            println!("Removed {removed} user-added link(s) for {dataset}.");
            Ok(())
        }
        LinkAction::List { database } => {
            let db = BidsDb::new(&database)?;
            list_links(&db)
        }
    }
}

/// Create the cross-dataset link tables + both resolver views on an existing catalog
/// (idempotent), so a catalog indexed before either view existed gains it with no re-index.
/// `dataset_roots` comes first, because `dataset_link_targets` reads it.
fn ensure_link_tables(db: &BidsDb) -> Result<()> {
    let txn = db.conn.unchecked_transaction()?;
    db.conn.execute(schema::CREATE_DATASET_ROOTS_TABLE, [])?;
    db.create_link_tables()?;
    db.conn.execute(schema::CREATE_DATASET_RELATIONS_VIEW, [])?;
    db.conn
        .execute(schema::CREATE_DATASET_LINK_TARGETS_VIEW, [])?;
    txn.commit()?;
    Ok(())
}

/// Backfill `dataset_links`/`dataset_identity` from the `dataset_description` rows already
/// in the catalog, so a database indexed before this feature is fully linked without a
/// re-index. Mirrors `BidsParser::record_links`, but reads the stored row instead of the
/// live JSON. That row doesn't tell which root it came from, so each root gets what it declares,
/// and a dataset that has links of its roots is left alone. Returns the number of datasets
/// processed.
fn backfill_links(db: &BidsDb) -> Result<usize> {
    // A field has a column only if the schema the catalog was built with declares it for this
    // file (BIDS declares `DatasetLinks` since 1.11.0). Otherwise it is in `other_data`. Either
    // way it reads back as text: a string as itself, anything else as JSON.
    let stored = |field: &str| -> Result<String> {
        Ok(if db.has_column("dataset_description", field)? {
            format!("CAST(\"{field}\" AS VARCHAR)")
        } else {
            format!("other_data ->> '{field}'")
        })
    };
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = {
        let mut stmt = db.conn.prepare(&format!(
            "SELECT dataset_id, coalesce(r.root_uri, ''), {}, {}, {} \
             FROM dataset_description LEFT JOIN dataset_roots r USING (dataset_id) \
             WHERE dataset_id NOT IN (SELECT dataset_id FROM dataset_links WHERE root_uri <> '')",
            stored("DatasetDOI")?,
            stored("SourceDatasets")?,
            stored("DatasetLinks")?
        ))?;
        let mapped = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        mapped.collect::<std::result::Result<_, _>>()?
    };

    for (dataset_id, root_uri, doi, sources, named) in &rows {
        db.record_dataset_identity(
            dataset_id,
            "",
            &links::canonicalize(&format!("dataset:{dataset_id}")),
            "self",
        )?;
        // A catalog that is older than `dataset_roots` has no roots.
        if !root_uri.is_empty() {
            db.record_dataset_identity(dataset_id, "", &links::canonicalize(root_uri), "root_uri")?;
        }
        if let Some(doi) = doi {
            let identity = links::canonicalize(doi);
            db.record_dataset_identity(dataset_id, root_uri, &identity, "DatasetDOI")?;
        }
        if let Some(src) = sources
            && let Ok(serde_json::Value::Array(arr)) =
                serde_json::from_str::<serde_json::Value>(src)
        {
            for entry in arr {
                if let Some(reference) = entry
                    .get("DOI")
                    .and_then(|v| v.as_str())
                    .or_else(|| entry.get("URL").and_then(|v| v.as_str()))
                {
                    db.record_dataset_link(
                        dataset_id,
                        root_uri,
                        "source",
                        "",
                        reference,
                        &links::canonicalize(reference),
                    )?;
                }
            }
        }
        if let Some(dl) = named
            && let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(dl)
        {
            // Resolved against the root, exactly as the ingest path does — a `DatasetLinks`
            // value is usually relative to the dataset root.
            for (name, uri) in map {
                if let Some(uri) = uri.as_str() {
                    let identity = if root_uri.is_empty() {
                        links::canonicalize(uri)
                    } else {
                        links::canonicalize_relative_to(uri, root_uri)
                    };
                    db.record_dataset_link(dataset_id, root_uri, "named", &name, uri, &identity)?;
                }
            }
        }
    }
    Ok(rows.iter().map(|row| &row.0).collect::<HashSet<_>>().len())
}

/// Print resolved relations, dangling declarations, and version drift for `bidslake link list`.
fn list_links(db: &BidsDb) -> Result<()> {
    println!("Resolved relations:");
    let mut stmt = db.conn.prepare(
        "SELECT from_dataset_id, relation, to_dataset_id, via_identity \
         FROM dataset_relations ORDER BY from_dataset_id, relation, to_dataset_id",
    )?;
    let mut any = false;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (from, relation, to, via) = row?;
        println!("  {from}  {relation}  {to}  (via {via})");
        any = true;
    }
    if !any {
        println!("  (none)");
    }

    // The naming half of `dataset_links`. Listed apart from relations because it is a
    // different kind of statement — "refers to", not "came from" — and an unresolved name is
    // a forward reference rather than a fault, so it is reported without alarm.
    println!("\nNamed links (what a query's `via=` resolves to):");
    let mut stmt = db.conn.prepare(
        "SELECT DISTINCT from_dataset_id, link_name, target_dataset_id, link_type, declared_ref \
         FROM dataset_link_targets ORDER BY ALL",
    )?;
    let mut any = false;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    for row in rows {
        let (from, name, target, link_type, declared) = row?;
        let origin = if link_type == "alias" {
            "alias"
        } else {
            "DatasetLinks"
        };
        match target {
            Some(target) => println!("  {from}  `{name}`  →  {target}  ({origin})"),
            None => {
                println!("  {from}  `{name}`  →  {declared}  ({origin}; not in this catalog yet)")
            }
        }
        any = true;
    }
    if !any {
        println!("  (none)");
    }

    // Dangling: a declared/source identity no other dataset shares or *is* — normal for a
    // derivative whose source is not in the catalog.
    println!("\nDangling declarations (source not in the catalog — normal for a derivative):");
    let mut stmt = db.conn.prepare(
        "SELECT DISTINCT dataset_id, identity FROM dataset_links l \
         WHERE link_type IN ('source', 'declared') \
           AND NOT EXISTS (SELECT 1 FROM dataset_links b \
                           WHERE b.identity = l.identity AND b.dataset_id <> l.dataset_id) \
           AND NOT EXISTS (SELECT 1 FROM dataset_identity i \
                           WHERE i.identity = l.identity AND i.dataset_id <> l.dataset_id) \
         ORDER BY dataset_id, identity",
    )?;
    let mut any = false;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (dataset_id, identity) = row?;
        println!("  {dataset_id}  →  {identity}");
        any = true;
    }
    if !any {
        println!("  (none)");
    }

    // Version drift: two datasets whose DOI shares a base but not the exact version. Not
    // linked (exact match only); `--source-dataset` can force it. Each dataset has a version
    // once, or the join would pair every root of one dataset with every root of the other.
    let mut stmt = db.conn.prepare(
        "WITH dois AS (SELECT DISTINCT dataset_id, identity, identity_base FROM dataset_links \
                       WHERE identity_kind = 'doi') \
         SELECT a.dataset_id, a.identity, b.dataset_id, b.identity \
         FROM dois a JOIN dois b \
           ON a.identity_base = b.identity_base AND a.identity <> b.identity \
         WHERE a.dataset_id < b.dataset_id \
         ORDER BY a.identity_base",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !rows.is_empty() {
        println!(
            "\nVersion drift (same study, different version — not linked; use --source-dataset to force):"
        );
        for (da, ia, dbn, ib) in rows {
            println!("  {da} ({ia})  vs  {dbn} ({ib})");
        }
    }
    Ok(())
}

/// A dataset-embedded artifact under `<input>/.bidslake/`, if the input is a local
/// directory carrying one. Remote (`s3://`) inputs are not scanned.
///
/// `.bidslake/` is the hand-written counterpart of a bundled adapter: the same kinds
/// of artifact, supplied by the dataset rather than by bidslake, so a producer whose
/// conventions bidslake does not ship can still self-describe with no flags.
fn discover_embedded(input: &str, file: &str) -> Option<String> {
    if input.starts_with("s3://") {
        return None;
    }
    let embedded = std::path::Path::new(input).join(".bidslake").join(file);
    embedded.is_file().then(|| {
        println!("Using dataset-embedded {file}: {}", embedded.display());
        embedded.to_string_lossy().into_owned()
    })
}

/// Prepend a dataset-embedded overlay (`<input>/.bidslake/overlay.json`) to the
/// `--overlay` list, so that it comes first in the catalog's provenance.
fn discover_embedded_overlay(input: &str, mut overlay: Vec<String>) -> Vec<String> {
    if let Some(path) = discover_embedded(input, "overlay.json") {
        overlay.insert(0, path);
    }
    overlay
}

/// Resolve each `--overlay` argument — a path to an overlay JSON file — to an
/// [`AppliedOverlay`] (source label + parsed content).
///
/// Paths only. A bundled producer is reached through `--adapter <name>`, which loads
/// its overlay *and* whatever else bidslake bundles for it (see [`resolve_adapters`]);
/// accepting names here too would mean `--overlay fmriprep` silently applied the
/// vocabulary but not the storage policy.
fn resolve_overlays(specs: &[String]) -> Result<Vec<schema::AppliedOverlay>> {
    use anyhow::Context as _;
    specs
        .iter()
        .map(|spec| {
            let content = bids_schema::overlay::load_overlay(std::path::Path::new(spec))
                .with_context(|| {
                    if bundled_artifact_names().contains(&spec.as_str()) {
                        format!("{spec:?} is a bundled adapter — use `--adapter {spec}`")
                    } else {
                        format!("loading overlay file {spec:?}")
                    }
                })?;
            Ok(schema::AppliedOverlay {
                source: spec.clone(),
                content,
            })
        })
        .collect()
}

/// A resolved adapter bundle: `--adapter <name>` resolves to a trio of standard artifacts —
/// a BIDS overlay (tables), a BEP-043 term map (path→concept projection), and a bidslake
/// ingestion fragment (read/catalog/ignore policy) — plus their provenance for the
/// self-describing stamps.
struct AdapterBundle {
    overlays: Vec<schema::AppliedOverlay>,
    term_maps: Vec<bids_schema::term_map::TermMap>,
    ingestion: schema::Ingestion,
    term_map_provenance: Vec<(String, serde_json::Value)>,
    ingestion_provenance: Vec<(String, serde_json::Value)>,
}

/// Rewrite `database` into a fresh file, reclaiming blocks that re-indexing freed but
/// DuckDB never returned to the OS.
///
/// Writes to a temporary sibling and renames over the original when `output` is absent,
/// so an interrupted compaction leaves the catalog complete rather than truncated.
fn run_compact(database: &str, output: Option<&str>) -> Result<()> {
    use anyhow::Context as _;

    let src = std::path::Path::new(database);
    if !src.is_file() {
        anyhow::bail!("no database at {database}");
    }
    let in_place = output.is_none();
    let dst_path = match output {
        Some(path) => std::path::PathBuf::from(path),
        // Alongside the original, so the rename is atomic (same filesystem).
        None => src.with_extension("compact.tmp.duckdb"),
    };
    if dst_path.exists() {
        anyhow::bail!("{} already exists", dst_path.display());
    }
    // A program that was killed may have left its log beside the catalog. DuckDB doesn't open a
    // file beside the log of another one. With a catalog from DuckDB 1.5 it can't tell, and applies
    // the log a second time. So the log has to be gone before the file is replaced. The checkpoint
    // is forced, because DuckDB skips it for a log without a finished transaction.
    let log = format!("{database}.wal");
    if in_place && std::path::Path::new(&log).exists() {
        duckdb::Connection::open(database)
            .and_then(|db| db.execute_batch("PRAGMA force_checkpoint; CHECKPOINT"))
            .with_context(|| format!("applying {log} to the catalog"))?;
    }

    let stats =
        bidslake::compact::compact(database, &dst_path.to_string_lossy()).inspect_err(|_| {
            // A failed compaction must not leave a half-written file behind.
            let _ = std::fs::remove_file(&dst_path);
        })?;

    if in_place {
        std::fs::rename(&dst_path, src)
            .with_context(|| format!("replacing {database} with the compacted copy"))?;
    }

    let pct = if stats.blocks_before > 0 {
        100.0 * (stats.blocks_before - stats.blocks_after) as f64 / stats.blocks_before as f64
    } else {
        0.0
    };
    println!(
        "Compacted {database}: {} tables, {} rows, {} -> {} blocks ({pct:.0}% smaller){}",
        stats.tables,
        stats.rows,
        stats.blocks_before,
        stats.blocks_after,
        if in_place {
            String::new()
        } else {
            format!(" -> {}", dst_path.display())
        }
    );
    Ok(())
}

/// Every name that resolves as an adapter — the union of the three bundled
/// registries, since an adapter need not carry all three artifacts.
fn bundled_artifact_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = bids_schema::overlay::BUNDLED_OVERLAY_NAMES
        .iter()
        .chain(bids_schema::term_map::BUNDLED_TERM_MAP_NAMES)
        .chain(bids_schema::BUNDLED_INGESTION_NAMES)
        .copied()
        .filter(|n| *n != "base")
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Resolve each `--adapter` bundled name into whatever bidslake ships under it,
/// validating each artifact against its metaschema. A term map brings along the adapter's
/// descriptions of its `desc` labels, if it has any.
///
/// **All three artifacts are optional**; a name resolves if at least one exists.
/// ADR 0002 introduced adapters for standardized non-BIDS layouts, where all three
/// are needed at once, and the two-way overlay/adapter split assumed artifact needs
/// cluster into exactly two shapes. fMRIPrep is the counterexample: its filenames do
/// carry BIDS entities, so it needs no term map, but it does need an ingestion
/// fragment for its confounds storage policy — neither "overlay alone" nor the full
/// trio. Requiring a term map here is what made `--adapter fmriprep` fail despite the
/// fmriprep overlay existing.
///
/// `embedded_ingestion` is a dataset-supplied fragment path (`.bidslake/ingestion.json`),
/// applied last so a dataset can adjust the policy for its own contents.
fn resolve_adapters(names: &[String], embedded_ingestion: Option<&str>) -> Result<AdapterBundle> {
    use anyhow::Context as _;
    let mut bundle = AdapterBundle {
        overlays: Vec::new(),
        term_maps: Vec::new(),
        ingestion: schema::Ingestion::default(),
        term_map_provenance: Vec::new(),
        ingestion_provenance: Vec::new(),
    };
    // Every ingest starts from the base BIDS ingestion policy (e.g. `events` ordering),
    // then layers on each adapter's fragment.
    let mut ingestion_sources: Vec<String> = vec![
        bids_schema::bundled_ingestion_source("base")
            .expect("base ingestion")
            .to_string(),
    ];
    for name in names {
        let overlay = bids_schema::overlay::bundled_overlay(name);
        let term_map = bids_schema::term_map::bundled_term_map_source(name);
        let ingestion = bids_schema::bundled_ingestion_source(name);
        if overlay.is_none() && term_map.is_none() && ingestion.is_none() {
            anyhow::bail!(
                "unknown adapter {name:?}; bundled adapters are {:?}",
                bundled_artifact_names()
            );
        }

        if let Some(overlay) = overlay {
            bundle.overlays.push(schema::AppliedOverlay {
                source: name.clone(),
                content: overlay,
            });
        }
        if let Some(tm_src) = term_map {
            bundle.term_maps.push(
                bids_schema::term_map::bundled_term_map(name)
                    .with_context(|| format!("compiling term map {name:?}"))?,
            );
            bundle
                .term_map_provenance
                .push((name.clone(), serde_json::from_str(tm_src)?));
        }
        if let Some(ing_src) = ingestion {
            ingestion_sources.push(ing_src.to_string());
            bundle
                .ingestion_provenance
                .push((name.clone(), serde_json::from_str(ing_src)?));
        }
    }
    if let Some(path) = embedded_ingestion {
        let src = std::fs::read_to_string(path)
            .with_context(|| format!("reading embedded ingestion schema {path:?}"))?;
        bundle
            .ingestion_provenance
            .push((path.to_string(), serde_json::from_str(&src)?));
        ingestion_sources.push(src);
    }
    bundle.ingestion = schema::Ingestion::from_sources(
        &ingestion_sources
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    )?;
    Ok(bundle)
}

#[allow(clippy::too_many_arguments)]
async fn run_indexer(
    input: String,
    output: String,
    dataset_id: Option<String>,
    no_sign_request: bool,
    schema: Schema,
    term_maps: Vec<bids_schema::term_map::TermMap>,
    term_map_provenance: Vec<(String, serde_json::Value)>,
    ingestion_provenance: Vec<(String, serde_json::Value)>,
    dry_run: bool,
    apply_bidsignore: bool,
    stat_files: bool,
    tenure: schema::Tenure,
    declared_sources: Vec<String>,
    temp_dir: Option<PathBuf>,
) -> Result<()> {
    println!("Input BIDS location: {}", input);

    // A dry run parses into a throwaway in-memory database and reports routing rather
    // than writing anything to disk.
    let db_path = if dry_run { ":memory:" } else { &output };
    if dry_run {
        println!("Dry run: routing only, no database written");
    } else {
        println!("Output DuckDB file: {}", output);
    }

    let db = BidsDb::open_with_temp_dir(db_path, temp_dir.as_deref())?;

    // Wrap the whole run — DDL included — in one transaction, for two reasons.
    //
    // Atomicity is the load-bearing one: dropping `txn` without committing (on any `?` below)
    // rolls the whole run back, so a failed ingest leaves no half-created catalog behind.
    // That is also why `create_tables` and the two `stamp_*` calls are inside it rather than
    // ahead of it — the schema stamps describe this run, so they should not survive it.
    //
    // It also stops DuckDB autocommitting, and so fsyncing, once per statement on a
    // file-backed database.
    let txn = db.conn.unchecked_transaction()?;

    {
        let _t = timing::scope(timing::Phase::Ddl);
        db.create_tables(&schema)?;
        db.stamp_term_maps(&term_map_provenance)?;
        db.stamp_ingestion(&ingestion_provenance)?;
    }

    let (fs, s3_httpfs_cfg) = {
        let _t = timing::scope(timing::Phase::Connect);
        open_backend(&input, no_sign_request, &db).await?
    };

    let mut parser: BidsParser = BidsParser::new(
        fs,
        dataset_id,
        schema,
        s3_httpfs_cfg,
        apply_bidsignore,
        stat_files,
    )
    .with_term_maps(term_maps)
    .with_tenure(tenure)
    .with_declared_sources(declared_sources);

    parser.parse(&db).await?;
    // It holds the path of every file, and the commit can need memory of its own.
    drop(parser);
    {
        // The commit is where a file-backed catalog is actually written and fsynced,
        // and on a network-hosted database that is not a rounding error — so it is
        // timed rather than left in the gap between the last phase and process exit.
        let _t = timing::scope(timing::Phase::Commit);
        txn.commit()?;
    }
    timing::report();

    if dry_run {
        print_routing_summary(&db)?;
    } else {
        println!("Conversion complete!");
        report_reclaimable_space(&db, &output);
    }

    Ok(())
}

/// Open the filesystem backend for `input`, returning it with the httpfs settings the
/// parser's read-preflight connection needs.
///
/// For an `s3://` input this also teaches the *write* connection to read `s3://` TSVs, so the
/// two connections are configured in one place rather than from two call sites that must
/// agree.
async fn open_backend(
    input: &str,
    no_sign_request: bool,
    db: &BidsDb,
) -> Result<(Box<dyn BidsFileSystem>, Option<s3::S3Httpfs>)> {
    use anyhow::Context as _;
    let Some(location) = input.strip_prefix("s3://") else {
        println!("Using local filesystem backend");
        return Ok((Box::new(LocalFileSystem::new(PathBuf::from(input))), None));
    };
    let (bucket, prefix) = location.split_once('/').unwrap_or((location, ""));
    let signing = if no_sign_request {
        s3::SigningMode::Anonymous
    } else {
        s3::SigningMode::Signed
    };
    let fs = s3::S3FileSystem::new(&db.conn, bucket, prefix, signing)
        .await
        .with_context(|| {
            if signing.is_anonymous() {
                format!("open {input}")
            } else {
                format!(
                    "open {input} with AWS credentials (pass --no-sign-request to read a \
                     public bucket anonymously)"
                )
            }
        })?;
    println!(
        "Using S3 backend: bucket={bucket}, prefix={prefix}, region={}",
        fs.region()
    );

    // Both the write connection and the parser's preflight connection run `read_csv` over
    // `s3://` URLs, so both need httpfs.
    let httpfs = fs.httpfs();
    s3::configure_httpfs(&db.conn, &httpfs)?;

    Ok((Box::new(fs), Some(httpfs)))
}

/// Point out a catalog that is mostly holes, once the waste is worth a rewrite.
///
/// Re-indexing DELETEs a dataset's rows before re-inserting them, and DuckDB never
/// returns the vacated blocks to the OS. A first index frees nothing, so this stays
/// quiet until a re-index has actually churned — and the absolute floor keeps it quiet
/// for a small catalog, where a large *fraction* is still not worth a rewrite.
///
/// Advisory, not automatic: compaction rewrites the whole file and transiently needs
/// twice the disk, which is not something to do behind the user's back.
fn report_reclaimable_space(db: &BidsDb, output: &str) {
    const MIN_FREE_FRACTION: f64 = 0.20;
    const MIN_FREE_MB: f64 = 64.0;

    let Ok((total, free)) = bidslake::compact::free_block_ratio(&db.conn) else {
        return;
    };
    if total == 0 {
        return;
    }
    let block_mb = 0.25; // DuckDB's 256 KiB default
    let free_mb = free as f64 * block_mb;
    if (free as f64 / total as f64) < MIN_FREE_FRACTION || free_mb < MIN_FREE_MB {
        return;
    }
    println!(
        "Note: {free_mb:.0} MB of {output} ({:.0}%) is free blocks left by re-indexing. \
         DuckDB does not return them to the OS; reclaim with `bidslake compact -d {output}`.",
        100.0 * free as f64 / total as f64,
    );
}

/// Report, for a dry run, how each tabular file was routed — a count by disposition
/// plus the list of `skipped` files (the ones an overlay could bring in).
fn print_routing_summary(db: &BidsDb) -> Result<()> {
    println!("\n=== dry run: tabular routing ===");
    let mut stmt = db.conn.prepare(
        "SELECT status, count(*) FROM file_registry \
             WHERE status IS NOT NULL GROUP BY status ORDER BY status",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (status, n) = row?;
        println!("  {status}: {n}");
    }

    let mut stmt = db.conn.prepare(
        "SELECT file_path FROM file_registry WHERE status = 'skipped' ORDER BY file_path",
    )?;
    let skipped: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    if skipped.is_empty() {
        println!("\nNo skipped tabular files.");
    } else {
        println!("\nSkipped tabular files (an overlay could capture these):");
        for f in &skipped {
            println!("  {f}");
        }
    }
    Ok(())
}

/// Every `main`-schema table's `(column, duckdb_type)` in ordinal order, read from a
/// throwaway in-memory database built via the real `create_tables` path (so it
/// includes the generated virtual columns).
fn introspect_schema(schema: &Schema) -> Result<BTreeMap<String, Vec<(String, String)>>> {
    let db = BidsDb::new(":memory:")?;
    db.create_tables(schema)?;
    let mut out: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut stmt = db.conn.prepare(
        "SELECT table_name, column_name, data_type FROM information_schema.columns \
         WHERE table_schema = 'main' ORDER BY table_name, ordinal_position",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (table, col, ty) = row?;
        out.entry(table).or_default().push((col, ty));
    }
    Ok(out)
}

/// Print the full effective schema: every table and its columns.
fn print_schema(schema: &Schema) -> Result<()> {
    for (table, columns) in &introspect_schema(schema)? {
        println!("{table}");
        for (col, ty) in columns {
            println!("  {col} {ty}");
        }
        println!();
    }
    Ok(())
}

/// Print only what the overlays add versus the base schema: new tables (with their
/// columns), and — grouped so a uniform effect like a new entity's generated columns
/// is reported once — the new columns on existing tables. The internal `bidslake_*`
/// provenance tables are omitted (they are not part of the augmented catalog surface).
fn print_schema_diff(base: &Schema, augmented: &Schema) -> Result<()> {
    let base_cols = introspect_schema(base)?;
    let aug_cols = introspect_schema(augmented)?;
    let is_internal = |table: &str| table.starts_with("bidslake_");

    let mut new_tables: Vec<(&String, &Vec<(String, String)>)> = Vec::new();
    // Group existing tables by the exact set of columns they gained, so "+from/to/mode
    // on every file-based table" prints once instead of dozens of times.
    let mut additions: BTreeMap<Vec<(String, String)>, Vec<String>> = BTreeMap::new();

    for (table, columns) in &aug_cols {
        if is_internal(table) {
            continue;
        }
        match base_cols.get(table) {
            None => new_tables.push((table, columns)),
            Some(base_table) => {
                let existing: HashSet<&str> = base_table.iter().map(|(c, _)| c.as_str()).collect();
                let added: Vec<(String, String)> = columns
                    .iter()
                    .filter(|(c, _)| !existing.contains(c.as_str()))
                    .cloned()
                    .collect();
                if !added.is_empty() {
                    additions.entry(added).or_default().push(table.clone());
                }
            }
        }
    }

    if new_tables.is_empty() && additions.is_empty() {
        println!("No schema changes (no overlays supplied, or they add nothing new).");
        return Ok(());
    }

    for (table, columns) in &new_tables {
        println!("+ new table {table}");
        for (col, ty) in *columns {
            println!("    {col} {ty}");
        }
        println!();
    }
    for (added, mut tables) in additions {
        tables.sort();
        let cols = added
            .iter()
            .map(|(c, ty)| format!("{c} {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("+ columns [{cols}]");
        println!("    on {} tables: {}", tables.len(), tables.join(", "));
        println!();
    }
    Ok(())
}
