//! Thin wrapper over the DuckDB connection.
//!
//! [`BidsDb`] owns the `duckdb::Connection` and exposes the write primitives the
//! ingestion pipeline uses. Row shaping and SQL generation for these methods live
//! in [`crate::schema`]; this module just routes calls to it and shapes the rows of
//! the **static** tables itself ([`BidsDb::append_file_associations`],
//! [`BidsDb::append_bvals`], [`BidsDb::append_bvecs`]), whose DDL is hand-written and
//! so unknown to the schema.
//!
//! Rows in bulk go straight into their table, through DuckDB's Appender. It takes no row whose
//! primary key the table already has, and none is in the way: a re-index clears the rows of the
//! files it found before it writes any ([`BidsDb::clear_files`]). `file_registry` is the exception.
//! Its rows cannot be cleared while others reference them, so a re-index replaces them
//! ([`BidsDb::replace_registry_rows`]).
//!
//! Note that the tabular ingest in [`crate::bids`] (and the driver in `main`) also
//! execute their own hand-built SQL directly against the public [`BidsDb::conn`] —
//! the batched `read_csv` inserts and count-back `SELECT`s — by design; this module
//! deliberately does not gate every statement.

use crate::links::Identity;
use crate::schema::dynamic::{quote_ident, sql_lit};
use crate::schema::{self, Schema};
use anyhow::{Context as _, Result};
use duckdb::{Connection, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use uuid::Uuid;

/// A [`duckdb::Error`] as a *leaf* [`anyhow::Error`], discarding its `source()`.
///
/// `duckdb::Error`'s own `Display` is the complete diagnostic — the error class, the
/// constraint or column at fault, and DuckDB's own suggestion. Its source is the raw FFI
/// code, whose `Display` is the constant `Error code 1: Unknown error code`, so any
/// rendering that walks the chain (`{:#}`, which is what `main` prints and what the Python
/// bindings return) appends that to every message:
///
/// ```text
/// flushing 2 rows appended to sidecars: Failed to append: PRIMARY KEY or UNIQUE constraint
/// violation: duplicate key "…": Error code 1: Unknown error code  <- always
/// ```
///
/// Re-wrapping the message as a fresh error truncates the chain where it stops being worth
/// reading. Mirrors `duck` in `bidslake-py`, for the same reason and with the same effect.
pub(crate) fn duck(e: duckdb::Error) -> anyhow::Error {
    anyhow::anyhow!("{e}")
}

/// Which errors abort the explicit transaction they happen in: DuckDB's
/// `default_transaction_invalidation_policy`, set on every connection
/// [`BidsDb::open_with_temp_dir`] opens.
///
/// DuckDB 2.0 made *every* error abort its transaction (`ALL_ERRORS_INVALIDATE_TRANSACTION`).
/// Through 1.5 a parser, binder or catalog error failed only its own statement, and the ingest
/// is built on that: it runs as one transaction (`main` opens it, and so do the test helpers)
/// and logs and skips a handful of per-file failures rather than abandoning the dataset. A
/// reader naming a table the schema does not declare is the documented one
/// ([`crate::readers::ReaderRows::table`]) — a catalog error. Under 2.0's default the first of
/// them rolls back the whole run, and the commit reports only that the transaction aborted.
///
/// `SYNTACTIC_ERRORS_DO_NOT_INVALIDATE` is the 1.5 rule again, exactly. An error raised while a
/// statement runs — IO, conversion, constraint — still poisons the transaction, as it always
/// did, which is why each `read_csv` is pre-flighted on a separate connection.
const TRANSACTION_INVALIDATION_POLICY: &str = "SYNTACTIC_ERRORS_DO_NOT_INVALIDATE";

/// Lowercase-hex SHA-256 of `bytes` (overlay provenance digests in `stamp_schema`).
fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// What bidslake did with a file — the `status` column of `file_registry`. A closed set as a
/// type, not a `&str`, so a typo cannot silently corrupt the tabular-coverage invariant this
/// column backs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabularStatus {
    /// Its rows are in a data table, joinable on `file_id`.
    Ingested,
    /// A compressed continuous recording deliberately left on disk, contents unread.
    OnDisk,
    /// A tabular file the BIDS schema does not describe, so nothing routed it.
    Skipped,
    /// A failure dropped this file's rows for the run: it could not be read, its batch `INSERT`
    /// failed, or — for a recording, whose column names come from another file — there are not as
    /// many names as columns.
    Failed,
}

impl TabularStatus {
    /// The literal stored in the `status` column.
    pub fn as_str(self) -> &'static str {
        match self {
            TabularStatus::Ingested => "ingested",
            TabularStatus::OnDisk => "on_disk",
            TabularStatus::Skipped => "skipped",
            TabularStatus::Failed => "failed",
        }
    }
}

/// A cross-reference between two files derived at ingest (e.g. an fmap's
/// `IntendedFor`). Written to the `file_associations` table.
#[derive(Debug, Clone)]
pub struct FileAssociation {
    /// The `bids::file_id` of the file the edge starts from — the *data* file whose
    /// `meta.associations` were resolved, or the file whose sidecar named an `IntendedFor`
    /// target. Never optional: only files the walk saw can be sources, so the id always
    /// resolves.
    pub source_file_id: Uuid,
    /// `None` when the target names a file this dataset does not ship — a dangling
    /// `IntendedFor`. Kept rather than dropped (see the table's DDL), which is why the
    /// path below travels alongside the id.
    pub target_file_id: Option<Uuid>,
    /// The target's dataset-relative path, already normalized — an `IntendedFor` written as a
    /// BIDS URI or as a subject-relative path arrives here resolved against the declaring
    /// file, and one naming *another* dataset never arrives at all.
    ///
    /// Stored even when [`Self::target_file_id`] is `None`, where it is the only record of
    /// what was pointed at, which is why it and not the target id is the third column of the
    /// table's primary key.
    pub target_file_path: String,
    /// Which relation this edge is, stored as `association_type`: a `meta.associations` key
    /// from the BIDS schema (`events`, `bval`, `channels`, …) for a structural association,
    /// or, for an `IntendedFor`, the declaring file's datatype — `fmap` becomes `fieldmap`,
    /// any other datatype is used verbatim, and a file outside a datatype directory falls
    /// back to `intended_for`.
    ///
    /// It is also what a `describes` view filters on to pick its edges (ADR 0003), so a table
    /// policy naming an association this column never carries yields a view that is simply
    /// empty.
    pub assoc_type: String,
}

/// A table in which each row belongs to one file.
struct FileTable {
    name: String,
    /// The column that holds that file's `file_id`.
    file_column: &'static str,
}

impl FileTable {
    /// A query for the file that each row belongs to, with the name of the table beside it.
    fn files(&self) -> String {
        format!(
            "SELECT {} AS table_name, {} AS file_id FROM {}",
            sql_lit(&self.name),
            self.file_column,
            quote_ident(&self.name)
        )
    }

    /// The condition for a row to belong to a file that is indexed again.
    fn is_reindexed(&self) -> String {
        format!(
            "{} IN (SELECT file_id FROM reindexed_files)",
            self.file_column
        )
    }
}

/// The tables that [`BidsDb::clear_files`] took rows out of. [`BidsDb::rows_not_replaced`] looks
/// at them again once the run has written its own rows.
pub struct ClearedTables(Vec<FileTable>);

