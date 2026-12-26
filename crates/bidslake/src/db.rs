//! Thin wrapper over the DuckDB connection.
//!
//! [`BidsDb`] owns the `duckdb::Connection` and exposes the write primitives the
//! ingestion pipeline uses. Row shaping and SQL generation for these methods live
//! in [`crate::schema`]; this module just routes calls to it and shapes the rows of
//! the **static** tables itself ([`BidsDb::upsert_file_associations`],
//! [`BidsDb::upsert_bvals`], [`BidsDb::upsert_bvecs`]), whose DDL is hand-written and
//! so unknown to the schema. All four bulk paths stage through `upsert_staged`.
//!
//! Note that the tabular ingest in [`crate::bids`] (and the driver in `main`) also
//! execute their own hand-built SQL directly against the public [`BidsDb::conn`] —
//! the batched `read_csv` inserts and count-back `SELECT`s — by design; this module
//! deliberately does not gate every statement.

use crate::links::Identity;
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
/// upserting 1 rows into file_registry: moving staged rows into file_registry:
/// Constraint Error: NOT NULL constraint failed: file_registry.file_id
///                                              : Error code 1: Unknown error code  <- always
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
    /// A failure dropped this file's rows for the run: its batch `INSERT` failed, or — for a
    /// `matrix` file, which is read on a separate connection before it is written — DuckDB
    /// could not read it.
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

/// How [`BidsDb::upsert_rows`] replaces a row whose primary key the table already holds.
///
/// Both leave the table holding exactly the staged rows under their keys, and both keep the
/// **first** of two staged rows that share a key (see `BidsDb::upsert_staged`). They differ in
/// what they cost, and in which tables they can be used on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upsert {
    /// One `INSERT OR REPLACE … SELECT`.
    ///
    /// It works on any table with a primary key, including one that a foreign key references.
    /// That is why `file_registry` uses it: DuckDB checks foreign keys at each statement, not
    /// at commit, so deleting a referenced row fails even when the next statement would put it
    /// back. It is also the cheaper choice for a narrow table, because there is one statement
    /// to plan instead of two.
    InsertOrReplace,
    /// `DELETE` every row whose primary key is staged, then a plain `INSERT … SELECT`. For a
    /// wide table that no foreign key references, which today means `sidecars`.
    ///
    /// `INSERT OR REPLACE` gets more expensive as the table gets wider. Its memory can also grow
    /// with the number of worker threads, to about 2 GB at 18 threads on DuckDB 1.5.5 and 2.0.1
    /// alike, depending on the batch. On `sidecars` (about 450 columns), measured on ds000117's
    /// 411 rows with 18 threads and release-built engines, it took about 40 ms on 1.5.5, and
    /// about 130 ms with a 2.2 GB peak on 2.0.1. This strategy took 13 ms on both, and stayed
    /// under 130 MB. On `file_associations`, `bvals` and `bvecs` it is about 1 ms per call
    /// slower, so those tables keep [`Self::InsertOrReplace`].
    ///
    /// The key is the table's own primary key, read from the catalog, so it cannot drift from
    /// the DDL. That matters because a key narrower than the real one would silently collapse
    /// distinct rows into one.
    ///
    /// It is atomic only inside a transaction, and the ingest always runs inside one. Under
    /// autocommit the `DELETE` commits on its own, so a failed `INSERT` leaves the replaced
    /// rows deleted.
    DeleteThenInsert,
}