/// Rows of one table that a re-index removed without writing any for the same files again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedRows {
    /// The table they were in.
    pub table: String,
    /// How many rows were removed.
    pub rows: i64,
    /// How many files they belonged to. None of these files has a row in the table any more.
    /// Zero for rows that never came from a file, which are an adapter's descriptions of `desc`
    /// labels ([`BidsDb::replace_adapter_descriptions`]).
    pub files: i64,
}

/// Owns the DuckDB connection bidslake writes to and queries.
pub struct BidsDb {
    /// The open DuckDB connection, public deliberately.
    ///
    /// The ingest in [`crate::bids`] and the CLI both run SQL this type has no method for —
    /// the batched `read_csv` inserts, the count-back `SELECT`s — and this module does not try
    /// to gate every statement, so the connection is part of the API. What a caller gets is a
    /// connection the constructors have already configured:
    /// [`BidsDb::open_with_temp_dir`] has pointed its spill directory somewhere local, and
    /// restored the rule that lets a per-file failure inside the ingest's one transaction
    /// leave the rest of it standing.
    ///
    /// One connection, never a pool. `duckdb::Connection` is `Send` but not `Sync`, so a
    /// `BidsDb` is used from one place at a time; the concurrency in an ingest is in reading
    /// files, not in writing rows.
    pub conn: Connection,
}

impl BidsDb {
    /// Open (or create) the database at `path`. Use `":memory:"` for a transient
    /// in-memory database.
    pub fn new(path: &str) -> Result<Self> {
        Self::open_with_temp_dir(path, None)
    }

    /// Open the database and point DuckDB's spill directory at `temp_dir` (or the
    /// platform temp directory when `None`).
    ///
    /// Worth being explicit about: DuckDB spills to a `.tmp` directory *beside the
    /// database file* by default, and a large ingest does spill — wide `sidecars`
    /// rows and multi-file `read_csv` batches both exceed the memory limit. When the
    /// catalog lives on a network filesystem, that turns a spill into random remote
    /// I/O. The default here keeps it on local disk regardless of where `--output`
    /// points.
    ///
    /// It also restores DuckDB 1.5's rule for which errors abort a transaction, which the
    /// single-transaction ingest depends on — see `TRANSACTION_INVALIDATION_POLICY`.
    pub fn open_with_temp_dir(path: &str, temp_dir: Option<&std::path::Path>) -> Result<Self> {
        let conn = Connection::open(path)?;
        let temp_dir = temp_dir
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        conn.execute(
            &format!(
                "SET temp_directory = {}",
                sql_lit(&temp_dir.display().to_string())
            ),
            [],
        )?;
        conn.execute(
            &format!(
                "SET default_transaction_invalidation_policy = '{TRANSACTION_INVALIDATION_POLICY}'"
            ),
            [],
        )?;
        Ok(Self { conn })
    }

    /// Create every table: the schema-generated ones ([`Schema::create_tables_sql`])
    /// plus the static `bvals`/`bvecs`, `file_associations`, and cross-dataset
    /// `dataset_links`/`dataset_identity` tables, then every view.
    ///
    /// Tables first — all of them — because a view may select from a static table just as
    /// easily as from a generated one, and `diffusion` selects from two *generated* views
    /// (ADR 0003), so it comes last of all.
    ///
    /// Creates nothing and returns `Err` when an existing catalog's `file_registry` lacks a
    /// *physical* column this run would write — in practice the `projected` column a term map
    /// needs — because `IF NOT EXISTS` would otherwise drop the difference in silence. The
    /// concept columns are not covered: they are select items of the `all_files` view, which
    /// is emitted `CREATE OR REPLACE`, so a wider run simply redefines them. See
    /// `check_registry_shape`, and the narrowing caveat ADR 0006 records as open.
    pub fn create_tables(&self, schema: &Schema) -> Result<()> {
        self.check_registry_shape(schema)?;
        // Tables first — all of them — then every view, because a view may select from a
        // static table (`bvals` through `file_associations`) just as easily as from a
        // generated one (`all_files` from `file_registry`). See `create_views_sql`.
        for sql in schema.create_tables_sql() {
            self.conn.execute(&sql, [])?;
        }
        // Static tables: the gradient payloads and file associations.
        self.conn.execute(schema::CREATE_BVALS_TABLE, [])?;
        self.conn.execute(schema::CREATE_BVECS_TABLE, [])?;
        self.conn
            .execute(schema::CREATE_FILE_ASSOCIATIONS_TABLE, [])?;
        self.conn
            .execute(schema::CREATE_TABULAR_UNDECLARED_COLUMNS_TABLE, [])?;
        // The ingest roots a dataset was built from (see docs/adr/0005).
        self.conn.execute(schema::CREATE_DATASET_ROOTS_TABLE, [])?;
        // `CREATE TABLE IF NOT EXISTS` leaves an already-existing table alone, so a catalog
        // built before docs/adr/0007 keeps a two-column `dataset_roots` and every read of
        // `tenure` fails on it. Adding the column here is the same courtesy `link init`
        // extends — an old catalog gains the concept without a re-index — and the default
        // is the honest answer for a root indexed before tenure existed: `attached`.
        self.conn
            .execute(schema::ADD_DATASET_ROOTS_TENURE, [])
            .context("adding dataset_roots.tenure to an existing catalog")?;
        // Cross-dataset links (see docs/adr/0003).
        self.create_link_tables()?;

        // `descriptions` got its `dataset_id` later than the rest of its columns. Checked first,
        // because filling it in for the rows that a catalog has is needed only once.
        if schema.has_table(schema::DESCRIPTIONS_TABLE)
            && !self.has_column(schema::DESCRIPTIONS_TABLE, "dataset_id")?
        {
            self.conn
                .execute_batch(schema::ADD_DESCRIPTIONS_DATASET_ID)
                .map_err(duck)
                .context("adding descriptions.dataset_id to an existing catalog")?;
        }

        // The columns for time zones came later than their tables too. A row that is there already
        // gets its time zone when its file is indexed again, because only the file has it.
        for sql in schema.add_timezone_columns_sql() {
            self.conn
                .execute(&sql, [])
                .with_context(|| format!("bringing an existing catalog up to date: {sql}"))?;
        }

        for sql in schema.create_views_sql(&self.table_names()?) {
            self.conn.execute(&sql, [])?;
        }
        // The two query-time views over `dataset_links` — provenance and naming
        // respectively (docs/adr/0003) — and `diffusion`, which composes the two generated
        // gradient views and so must follow them (docs/adr/0003).
        self.conn
            .execute(schema::CREATE_DATASET_RELATIONS_VIEW, [])?;
        self.conn
            .execute(schema::CREATE_DATASET_LINK_TARGETS_VIEW, [])?;
        self.conn.execute(schema::CREATE_DIFFUSION_VIEW, [])?;
        self.stamp_meta(schema)?;
        self.stamp_schema(schema)?;
        Ok(())
    }