/// A table in which each row belongs to one file.
struct FileTable {
    name: String,
    /// The column that holds that file's `file_id`.
    file_column: &'static str,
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

/// A query for the rows that the files in `reindexed_files` have in `tables`. It returns the
/// table's name and the file's id once for each row.
fn rows_of_reindexed_files(tables: &[FileTable]) -> String {
    tables
        .iter()
        .map(|t| {
            format!(
                "SELECT {} AS table_name, {file} AS file_id FROM {} \
                 WHERE {file} IN (SELECT file_id FROM reindexed_files)",
                schema::dynamic::sql_lit(&t.name),
                schema::dynamic::quote_ident(&t.name),
                file = t.file_column,
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ")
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
                "SET temp_directory = '{}'",
                temp_dir.display().to_string().replace('\'', "''")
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
        self.conn.execute(schema::CREATE_DATASET_LINKS_TABLE, [])?;
        self.conn
            .execute(schema::CREATE_DATASET_IDENTITY_TABLE, [])?;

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
    /// name (`projected`) — would instead break the staged upsert: its stage is created
    /// `AS SELECT * FROM` the physical table, so the appender feeds one value per column
    /// *this run* writes into a wider stage and errors on the first row, after the whole
    /// walk, naming neither the column nor a remedy. Both directions are refused here,
    /// up front.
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
            // none (or fewer). The run could get as far as the registry write and would then
            // die in the appender (see above), so refuse it with the remedy instead.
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
    /// An `UPDATE` rather than an upsert: the row already exists — the walk registered every
    /// file it saw before any of this ran — so an insert here could only create a duplicate
    /// under a second id or mask a file the walk never registered. A status for an unknown
    /// file updates nothing, which is the honest outcome.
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

    /// Record one cross-dataset link declaration (`dataset_links`). `INSERT OR REPLACE`
    /// keeps re-indexing idempotent (see docs/adr/0003).
    pub fn record_dataset_link(
        &self,
        dataset_id: &str,
        link_type: &str,
        link_name: &str,
        declared_ref: &str,
        identity: &Identity,
    ) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT OR REPLACE INTO dataset_links \
             (dataset_id, link_type, link_name, declared_ref, identity, identity_kind, identity_base) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )?;
        stmt.execute(params![
            dataset_id,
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
    /// (`self`/`DatasetDOI`/`root_uri`). `INSERT OR REPLACE` for idempotent re-indexing.
    pub fn record_dataset_identity(
        &self,
        dataset_id: &str,
        identity: &Identity,
        source: &str,
    ) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT OR REPLACE INTO dataset_identity (dataset_id, identity, identity_kind, source) \
             VALUES (?, ?, ?, ?)",
        )?;
        stmt.execute(params![
            dataset_id,
            &identity.value,
            identity.kind.as_str(),
            source
        ])?;
        Ok(())
    }

    /// Drop a dataset's ingest-derived links and all its identities before re-recording
    /// them, so a re-index reflects the current `dataset_description.json`.
    ///
    /// The cut is *where the statement came from*, not what it says: `source` and `named`
    /// are both read out of `dataset_description.json`, so they must track the file, while
    /// `declared` (`--source-dataset`, `bidslake link add`) and `alias`
    /// (`bidslake link alias`) are the user's and are never cleared here. That is one
    /// column of the 2x2 documented on `CREATE_DATASET_LINKS_TABLE`, which is why `alias`
    /// needs no rule of its own — it is simply not in the list.
    pub fn clear_derived_links(&self, dataset_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM dataset_links WHERE dataset_id = ? AND link_type IN ('source', 'named')",
            params![dataset_id],
        )?;
        self.conn.execute(
            "DELETE FROM dataset_identity WHERE dataset_id = ?",
            params![dataset_id],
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
        // Windowed so one statement's bind list stays a sane size; the row count per window is
        // whatever keeps `rows × columns` in the low tens of thousands.
        let width = schema.row_values(table_name, &rows[0])?.len().max(1);
        let per_window = (32_768 / width).clamp(1, 1_000);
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
                "INSERT OR IGNORE INTO {table_name} VALUES {}",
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
    pub fn clear_files(&self, schema: &Schema, file_ids: &[Uuid]) -> Result<ClearedTables> {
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
                // As text, which the Appender casts to `UUID` (see `upsert_staged`).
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
        self.conn
            .execute_batch(&format!(
                "CREATE OR REPLACE TEMP TABLE reindexed_rows AS \
                 SELECT table_name, file_id, count(*) AS n FROM ({}) GROUP BY ALL",
                rows_of_reindexed_files(&tables)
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
                        "DELETE FROM {} WHERE {} IN (SELECT file_id FROM reindexed_files)",
                        schema::dynamic::quote_ident(&t.name),
                        t.file_column,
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
            removed = self
                .conn
                .prepare(&format!(
                    "SELECT table_name, sum(n)::BIGINT, count(*) FROM reindexed_rows \
                     ANTI JOIN ({}) USING (table_name, file_id) \
                     GROUP BY table_name ORDER BY table_name",
                    rows_of_reindexed_files(&tables)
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

    /// Bulk-insert many rows into a schema-generated table via the DuckDB **Appender**,
    /// used for the two widest tables (`scans`, `sidecars`).
    ///
    /// The Appender writes physical columns directly, skipping both SQL planning and — the
    /// part that actually scales with the table — the `WHERE NOT EXISTS` primary-key probe
    /// that [`Schema::insert`] wraps every row in. That probe costs more the more rows the
    /// table already holds, so it is the row-at-a-time path's real per-row cost, and the
    /// price of dropping it is that **the caller must dedup**: the Appender enforces no
    /// insert-if-not-exists guard (see the `seen` set in `bids::BidsParser`).
    ///
    /// Each row's values are shaped exactly like [`Schema::insert`] via
    /// [`Schema::row_values`], so the result is identical to inserting them one at a time.
    ///
    /// The columns are named to the Appender, which otherwise fills a table's columns in the
    /// order they have there. That order belongs to the run that made the table, and a run with
    /// other overlays may have made it with a column that this one does not know.
    pub fn append_rows(&self, schema: &Schema, table_name: &str, rows: &[Value]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let columns = schema
            .write_columns(table_name)
            .with_context(|| format!("table {table_name} not found in schema"))?;
        let columns: Vec<&str> = columns.iter().map(String::as_str).collect();
        let mut appender = self
            .conn
            .appender_with_columns(table_name, &columns)
            .map_err(duck)
            .with_context(|| format!("opening an appender on {table_name}"))?;
        for (i, row) in rows.iter().enumerate() {
            // The row index, because a bulk append fails on *one* row out of thousands and
            // the caller can only say how many it handed over. Without this the message is
            // a bare "Conversion Error" for a batch, with nothing to look at.
            let values = schema.row_values(table_name, row)?;
            let refs: Vec<&dyn duckdb::ToSql> =
                values.iter().map(|v| v as &dyn duckdb::ToSql).collect();
            appender
                .append_row(refs.as_slice())
                .map_err(duck)
                .with_context(|| format!("appending row {i} of {} to {table_name}", rows.len()))?;
        }
        appender
            .flush()
            .map_err(duck)
            .with_context(|| format!("flushing {} appended rows to {table_name}", rows.len()))?;
        Ok(())
    }

    /// Bulk-**upsert** many rows into a schema-generated table: the [`Self::append_rows`] path
    /// for a table a re-index rewrites, where a row already present must be replaced rather
    /// than collided with.
    ///
    /// Staged through a temporary table (see `upsert_staged`), because the two halves of that
    /// cannot be had directly. The Appender has no conflict handling at all, so it cannot
    /// upsert; and a row-at-a-time `INSERT OR REPLACE` is far more expensive than the bulk
    /// path — measured on `sidecars` over ds000117 (1,492 imaging files, 2026-08), the
    /// append went 21 ms → 759 ms and the whole run 1.8 s → 2.6 s.
    ///
    /// Upsert rather than append, so the write is self-contained: it replaces what is under its
    /// keys whether or not [`Self::clear_files`] ran first, and re-indexing one dataset can never
    /// reach another's rows. It does leave behind rows whose source file has since been deleted —
    /// as `scans` already does — which is a question for an integrity pass, not for the write
    /// path.
    ///
    /// `sidecars` and `file_registry` qualify for the staging requirements in
    /// `upsert_staged`; `scans` has generated columns and uses [`Self::append_rows`] behind
    /// its own read-back guard. `how` decides how a row already present is replaced; see
    /// [`Upsert`] for which table uses which.
    pub fn upsert_rows(
        &self,
        schema: &Schema,
        table_name: &str,
        how: Upsert,
        rows: &[Value],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.upsert_staged(table_name, how, |appender| {
            for (i, row) in rows.iter().enumerate() {
                let values = schema.row_values(table_name, row)?;
                let refs: Vec<&dyn duckdb::ToSql> =
                    values.iter().map(|v| v as &dyn duckdb::ToSql).collect();
                appender
                    .append_row(refs.as_slice())
                    .map_err(duck)
                    .with_context(|| {
                        format!("staging row {i} of {} for {table_name}", rows.len())
                    })?;
            }
            Ok(())
        })
        .with_context(|| format!("upserting {} rows into {table_name}", rows.len()))
    }

    /// The staging machinery of [`Self::upsert_rows`], with the caller filling the stage.
    ///
    /// `fill` appends into a temporary table shaped exactly like `table_name`. `how` then moves
    /// those rows across and resolves conflicts there, either with one
    /// `INSERT OR REPLACE … SELECT` or with a `DELETE` of the staged keys followed by an
    /// `INSERT … SELECT` (see [`Upsert`]). Splitting it out is what lets the **static** tables share the pattern — the ones whose
    /// DDL is hand-written in [`crate::schema`] rather than generated, so they are absent from
    /// `Schema::table_columns` and [`Schema::row_values`] cannot shape them. They append their
    /// own rows instead; everything around that is identical.
    ///
    /// Two properties every caller inherits:
    ///
    /// - **The caller must ensure the staged rows are free of duplicate primary keys, because
    ///   nothing here will.** `CREATE TABLE … AS SELECT` does not copy constraints, so the
    ///   stage has no primary key and the Appender has nothing to violate; and the
    ///   `INSERT OR REPLACE … SELECT` does not raise on a duplicate *within* its source either.
    ///   Measured on the pinned engine (DuckDB 2.0.1, as on 1.5.5 before it): two staged rows
    ///   sharing a key insert as one, keeping the **first** and dropping the rest, silently.
    ///   [`Upsert::DeleteThenInsert`] keeps the same row by design, because its `INSERT` takes
    ///   each key's lowest `rowid`, which is the first row appended. Either way, that inverts
    ///   the row-at-a-time `INSERT OR REPLACE` this replaced, where the **last** write won. So a
    ///   caller that stops deduping gets quiet data loss rather than a failed run — the one way
    ///   this path is not behaviour-preserving, and why each caller says where its uniqueness
    ///   comes from.
    ///
    ///   Conflicts with rows *already in the table* are a different matter: those are the
    ///   point, and both strategies resolve them as intended.
    /// - **The Appender writes physical columns**, bypassing the planner, so none of the
    ///   implicit casting an `INSERT` performs happens — which is why the gradient and
    ///   association writers name the `duckdb::types::Value` themselves rather than letting a
    ///   JSON value find its own way to the column. For `file_id` that is `Value::Text`
    ///   holding the canonical UUID spelling: duckdb-rs has no UUID variant, and DuckDB's
    ///   appender casts a mismatched value with `DefaultTryCastAs` and *throws* when it
    ///   cannot — so a malformed id is a failed run, not a corrupted key.
    ///
    /// Requires `table_name` to have a primary key (nothing to upsert on otherwise) and no
    /// generated columns (`SELECT *` would materialize them, and inserting into a generated
    /// column is an error).
    fn upsert_staged(
        &self,
        table_name: &str,
        how: Upsert,
        fill: impl FnOnce(&mut duckdb::Appender<'_>) -> Result<()>,
    ) -> Result<()> {
        // `table_name` is always an internal literal, never user input.
        let stage = format!("{table_name}_upsert_stage");
        // Built before anything is staged, so a table with no key to upsert on fails first.
        let move_rows = match how {
            Upsert::InsertOrReplace => {
                format!("INSERT OR REPLACE INTO {table_name} SELECT * FROM {stage};")
            }
            Upsert::DeleteThenInsert => {
                let key: Vec<String> = self
                    .primary_key(table_name)?
                    .iter()
                    .map(|column| schema::dynamic::quote_ident(column))
                    .collect();
                let same_key = key
                    .iter()
                    .map(|column| format!("s.{column} = {table_name}.{column}"))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let key = key.join(", ");
                // The `DELETE` uses a semi-join, not `DELETE … USING`. A join emits a row once
                // for each staged row that matches it, so a staged duplicate makes the `DELETE`
                // count one row twice. On DuckDB 1.5.5 that fails when the row was written
                // earlier in the same transaction ("Failed to delete all rows from index"). The
                // semi-join emits each row once. The `min(rowid)` keeps the first row appended
                // under each key, the same row `INSERT OR REPLACE` keeps.
                format!(
                    "DELETE FROM {table_name} \
                       WHERE EXISTS (SELECT 1 FROM {stage} s WHERE {same_key}); \
                     INSERT INTO {table_name} SELECT * FROM {stage} \
                       WHERE rowid IN (SELECT min(rowid) FROM {stage} GROUP BY {key});"
                )
            }
        };
        // `OR REPLACE` so a previous run that died mid-flight leaves nothing to trip over.
        self.conn
            .execute_batch(&format!(
                "CREATE OR REPLACE TEMP TABLE {stage} AS SELECT * FROM {table_name} LIMIT 0"
            ))
            .map_err(duck)
            .with_context(|| format!("creating the upsert stage for {table_name}"))?;
        {
            let mut appender = self
                .conn
                .appender(&stage)
                .map_err(duck)
                .with_context(|| format!("opening an appender on {stage}"))?;
            fill(&mut appender)?;
            appender
                .flush()
                .map_err(duck)
                .with_context(|| format!("flushing the upsert stage for {table_name}"))?;
        }
        // The one that names a real constraint: this is where a duplicate primary key or a
        // foreign key into `file_registry` is rejected, and the message otherwise says only
        // which constraint, never which table it was moving rows into.
        self.conn
            .execute_batch(&format!("{move_rows} DROP TABLE {stage};"))
            .map_err(duck)
            .with_context(|| format!("moving staged rows into {table_name}"))?;
        Ok(())
    }

    /// `table_name`'s primary-key columns, in column order: the key that
    /// [`Upsert::DeleteThenInsert`] deletes and dedups by.
    ///
    /// Errors if the table has none, since there is nothing to upsert on.
    fn primary_key(&self, table_name: &str) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT name FROM pragma_table_info({}) WHERE pk ORDER BY cid",
            schema::dynamic::sql_lit(table_name)
        );
        let key = self
            .conn
            .prepare(&sql)
            .and_then(|mut stmt| {
                stmt.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<duckdb::Result<Vec<_>>>()
            })
            .map_err(duck)
            .with_context(|| format!("reading the primary key of {table_name}"))?;
        anyhow::ensure!(
            !key.is_empty(),
            "{table_name} has no primary key to upsert on"
        );
        Ok(key)
    }

    /// Bulk-upsert derived file associations into `file_associations`.
    ///
    /// `INSERT OR REPLACE`, so that the write does not depend on [`Self::clear_files`] having
    /// removed the rows of an earlier run. An identical row through a bare Appender would be a
    /// primary-key violation — which aborts the ingest transaction and takes every later write
    /// with it.
    ///
    /// `OR REPLACE` rather than `OR IGNORE`, because one column sits *outside* the primary
    /// key and is exactly the one that changes between runs: `target_file_id` is the
    /// resolution of `target_file_path` against the files the catalog holds, and a target
    /// absent when this row was first written resolves once its dataset is indexed. Under
    /// `OR IGNORE` the recomputed row loses the conflict and the NULL is frozen for good --
    /// which is the normal case for a dataset spanning several roots (docs/adr/0005), where
    /// an `IntendedFor` routinely names a file another root supplies.
    ///
    /// Both halves are had at once through `upsert_staged`. The row-at-a-time
    /// `INSERT OR REPLACE` this replaced was the dominant cost of the whole run: the schema
    /// resolves roughly two associations per data file, and at ~0.5 ms of planning per
    /// statement that was most of the ingest. Measured over ds000117 (2,209 files, 909
    /// associations and 715 rows in each of `bvals`/`bvecs`, 2026-08), the three writes
    /// together went 1,183 ms → 5 ms and the whole run 1.50 s → 0.30 s; over an existing
    /// catalog, where every row conflicts, 1,744 ms → 4 ms.
    ///
    /// The caller owns primary-key dedup, and owns it alone: staging cannot check it, and a
    /// duplicate within one batch is dropped rather than refused (see `upsert_staged`, and
    /// `tests/test_staged_upsert_duplicates.rs` for the pinned behaviour).
    pub fn upsert_file_associations(&self, assocs: &[FileAssociation]) -> Result<()> {
        if assocs.is_empty() {
            return Ok(());
        }
        self.upsert_staged("file_associations", Upsert::InsertOrReplace, |appender| {
            for assoc in assocs {
                // The canonical spelling, which the Appender casts to `UUID` on the way
                // in — duckdb-rs has no UUID `Value` variant, so `Text` is the only way to
                // hand one over. A value that is not a UUID fails the cast loudly rather
                // than landing under a corrupted id.
                let source = duckdb::types::Value::Text(assoc.source_file_id.to_string());
                let target = match assoc.target_file_id {
                    Some(id) => duckdb::types::Value::Text(id.to_string()),
                    None => duckdb::types::Value::Null,
                };
                appender.append_row(params![
                    source,
                    target,
                    &assoc.target_file_path,
                    &assoc.assoc_type
                ])?;
            }
            Ok(())
        })
    }

    /// Bulk-upsert every `.bval` file's values, one row per volume, keyed by **that file's** id.
    ///
    /// One staged upsert for the whole dataset rather than one per gradient file: a temp table
    /// per file would cost more than the row-at-a-time path it replaces, and the rows across
    /// files are independent, so there is nothing to keep them apart.
    ///
    /// `INSERT OR REPLACE` for the same reason as the associations above. It does not make
    /// [`Self::clear_files`] redundant: a file that has got shorter leaves its last volumes
    /// behind, because no new row conflicts with them.
    pub fn upsert_bvals(&self, files: &[BvalFile<'_>]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        self.upsert_staged("bvals", Upsert::InsertOrReplace, |appender| {
            for (file_id, bvals) in files {
                let id = duckdb::types::Value::Text(file_id.to_string());
                for (i, &b) in bvals.iter().enumerate() {
                    appender.append_row(params![id, i as i64, b])?;
                }
            }
            Ok(())
        })
    }

    /// Bulk-upsert every `.bvec` file's directions, one row per volume, keyed by **that
    /// file's** id.
    ///
    /// Each file's three arrays are its three rows and are the same length (`parse_bvec`
    /// rejects a ragged one), so unlike the pre-ADR-0007 writer there is no cross-file
    /// alignment to guess at here: pairing a `.bvec` with a `.bval` is the `diffusion` view's
    /// job, and it does it through the image both are associated with.
    pub fn upsert_bvecs(&self, files: &[BvecFile<'_>]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        self.upsert_staged("bvecs", Upsert::InsertOrReplace, |appender| {
            for (file_id, x, y, z) in files {
                let id = duckdb::types::Value::Text(file_id.to_string());
                for i in 0..x.len() {
                    appender.append_row(params![id, i as i64, x[i], y[i], z[i]])?;
                }
            }
            Ok(())
        })
    }
}

/// One `.bval` file's row of b-values, alongside the id of the gradient file it came from.
/// Borrowed from the parse, so a batch costs no copy of the values.
pub type BvalFile<'a> = (Uuid, &'a [f64]);

/// One `.bvec` file's three direction rows — `x`, `y`, `z` — alongside the id of the gradient
/// file they came from. Borrowed from the parse, so a batch costs no copy of the values.
pub type BvecFile<'a> = (Uuid, &'a [f64], &'a [f64], &'a [f64]);

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_with(ddl: &str) -> BidsDb {
        let db = BidsDb::new(":memory:").expect("an in-memory catalog");
        db.conn.execute_batch(ddl).expect("the test table");
        db
    }

    /// `sidecars`, the only table that uses [`Upsert::DeleteThenInsert`] today, has a one-column
    /// key, so its tests cannot tell a `DELETE` that matches on the whole key from one that
    /// matches on the first column alone. This table can: `(1, 2)` shares `a` with the staged
    /// `(1, 1)` and has to survive. The duplicate `(1, 1)` checks keep-first per composite key.
    #[test]
    fn delete_then_insert_matches_on_every_column_of_a_composite_key() {
        let db = catalog_with(
            "CREATE TABLE t (a INTEGER, b INTEGER, v VARCHAR, PRIMARY KEY (a, b));
             INSERT INTO t VALUES (1, 1, 'old'), (1, 2, 'kept');",
        );
        db.upsert_staged("t", Upsert::DeleteThenInsert, |appender| {
            appender.append_row(params![1, 1, "new"])?;
            appender.append_row(params![1, 1, "dropped"])?;
            appender.append_row(params![2, 1, "added"])?;
            Ok(())
        })
        .expect("the upsert");

        let mut stmt = db
            .conn
            .prepare("SELECT a, b, v FROM t ORDER BY a, b")
            .expect("the read-back");
        let rows: Vec<(i32, i32, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .and_then(Iterator::collect)
            .expect("the read-back rows");
        assert_eq!(
            rows,
            [
                (1, 1, "new".to_string()),
                (1, 2, "kept".to_string()),
                (2, 1, "added".to_string()),
            ]
        );
    }

    /// With no primary key there is nothing to delete by. The refusal comes before anything is
    /// staged, so it leaves no stage behind.
    #[test]
    fn delete_then_insert_refuses_a_table_without_a_primary_key() {
        let db = catalog_with("CREATE TABLE t (a INTEGER)");
        let err = db
            .upsert_staged("t", Upsert::DeleteThenInsert, |_| Ok(()))
            .expect_err("a table without a key");
        assert!(
            format!("{err:#}").contains("t has no primary key"),
            "{err:#}"
        );
        let stages: i64 = db
            .conn
            .query_row(
                "SELECT count(*) FROM duckdb_tables() WHERE table_name = 't_upsert_stage'",
                [],
                |r| r.get(0),
            )
            .expect("the stage count");
        assert_eq!(stages, 0, "nothing was staged");
    }
}