    /// Refuse to index into a catalog whose file registry does not match this run's shape —
    /// narrower than the run needs, or wider than the run writes.
    ///
    /// Tables are created `IF NOT EXISTS`, so `file_registry` keeps the shape the *first*
    /// run gave it — while datasets are meant to accumulate across runs (ADR 0002). A
    /// second run needing a physical column the registry lacks would drop it silently. A
    /// column the *catalog* has that this run does not write — a registry written by an
    /// older bidslake (the removed `kind`), or one written with adapters this run does not
    /// name (`projected`) — would be NULL for the files of this run, as if there were nothing
    /// to say of them. Both directions are refused here, up front.
    ///
    /// Only the *physical* shape is frozen. The BIDS-concept columns are select items
    /// of the `all_files` view, emitted `CREATE OR REPLACE`, so a wider run redefines them
    /// retroactively for rows already stored and needs no refusal (ADR 0006).
    ///
    /// The remedy for `projected` (either direction) is that the adapter set describes the
    /// **catalog**, not the dataset being added: name every adapter the catalog uses on
    /// every run, or index into a fresh one. For any other extra column the catalog
    /// predates this bidslake's registry shape, and the remedy is to re-index into a new
    /// catalog.
    fn check_registry_shape(&self, schema: &Schema) -> Result<()> {
        let exists: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM duckdb_tables() WHERE table_name = 'file_registry'",
            [],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Ok(()); // fresh catalog; the DDL below defines the shape
        }
        let mut stmt = self.conn.prepare(
            "SELECT column_name FROM information_schema.columns WHERE table_name = 'file_registry'",
        )?;
        let have: std::collections::HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(|r| r.ok())
            .collect();
        let want = schema.write_columns("file_registry").unwrap_or_default();
        let missing: Vec<String> = want
            .iter()
            .filter(|c| !have.contains(*c))
            .cloned()
            .collect();
        if !missing.is_empty() {
            anyhow::bail!(
                "this catalog's `file_registry` has no column for {}, so what this run would \
                 record there is dropped. Tables are created only if absent, so the registry \
                 keeps the shape of the run that created it. The adapter set describes the \
                 catalog rather than one dataset: pass every adapter this catalog uses on \
                 every index run (the order of the runs then does not matter), or index into \
                 a new catalog.",
                missing.join(", ")
            )
        }
        let want: std::collections::HashSet<&String> = want.iter().collect();
        let mut extra: Vec<&String> = have.iter().filter(|c| !want.contains(c)).collect();
        if !extra.is_empty() {
            extra.sort();
            // `projected` extra means the catalog was built WITH adapters and this run names
            // none (or fewer).
            if extra.len() == 1 && extra[0] == "projected" {
                anyhow::bail!(
                    "this catalog's `file_registry` carries `projected`, which a run without \
                     a term map does not write. The adapter set describes the catalog rather \
                     than one dataset: pass every adapter this catalog uses on every index \
                     run (the order of the runs does not matter), or index into a new catalog."
                )
            }
            anyhow::bail!(
                "this catalog's `file_registry` carries {}, which this bidslake does not \
                 write — the catalog was built by an older release with a different registry \
                 shape. Re-index into a new catalog.",
                extra
                    .iter()
                    .map(|c| format!("`{c}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
        Ok(())
    }

    /// Record which BIDS schema version (and bidslake build) produced this
    /// catalog, in a one-row `bidslake_meta` table. Downstream readers (notably
    /// the Python query package) compare this to what they were generated
    /// against, so a version mismatch is *detectable* rather than guessed —
    /// they then fall back to runtime column introspection. Idempotent across
    /// re-indexing: the row is inserted only if the table is empty.
    fn stamp_meta(&self, schema: &Schema) -> Result<()> {
        let raw = schema.raw();
        let schema_version = raw
            .get("schema_version")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let bids_version = raw
            .get("bids_version")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS bidslake_meta (\
             schema_version TEXT, bids_version TEXT, bidslake_version TEXT)",
            [],
        )?;
        self.conn.execute(
            "INSERT INTO bidslake_meta (schema_version, bids_version, bidslake_version) \
             SELECT ?, ?, ? WHERE NOT EXISTS (SELECT 1 FROM bidslake_meta)",
            params![schema_version, bids_version, crate::BUILD],
        )?;
        Ok(())
    }

    /// Embed the effective schema so every database is self-describing: the Python
    /// query side and the `--from-db` stubgen recover the exact schema the catalog was
    /// built from without re-passing anything. When overlays were applied, their
    /// provenance is also recorded (in `bidslake_overlays`, and as `overlay_digest`).
    /// `bidslake_meta.schema_version` still holds the base version. Idempotent.
    fn stamp_schema(&self, schema: &Schema) -> Result<()> {
        let raw = schema.raw();
        let base_schema_version = raw
            .get("schema_version")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let effective_schema = serde_json::to_string(raw).unwrap_or_default();
        let overlays = schema.overlays();
        let overlay_digest: Option<String> = (!overlays.is_empty()).then(|| {
            let contents: Vec<&Value> = overlays.iter().map(|o| &o.content).collect();
            sha256_hex(&serde_json::to_vec(&contents).unwrap_or_default())
        });

        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS bidslake_schema (\
             base_schema_version TEXT, effective_schema JSON, overlay_digest TEXT)",
            [],
        )?;
        // Replaced, not inserted-if-absent. The stamp describes *this catalog's* effective
        // schema, and the tables it describes are created `IF NOT EXISTS` — so indexing one
        // root plainly and a second with `--adapter fmriprep` leaves the catalog physically
        // holding `fmriprep_confounds` while a first-run-only stamp still reports base-only
        // and a NULL `overlay_digest`. Freezing it made the self-description a lie in exactly
        // the case it exists to answer.
        //
        // What this records is the *most recent* run's schema, which is a superset of the
        // catalog's tables only when each run's overlay set includes the last one's. A stamp
        // that unioned every run's schema would be strictly better and is not what this is;
        // `check_registry_shape` remains the check that the tables themselves agree.
        self.conn.execute("DELETE FROM bidslake_schema", [])?;
        self.conn.execute(
            "INSERT INTO bidslake_schema (base_schema_version, effective_schema, overlay_digest) \
             VALUES (?, ?, ?)",
            params![base_schema_version, effective_schema, overlay_digest],
        )?;

        // Cleared before the empty check so a run with no overlays drops the rows an earlier
        // run left, rather than leaving them to describe a schema no longer in force — but
        // only if the table is already there. A catalog indexed without overlays must not
        // grow one (`test_overlay::without_overlay_confounds_is_skipped`).
        if self.table_exists("bidslake_overlays")? {
            self.conn.execute("DELETE FROM bidslake_overlays", [])?;
        }
        if overlays.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS bidslake_overlays (\
             idx INTEGER, source TEXT, sha256 TEXT, content JSON)",
            [],
        )?;
        for (i, overlay) in overlays.iter().enumerate() {
            let content = serde_json::to_string(&overlay.content).unwrap_or_default();
            let sha = sha256_hex(content.as_bytes());
            self.conn.execute(
                "INSERT INTO bidslake_overlays (idx, source, sha256, content) \
                 VALUES (?, ?, ?, ?)",
                params![i as i32, &overlay.source, sha, content],
            )?;
        }
        Ok(())
    }

    /// The names of the tables this catalog has, whichever run made them.
    fn table_names(&self) -> Result<HashSet<String>> {
        self.conn
            .prepare("SELECT table_name FROM duckdb_tables()")?
            .query_map([], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()
            .map_err(duck)
            .context("listing the tables of the catalog")
    }

    /// Whether `table` exists in this catalog. Used by the provenance stamps, which must
    /// clear a stale row set without bringing a table into being for a catalog that has none.
    fn table_exists(&self, table: &str) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM duckdb_tables() WHERE table_name = ?",
            params![table],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// Record provenance rows (`idx`, `source`, `sha256`, `content`) in a `bidslake_<kind>`
    /// table so the catalog stays self-describing. No-op when empty; a re-index replaces the
    /// previous run's rows rather than keeping them. `table` is a fixed internal name.
    fn stamp_provenance(&self, table: &str, items: &[(String, Value)]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            &format!(
                "CREATE TABLE IF NOT EXISTS {table} \
                 (idx INTEGER, source TEXT, sha256 TEXT, content JSON)"
            ),
            [],
        )?;
        // Replaced rather than inserted-if-the-idx-is-absent, for the reason `stamp_schema`
        // gives: a stamp frozen at the first run describes a catalog that no longer exists.
        // Clearing by table (not by idx) also drops a trailing entry when a later run applies
        // fewer items than an earlier one.
        self.conn.execute(&format!("DELETE FROM {table}"), [])?;
        for (i, (source, content)) in items.iter().enumerate() {
            let content_str = serde_json::to_string(content).unwrap_or_default();
            let sha = sha256_hex(content_str.as_bytes());
            self.conn.execute(
                &format!("INSERT INTO {table} (idx, source, sha256, content) VALUES (?, ?, ?, ?)"),
                params![i as i32, source, sha, content_str],
            )?;
        }
        Ok(())
    }

    /// Record the applied term maps (`bidslake_term_maps`), for a self-describing catalog.
    pub fn stamp_term_maps(&self, term_maps: &[(String, Value)]) -> Result<()> {
        self.stamp_provenance("bidslake_term_maps", term_maps)
    }

    /// Record the applied ingestion fragments (`bidslake_ingestion`).
    pub fn stamp_ingestion(&self, ingestion: &[(String, Value)]) -> Result<()> {
        self.stamp_provenance("bidslake_ingestion", ingestion)
    }

    /// Record what bidslake did with a file, on its registry row. Backs the tabular-data
    /// invariant, which is now a question the manifest answers on its own.
    ///
    /// An `UPDATE` rather than an upsert: the row already exists — the files of a part are
    /// registered before the status of any of them is recorded here — so an insert could only
    /// create a duplicate under a second id or mask a file that was never registered. A status
    /// for an unknown file updates nothing, which is the honest outcome.
    ///
    /// Replaces the former `tabular_files` table, whose `table_name`/`n_rows` are dropped:
    /// which table a file's rows landed in is recoverable by joining that table on `file_id`.
    pub fn record_file_status(&self, file_id: Uuid, status: TabularStatus) -> Result<()> {
        self.record_file_statuses(std::slice::from_ref(&file_id), status)
    }

    /// [`Self::record_file_status`] for a whole batch, in one statement.
    ///
    /// One statement per *file* is what this replaces, and it was the single largest cost in
    /// a raw-BIDS ingest — 64% of a 64k-file run, measured. Two things stack up per
    /// execution, and batching removes both at once:
    ///
    /// * `prepare_cached` does not help. The catalog keeps changing inside the ingest's open
    ///   transaction, so DuckDB invalidates the cached plan and `RebindPreparedStatement`
    ///   re-runs the binder and the optimizer on every single execution.
    /// * The predicate does not use the primary key. Profiles show `file_id = ?` resolving to
    ///   a scan that filters 128-bit UUIDs column-segment by column-segment, so the cost of
    ///   one update is proportional to the size of `file_registry` — making the pass
    ///   quadratic in a dataset that is mostly tabular files.
    ///
    /// The scan does not go away here; it is amortized. One statement per batch window turns
    /// `files × registry_rows` into `windows × registry_rows`.
    ///
    /// Literals rather than bound parameters because the list is variadic, and `sql_uuid_lit`
    /// renders a `Uuid` whose spelling has nothing for escaping to do.
    pub fn record_file_statuses(&self, file_ids: &[Uuid], status: TabularStatus) -> Result<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let id_list = file_ids
            .iter()
            .map(|id| schema::dynamic::sql_uuid_lit(*id))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE file_registry SET status = {} WHERE file_id IN ({id_list})",
            schema::dynamic::sql_lit(status.as_str())
        );
        self.conn.execute(&sql, []).with_context(|| {
            format!(
                "recording {} file(s) as {}",
                file_ids.len(),
                status.as_str()
            )
        })?;
        Ok(())
    }

    /// Record the column names a `undeclared: catalog` table saw but does not declare
    /// (`tabular_undeclared_columns`). Idempotent, and deduped by the table's primary
    /// key, so re-indexing and repeated headers both collapse to one row per name.
    pub fn record_undeclared_columns(&self, table: &str, names: &[String]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare_cached(
            "INSERT OR IGNORE INTO tabular_undeclared_columns (table_name, name) VALUES (?, ?)",
        )?;
        for name in names {
            stmt.execute(params![table, name])?;
        }
        Ok(())
    }

    /// Every ingest root registered for `dataset_id`.
    ///
    /// Empty for a dataset not yet in the catalog, which is how
    /// [`BidsParser::resolve_root`](crate::bids::BidsParser) tells a first ingest from one
    /// adding a root to an existing dataset. Ordered so an error message listing them
    /// reads the same way twice.
    pub fn dataset_roots(&self, dataset_id: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT root_uri FROM dataset_roots WHERE dataset_id = ? ORDER BY root_uri",
        )?;
        // `duckdb::Result`, not the crate's `Result` (now anyhow's): the iterator yields
        // the driver's error type, and collecting it needs that spelled out.
        let rows = stmt
            .query_map(params![dataset_id], |r| r.get(0))?
            .collect::<duckdb::Result<Vec<_>>>()
            .map_err(duck)
            .with_context(|| format!("reading dataset_roots for {dataset_id}"))?;
        Ok(rows)
    }

    /// Bind one ingest root to a dataset (`dataset_roots`), at the tenure this run asserts.
    ///
    /// Re-indexing the same root is a no-op rather than a primary-key violation, and
    /// deliberately **not** a plain `INSERT OR REPLACE`: `--managed` is an assertion, and its
    /// absence on a later run is not a retraction. So asserting `Managed` upserts, while the
    /// default leaves an existing row's tenure alone — otherwise every routine re-index would
    /// silently demote a managed root and quietly withdraw the authority its rows carry
    /// (docs/adr/0007).
    pub fn register_dataset_root(
        &self,
        dataset_id: &str,
        root_uri: &str,
        tenure: schema::Tenure,
    ) -> Result<()> {
        let sql = match tenure {
            schema::Tenure::Managed => {
                "INSERT INTO dataset_roots (dataset_id, root_uri, tenure) \
                 VALUES (?, ?, 'managed') \
                 ON CONFLICT (dataset_id, root_uri) DO UPDATE SET tenure = 'managed'"
            }
            schema::Tenure::Attached => {
                "INSERT INTO dataset_roots (dataset_id, root_uri, tenure) \
                 VALUES (?, ?, 'attached') \
                 ON CONFLICT (dataset_id, root_uri) DO NOTHING"
            }
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        stmt.execute(params![dataset_id, root_uri])?;
        Ok(())
    }

    /// Does `table` carry `column` in *this* catalog?
    ///
    /// Catalogs outlive the schema that built them. A column added to an existing table only
    /// reaches an older file through [`Self::create_tables`], which only `index` runs — so a
    /// read command that assumes the current shape fails with a `Binder Error` against a
    /// catalog whose only fault is predating this build. Asking first is what lets those
    /// commands degrade instead.
    pub fn has_column(&self, table: &str, column: &str) -> Result<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT 1 FROM duckdb_columns() WHERE table_name = ? AND column_name = ? LIMIT 1",
        )?;
        let found = stmt
            .query_map(params![table, column], |_| Ok(()))?
            .next()
            .transpose()
            .map_err(duck)
            .with_context(|| format!("looking for {table}.{column}"))?;
        Ok(found.is_some())
    }

    /// The tenure recorded for one root, or `None` if it is not registered.
    pub fn dataset_root_tenure(
        &self,
        dataset_id: &str,
        root_uri: &str,
    ) -> Result<Option<schema::Tenure>> {
        // Same reason as [`Self::has_column`]'s: an older catalog has no such column, and a
        // root registered before tenure existed promised exactly what `attached` means.
        if !self.has_column("dataset_roots", "tenure")? {
            let known = self.dataset_roots(dataset_id)?;
            return Ok(known
                .iter()
                .any(|uri| uri == root_uri)
                .then_some(schema::Tenure::Attached));
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT tenure FROM dataset_roots WHERE dataset_id = ? AND root_uri = ?",
        )?;
        let mut rows = stmt
            .query_map(params![dataset_id, root_uri], |r| r.get::<_, String>(0))?
            .collect::<duckdb::Result<Vec<_>>>()
            .map_err(duck)
            .with_context(|| format!("reading tenure for {root_uri}"))?;
        Ok(match rows.pop().as_deref() {
            Some("managed") => Some(schema::Tenure::Managed),
            Some(_) => Some(schema::Tenure::Attached),
            None => None,
        })
    }

    /// Create `dataset_links` and `dataset_identity`, and give those of an older catalog their
    /// `root_uri`.
    ///
    /// The column is part of the primary key, which DuckDB cannot change, so the rows move to a
    /// new table. What a description declared held for the whole dataset there, so each of its
    /// roots gets a copy, until a run of that root replaces it. Call this inside a transaction:
    /// between two of its statements, the links that the user added are not in `dataset_links`.
    pub fn create_link_tables(&self) -> Result<()> {
        for (table, create, declared) in [
            (
                "dataset_links",
                schema::CREATE_DATASET_LINKS_TABLE,
                "link_type IN ('source', 'named')",
            ),
            (
                "dataset_identity",
                schema::CREATE_DATASET_IDENTITY_TABLE,
                "source = 'DatasetDOI'",
            ),
        ] {
            self.conn.execute(create, [])?;
            if !self.has_column(table, "root_uri")? {
                self.conn
                    .execute_batch(&format!(
                        "ALTER TABLE {table} RENAME TO {table}_old; {create} \
                         INSERT INTO {table} BY NAME \
                         SELECT coalesce(r.root_uri, '') AS root_uri, o.* FROM {table}_old o \
                         LEFT JOIN dataset_roots r ON r.dataset_id = o.dataset_id AND {declared}; \
                         DROP TABLE {table}_old;"
                    ))
                    .map_err(duck)
                    .with_context(|| format!("adding {table}.root_uri to an existing catalog"))?;
            }
        }
        Ok(())
    }

    /// Record one cross-dataset link declaration (`dataset_links`), for the root that makes it,
    /// or with an empty `root_uri` for every root of the dataset. `INSERT OR REPLACE` keeps
    /// re-indexing idempotent (see docs/adr/0003).
    pub fn record_dataset_link(
        &self,
        dataset_id: &str,
        root_uri: &str,
        link_type: &str,
        link_name: &str,
        declared_ref: &str,
        identity: &Identity,
    ) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT OR REPLACE INTO dataset_links \
             (dataset_id, root_uri, link_type, link_name, declared_ref, identity, identity_kind, \
              identity_base) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )?;
        stmt.execute(params![
            dataset_id,
            root_uri,
            link_type,
            link_name,
            declared_ref,
            &identity.value,
            identity.kind.as_str(),
            &identity.base
        ])?;
        Ok(())
    }

    /// Record one identity a dataset *is* (`dataset_identity`). `source` is its provenance
    /// (`self`/`DatasetDOI`/`root_uri`), and `root_uri` the root that declares it, empty if none
    /// does. `INSERT OR REPLACE` for idempotent re-indexing.
    pub fn record_dataset_identity(
        &self,
        dataset_id: &str,
        root_uri: &str,
        identity: &Identity,
        source: &str,
    ) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT OR REPLACE INTO dataset_identity \
             (dataset_id, root_uri, identity, identity_kind, source) \
             VALUES (?, ?, ?, ?, ?)",
        )?;
        stmt.execute(params![
            dataset_id,
            root_uri,
            &identity.value,
            identity.kind.as_str(),
            source
        ])?;
        Ok(())
    }

    /// Drop the links and the DOI that the description of one root declared before re-recording
    /// them, so a re-index reflects the current `dataset_description.json`. The other roots of
    /// the dataset keep theirs. Those without a root go too: they are older than the dataset's rows
    /// in `dataset_roots`.
    ///
    /// The cut is *where the statement came from*, not what it says: `source`, `named` and
    /// `DatasetDOI` are read out of `dataset_description.json`, so they must track the file, while
    /// `declared` (`--source-dataset`, `bidslake link add`) and `alias`
    /// (`bidslake link alias`) are the user's and are never cleared here. That is one
    /// column of the 2x2 documented on `CREATE_DATASET_LINKS_TABLE`, which is why `alias`
    /// needs no rule of its own — it is simply not in the list.
    pub fn clear_derived_links(&self, dataset_id: &str, root_uri: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM dataset_links WHERE dataset_id = ? AND root_uri IN ('', ?) \
             AND link_type IN ('source', 'named')",
            params![dataset_id, root_uri],
        )?;
        self.conn.execute(
            "DELETE FROM dataset_identity WHERE dataset_id = ? AND root_uri IN ('', ?) \
             AND source = 'DatasetDOI'",
            params![dataset_id, root_uri],
        )?;
        Ok(())
    }

    /// Insert one row (`data`, a JSON object) into a schema-generated table,
    /// mapping keys to columns via [`Schema::insert`].
    pub fn insert(&self, schema: &Schema, table_name: &str, data: &Value) -> Result<()> {
        schema.insert(&self.conn, table_name, data)?;
        Ok(())
    }

    /// [`Self::insert`] for many rows of one table, in as few statements as possible.
    ///
    /// `INSERT OR IGNORE` rather than the single-row path's `WHERE NOT EXISTS` guard, because
    /// a multi-row `VALUES` list cannot carry a correlated subquery per row. The two mean the
    /// same thing where it matters — a row whose primary key is already present is left alone,
    /// which is what lets the walk emit stub `participants`/`sessions` rows freely without
    /// overwriting the richer ones `participants.tsv` supplies — and `OR IGNORE` additionally
    /// tolerates duplicates *within* the batch, which the guarded form could not see.
    ///
    /// Batched because the single-row path costs a statement per row and, inside the ingest's
    /// open transaction, `prepare_cached` does not help: the catalog keeps changing, so DuckDB
    /// re-binds and re-optimizes on every execution. On a 1,000-subject FreeSurfer tree the
    /// implicit-participant inserts alone were about a fifth of the run.
    ///
    /// Rows are shaped by [`Schema::row_values`], identically to [`Self::insert`], so a batched
    /// write and a row-at-a-time one produce the same table.
    pub fn insert_many_if_absent(
        &self,
        schema: &Schema,
        table_name: &str,
        rows: &[Value],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        // Named, because a run with another overlay may have made the table with a column that this
        // one does not know. It stays NULL.
        let columns: Vec<String> = schema
            .write_columns(table_name)
            .with_context(|| format!("table {table_name} not found in schema"))?
            .iter()
            .map(|column| quote_ident(column))
            .collect();
        // Windowed so one statement's bind list stays a sane size; the row count per window is
        // whatever keeps `rows × columns` in the low tens of thousands.
        let per_window = (32_768 / columns.len().max(1)).clamp(1, 1_000);
        for window in rows.chunks(per_window) {
            let mut params: Vec<Option<duckdb::types::Value>> = Vec::new();
            let mut tuples: Vec<String> = Vec::with_capacity(window.len());
            for row in window {
                let values = schema.row_values(table_name, row)?;
                tuples.push(format!(
                    "({})",
                    std::iter::repeat_n("?", values.len())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                params.extend(values);
            }
            let sql = format!(
                "INSERT OR IGNORE INTO {table_name} ({}) VALUES {}",
                columns.join(", "),
                tuples.join(", ")
            );
            let refs: Vec<&dyn duckdb::ToSql> =
                params.iter().map(|p| p as &dyn duckdb::ToSql).collect();
            self.conn
                .execute(&sql, refs.as_slice())
                .map_err(duck)
                .with_context(|| format!("inserting {} rows into {table_name}", window.len()))?;
        }
        Ok(())
    }

    /// Insert one row, replacing any already under its primary key
    /// ([`Schema::insert_or_replace`]).
    pub fn insert_or_replace(&self, schema: &Schema, table_name: &str, data: &Value) -> Result<()> {
        schema.insert_or_replace(&self.conn, table_name, data)?;
        Ok(())
    }

    /// Remove every row that earlier runs wrote for `file_ids`, whichever table it is in, so
    /// that all the catalog holds of these files is what this run reads from them
    /// (docs/adr/0006 §7).
    ///
    /// A re-index calls this once, with every file it found and before it writes anything.
    /// Clearing only the tables that it writes to is not enough. Which table a file's rows go to
    /// depends on the BIDS schema, the overlays and the code, so a file can leave a table between
    /// two runs, and a file that is skipped now goes to none. It also has to happen for the tables
    /// that are written to: the per-row ones have no primary key, so rows written a second time
    /// would not conflict but double.
    ///
    /// The tables are looked up in the catalog, because the one a file has left may belong to an
    /// overlay that this run was not given. A catalog is also a DuckDB file that people can add
    /// tables of their own to, and a rating per image or a flag per volume must not be deleted for
    /// having a `file_id`. So a table that `schema` does not have is cleared only if it bears the
    /// mark of a table made for an overlay: columns that nobody declared go to its `other_data`,
    /// or else their names are in `tabular_undeclared_columns` (docs/adr/0004). A copy of such
    /// a table that keeps `other_data` bears it too, and is safe only in a schema or a file of its
    /// own.
    ///
    /// What stays:
    ///
    /// - Rows of a file that the walk did not find, because it was deleted or is in `.bidsignore`
    ///   now. `bidslake verify` reports the deleted ones (docs/adr/0007).
    /// - Rows keyed by an entity (`participants`, `samples`, `sessions`). They have no `file_id`,
    ///   so nothing says which file they came from.
    /// - The files' rows in `file_registry`. DuckDB does not let a row go in the transaction that
    ///   deletes the rows referencing it. The run replaces the row of every file that it
    ///   registers, but not that of a file which an `ignore` rule claims now. Its status is
    ///   therefore set to NULL here, or it would go on saying `ingested` about rows that are gone.
    ///
    /// One `DELETE` per table for the whole run, since the per-row tables have no index on
    /// `file_id` and every `DELETE` scans.
    pub fn clear_files(
        &self,
        schema: &Schema,
        file_ids: impl IntoIterator<Item = Uuid>,
    ) -> Result<ClearedTables> {
        // `OR REPLACE` here and below, so that an earlier parse on this connection that stopped
        // half way leaves nothing to trip over.
        self.conn
            .execute_batch("CREATE OR REPLACE TEMP TABLE reindexed_files (file_id UUID)")
            .map_err(duck)
            .context("creating the list of files to clear")?;
        {
            let mut appender = self
                .conn
                .appender("reindexed_files")
                .map_err(duck)
                .context("opening an appender on the list of files to clear")?;
            for id in file_ids {
                // As text, which the Appender casts to `UUID` (see `append_static`).
                appender
                    .append_row(params![id.to_string()])
                    .map_err(duck)
                    .context("listing the files to clear")?;
            }
            appender
                .flush()
                .map_err(duck)
                .context("listing the files to clear")?;
        }

        // How many rows each file has in each table, for `rows_not_replaced`.
        let mut tables = self.file_tables(schema)?;
        let earlier: Vec<String> = tables
            .iter()
            .map(|t| format!("{} WHERE {}", t.files(), t.is_reindexed()))
            .collect();
        self.conn
            .execute_batch(&format!(
                "CREATE OR REPLACE TEMP TABLE reindexed_rows AS \
                 SELECT table_name, file_id, count(*) AS n FROM ({}) GROUP BY ALL",
                earlier.join(" UNION ALL ")
            ))
            .map_err(duck)
            .context("counting the rows that earlier runs wrote for these files")?;
        let filled: HashSet<String> = self
            .conn
            .prepare("SELECT DISTINCT table_name FROM reindexed_rows")?
            .query_map([], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?;
        tables.retain(|t| filled.contains(&t.name));

        for t in &tables {
            self.conn
                .execute(
                    &format!(
                        "DELETE FROM {} WHERE {}",
                        quote_ident(&t.name),
                        t.is_reindexed(),
                    ),
                    [],
                )
                .map_err(duck)
                .with_context(|| format!("clearing earlier rows from {}", t.name))?;
        }
        self.conn
            .execute(
                "UPDATE file_registry SET status = NULL \
                 WHERE status IS NOT NULL AND file_id IN (SELECT file_id FROM reindexed_files)",
                [],
            )
            .map_err(duck)
            .context("clearing earlier file statuses")?;
        Ok(ClearedTables(tables))
    }

    /// The rows that [`Self::clear_files`] removed and that this run has not replaced: those of a
    /// file that has no row in the same table now. Called once the run has written everything.
    pub fn rows_not_replaced(&self, cleared: ClearedTables) -> Result<Vec<RemovedRows>> {
        let ClearedTables(tables) = cleared;
        let mut removed = Vec::new();
        if !tables.is_empty() {
            let now: Vec<String> = tables.iter().map(FileTable::files).collect();
            removed = self
                .conn
                .prepare(&format!(
                    "SELECT table_name, sum(n)::BIGINT, count(*) FROM reindexed_rows \
                     ANTI JOIN ({}) USING (table_name, file_id) \
                     GROUP BY table_name ORDER BY table_name",
                    now.join(" UNION ALL ")
                ))?
                .query_map([], |r| {
                    Ok(RemovedRows {
                        table: r.get(0)?,
                        rows: r.get(1)?,
                        files: r.get(2)?,
                    })
                })?
                .collect::<duckdb::Result<_>>()
                .map_err(duck)
                .context("looking for rows that were not replaced")?;
        }
        self.conn
            .execute_batch("DROP TABLE reindexed_rows; DROP TABLE reindexed_files;")
            .map_err(duck)
            .context("dropping the lists of cleared files and rows")?;
        Ok(removed)
    }

    /// Make the catalog say what an adapter's `desc` labels mean in one dataset: `described` is
    /// each label that the files under `root_uri` have, without its `desc-` prefix, and what it
    /// means. Returns the rows this removed for good.
    ///
    /// They go to the table of the `descriptions.tsv` that BIDS has a dataset explain its labels
    /// in, which a dataset that needs an adapter does not have. So they come from no file: their
    /// `file_id` is NULL, `dataset_id` says what they are about, and [`Self::clear_files`] never
    /// sees them. This replaces them instead. What stays is the description of a label that this
    /// run did not come across and that files under another root of the dataset have.
    ///
    /// Does nothing under a BIDS schema that has no `descriptions.tsv`.
    pub fn replace_adapter_descriptions(
        &self,
        schema: &Schema,
        dataset_id: &str,
        root_uri: &str,
        described: &[(String, String)],
    ) -> Result<Option<RemovedRows>> {
        let table = schema::DESCRIPTIONS_TABLE;
        if !schema.has_table(table) {
            return Ok(None);
        }
        let earlier: Vec<(String, String)> = self
            .conn
            .prepare(&format!(
                "SELECT desc_id, description FROM {table} \
                 WHERE dataset_id = ? AND file_id IS NULL ORDER BY desc_id, description"
            ))?
            .query_map(params![dataset_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()
            .map_err(duck)
            .context("reading the descriptions that adapters gave earlier")?;

        let mut rows: Vec<(String, String)> = described
            .iter()
            .map(|(label, description)| (format!("desc-{label}"), description.clone()))
            .collect();
        if !earlier.is_empty() {
            let found: HashSet<String> = rows.iter().map(|(id, _)| id.clone()).collect();
            let elsewhere: HashSet<String> = self
                .conn
                .prepare(
                    "SELECT DISTINCT 'desc-' || json_extract_string(projected, '$.desc') AS id \
                     FROM file_registry WHERE dataset_id = ? AND root_uri <> ? \
                     AND id IS NOT NULL",
                )?
                .query_map(params![dataset_id, root_uri], |r| r.get(0))?
                .collect::<duckdb::Result<_>>()
                .map_err(duck)
                .context("reading the desc labels of the dataset's other roots")?;
            rows.extend(
                earlier
                    .iter()
                    .filter(|(id, _)| elsewhere.contains(id) && !found.contains(id))
                    .cloned(),
            );
            self.conn
                .execute(
                    &format!("DELETE FROM {table} WHERE dataset_id = ? AND file_id IS NULL"),
                    params![dataset_id],
                )
                .map_err(duck)
                .context("clearing the descriptions that adapters gave earlier")?;
        }
        let values: Vec<Value> = rows
            .iter()
            .map(|(desc_id, description)| {
                serde_json::json!({
                    "dataset_id": dataset_id, "desc_id": desc_id, "description": description,
                })
            })
            .collect();
        self.append_rows(schema, table, &values)?;

        let kept: HashSet<&str> = rows.iter().map(|(id, _)| id.as_str()).collect();
        let removed = earlier
            .iter()
            .filter(|(id, _)| !kept.contains(id.as_str()))
            .count();
        Ok((removed > 0).then(|| RemovedRows {
            table: table.to_string(),
            rows: removed as i64,
            files: 0,
        }))
    }

    /// The tables that [`Self::clear_files`] clears, as it describes them, in name order.
    fn file_tables(&self, schema: &Schema) -> Result<Vec<FileTable>> {
        let mut stmt = self.conn.prepare(
            "SELECT table_name, \
                    bool_or(column_name = 'other_data') \
                    OR table_name IN (SELECT table_name FROM tabular_undeclared_columns) \
             FROM duckdb_tables() \
             JOIN duckdb_columns() USING (database_name, schema_name, table_name) \
             WHERE database_name = current_database() AND schema_name = current_schema() \
               AND table_name <> 'file_registry' \
             GROUP BY table_name HAVING bool_or(column_name = 'file_id') \
             ORDER BY table_name",
        )?;
        let with_file_id: Vec<(String, bool)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()
            .map_err(duck)
            .context("listing the tables that have a file_id")?;
        let mut tables: Vec<FileTable> = with_file_id
            .into_iter()
            .filter(|(name, for_an_overlay)| *for_an_overlay || schema.has_table(name))
            .map(|(name, _)| FileTable {
                name,
                file_column: "file_id",
            })
            .collect();
        // A link between two files is the source's: the run that finds the source writes it.
        tables.push(FileTable {
            name: "file_associations".to_string(),
            file_column: "source_file_id",
        });
        Ok(tables)
    }

    /// Write many rows into a schema-generated table through the DuckDB **Appender**.
    ///
    /// The Appender writes many rows with one statement, so SQL planning is not paid for each. It
    /// also skips the part that actually scales with the table: the `WHERE NOT EXISTS`
    /// primary-key probe that [`Schema::insert`] wraps every row in. That probe costs more the more
    /// rows the table already holds, so it is the row-at-a-time path's real per-row cost. The price
    /// of dropping it is that the caller has to see to it that no two rows have the same key. The
    /// Appender refuses a second one, and the run fails.
    ///
    /// Each row's values are shaped exactly like [`Schema::insert`] via
    /// [`Schema::row_values`], so the result is identical to inserting them one at a time.
    pub fn append_rows(&self, schema: &Schema, table_name: &str, rows: &[Value]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut appender = self.row_appender(schema, table_name)?;
        for row in rows {
            appender.append(row)?;
        }
        appender.finish()
    }

    /// The Appender behind [`Self::append_rows`], for a caller that makes its rows one after the
    /// other and does not want to hold all of them.
    ///
    /// The columns are named to DuckDB's Appender, which otherwise fills a table's columns in the
    /// order they have there. That order belongs to the run that made the table, and a run with
    /// other overlays may have made it with a column that this one does not know.
    pub fn row_appender<'a>(
        &'a self,
        schema: &'a Schema,
        table_name: &'a str,
    ) -> Result<RowAppender<'a>> {
        let columns = schema
            .write_columns(table_name)
            .with_context(|| format!("table {table_name} not found in schema"))?;
        let columns: Vec<&str> = columns.iter().map(String::as_str).collect();
        let appender = self
            .conn
            .appender_with_columns(table_name, &columns)
            .map_err(duck)
            .with_context(|| format!("opening an appender on {table_name}"))?;
        Ok(RowAppender {
            schema,
            table: table_name,
            appender,
            rows: 0,
            pending: 0,
        })
    }

    /// Write the rows of files into `file_registry`. A file that has a row there already gets the new
    /// one in its place. This is how a re-index registers its files.
    ///
    /// The Appender cannot replace a row, and a row-at-a-time `INSERT OR REPLACE` is planned again
    /// for each one. So DuckDB gets many rows as one parameter, a JSON list. They could also go
    /// through a temporary table, but DuckDB holds its rows until the transaction ends, even after it
    /// is dropped. At the end of a run that would be a copy of the whole registry. Deleting the old
    /// rows first, to append the new ones, is not possible: DuckDB checks foreign keys at each
    /// statement, not at commit, so it refuses to delete a row that others reference even if the
    /// next statement would put it back.
    ///
    /// **No two of `rows` may be of the same file, and nothing here checks that.** `INSERT OR REPLACE
    /// … SELECT` does not raise on a duplicate within what it selects. It keeps the first and drops
    /// the rest (`tests/test_bulk_writes.rs` pins this).
    pub fn replace_registry_rows(&self, schema: &Schema, rows: &[Value]) -> Result<()> {
        let columns = schema
            .write_columns("file_registry")
            .context("the schema has no file_registry")?;
        let names: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
        let values: Vec<String> = columns
            .iter()
            .map(|c| format!("value->>{}", sql_lit(c)))
            .collect();
        let sql = format!(
            "INSERT OR REPLACE INTO file_registry ({}) SELECT {} FROM json_each(?)",
            names.join(", "),
            values.join(", ")
        );
        for rows in rows.chunks(REPLACED_ROWS) {
            self.conn
                .execute(&sql, [serde_json::to_string(rows)?])
                .map_err(duck)
                .with_context(|| format!("replacing {} rows of file_registry", rows.len()))?;
        }
        Ok(())
    }

    /// Let go of the contents of files in S3. DuckDB keeps what it has read of them, in case it is
    /// read again, until its memory limit is reached.
    pub fn forget_remote_files(&self) -> Result<()> {
        // There is no other way to empty this cache than to turn it off.
        self.conn
            .execute_batch(
                "SET GLOBAL enable_external_file_cache = false; \
                 SET GLOBAL enable_external_file_cache = true;",
            )
            .map_err(duck)
            .context("emptying DuckDB's cache of remote files")
    }

    /// Write links between files into `file_associations`.
    ///
    /// No two may have the same source, target path and type, which is the table's primary key.
    pub fn append_file_associations(&self, links: &[FileAssociation]) -> Result<()> {
        self.append_static("file_associations", |appender| {
            for link in links {
                appender.append_row(params![
                    link.source_file_id.to_string(),
                    link.target_file_id.map(|id| id.to_string()),
                    &link.target_file_path,
                    &link.assoc_type
                ])?;
            }
            Ok(())
        })
    }

    /// Write every `.bval` file's values, one row per volume, keyed by **that file's** id.
    pub fn append_bvals(&self, files: &[BvalFile<'_>]) -> Result<()> {
        self.append_static("bvals", |appender| {
            for (file_id, bvals) in files {
                let id = file_id.to_string();
                for (i, &b) in bvals.iter().enumerate() {
                    appender.append_row(params![id, i as i64, b])?;
                }
            }
            Ok(())
        })
    }

    /// Write every `.bvec` file's directions, one row per volume, keyed by **that file's** id.
    ///
    /// Each file's three arrays are its three rows and are the same length (`parse_bvec`
    /// rejects a ragged one), so unlike the pre-ADR-0007 writer there is no cross-file
    /// alignment to guess at here: pairing a `.bvec` with a `.bval` is the `diffusion` view's
    /// job, and it does it through the image both are associated with.
    pub fn append_bvecs(&self, files: &[BvecFile<'_>]) -> Result<()> {
        self.append_static("bvecs", |appender| {
            for (file_id, x, y, z) in files {
                let id = file_id.to_string();
                for i in 0..x.len() {
                    appender.append_row(params![id, i as i64, x[i], y[i], z[i]])?;
                }
            }
            Ok(())
        })
    }

    /// Append to one of the **static** tables, whose DDL is hand-written in [`crate::schema`].
    /// They are absent from the schema that [`RowAppender`] shapes its rows by, so `fill` appends
    /// values in the order of the table's columns.
    ///
    /// The Appender casts a value that has another type than its column. An id is handed over as
    /// text for that reason, because duckdb-rs has no UUID value.
    fn append_static(
        &self,
        table_name: &str,
        fill: impl FnOnce(&mut duckdb::Appender<'_>) -> duckdb::Result<()>,
    ) -> Result<()> {
        let mut appender = self
            .conn
            .appender(table_name)
            .map_err(duck)
            .with_context(|| format!("opening an appender on {table_name}"))?;
        fill(&mut appender)
            .and_then(|()| appender.flush())
            .map_err(duck)
            .with_context(|| format!("appending rows to {table_name}"))
    }
}

/// Writes rows into one schema-generated table as they are made. [`BidsDb::row_appender`] opens one.
///
/// [`Self::finish`] has to be called at the end. An error in the last rows goes unnoticed
/// otherwise.
pub struct RowAppender<'a> {
    schema: &'a Schema,
    table: &'a str,
    appender: duckdb::Appender<'a>,
    /// How many rows were appended so far, for the message of one that fails.
    rows: usize,
    /// How many bytes of text the rows have that DuckDB still holds in the appender.
    pending: usize,
}

impl RowAppender<'_> {
    /// Append one row, shaped by [`Schema::row_values`].
    pub fn append(&mut self, row: &Value) -> Result<()> {
        let values = self.schema.row_values(self.table, row)?;
        let refs: Vec<&dyn duckdb::ToSql> =
            values.iter().map(|v| v as &dyn duckdb::ToSql).collect();
        // The row's number, because a bulk write fails on *one* row out of thousands. Without it
        // the message is a bare "Conversion Error", with nothing to look at.
        self.appender
            .append_row(refs.as_slice())
            .map_err(duck)
            .with_context(|| format!("appending row {} to {}", self.rows, self.table))?;
        self.rows += 1;
        self.pending += values.iter().flatten().map(text_bytes).sum::<usize>();
        if self.pending >= APPENDER_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    /// Write what is left. An error in a row can also surface here, such as a key that the table
    /// already has.
    pub fn finish(mut self) -> Result<()> {
        self.flush()
    }

    fn flush(&mut self) -> Result<()> {
        self.pending = 0;
        self.appender
            .flush()
            .map_err(duck)
            .with_context(|| format!("flushing {} rows appended to {}", self.rows, self.table))
    }
}

/// How much text a [`RowAppender`] hands DuckDB before it flushes.
///
/// DuckDB itself flushes an appender after 204,800 rows, however large they are. A row of
/// `sidecars` can hold a megabyte of metadata, and what is in the appender cannot be moved to disk.
const APPENDER_BYTES: usize = 16 << 20;

/// How many rows [`BidsDb::replace_registry_rows`] hands DuckDB at a time.
const REPLACED_ROWS: usize = 5_000;

fn text_bytes(value: &duckdb::types::Value) -> usize {
    match value {
        duckdb::types::Value::Text(text) => text.len(),
        _ => 0,
    }
}

/// One `.bval` file's row of b-values, alongside the id of the gradient file it came from.
/// Borrowed from the parse, so a batch costs no copy of the values.
pub type BvalFile<'a> = (Uuid, &'a [f64]);

/// One `.bvec` file's three direction rows — `x`, `y`, `z` — alongside the id of the gradient
/// file they came from. Borrowed from the parse, so a batch costs no copy of the values.
pub type BvecFile<'a> = (Uuid, &'a [f64], &'a [f64], &'a [f64]);
