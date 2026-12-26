//! Content readers: parse a matched non-BIDS file's *body* into rows for data tables.
//!
//! A reader is invoked by the ingestion schema (`disposition: read`, keyed by `reader`
//! name); it parses the file body and emits rows for the overlay-declared tables it targets.
//! Which table that is normally comes from the schema — the file's projected concepts route
//! through `rules.tabular_data`, and the caller hands the answer over as a [`DeclaredTable`] —
//! so a reader does not name a table the schema already states. A reader *self-routes* only
//! where the schema cannot know: FreeSurfer's `# Measure` rows are a second payload inside a
//! `.stats` file, and no projection of one path yields two tables. Row values are emitted as
//! raw JSON (typically strings); [`Schema::row_values`](crate::schema::Schema) coerces each to
//! its column's declared type and routes any key the target table doesn't declare into
//! `other_data`.
//!
//! Not every `reader` name reaches this module. `csv`, `diffusion` and `matrix` name **engines**
//! (see [`ENGINE_READERS`]) dispatched in [`crate::bids`]. `csv` and `matrix` hand the file to
//! DuckDB rather than parsing it in Rust, which is what keeps the tabular hot path batched and
//! what lets a headerless whitespace-delimited file be described in JSON alone (docs/adr/0002).
//!
//! Contract: a reader MUST NOT panic or abort the ingest transaction. Fatal I/O is an `Err`
//! (the caller logs and skips); malformed rows are dropped, not propagated.

mod freesurfer_stats;
mod fsl_timing;
mod hcp_confounds;
mod hcp_contrasts;

use std::collections::HashMap;

use bids_schema::term_map::FileFacts;
use serde_json::{Map, Value};

use crate::schema::tabular::ColumnSpec;
use uuid::Uuid;

/// The ingestion schema's `reader` name for the batched tabular ingest.
pub const CSV_READER: &str = "csv";
/// The ingestion schema's `reader` name for the `.bval`/`.bvec` accumulator.
pub const DIFFUSION_READER: &str = "diffusion";
/// The ingestion schema's `reader` name for the headerless whitespace-delimited read.
pub const MATRIX_READER: &str = "matrix";

/// The `reader` names that name an **engine** rather than a [`ContentReader`].
///
/// Engines are dispatched by name in [`crate::bids`] and never looked up in
/// [`default_readers`], so a name does nothing at all unless it is in this list *or* a key of
/// that map. Nothing else enforces that — an unknown name is a warning on stderr and a silently
/// empty table — which is why the two together are what the bundled fragments are checked
/// against.
pub const ENGINE_READERS: &[&str] = &[CSV_READER, DIFFUSION_READER, MATRIX_READER];

/// What the effective schema declares about the file being read: the table its projected
/// concepts route to, and that table's columns **in declared order** (`initial_columns` first,
/// then the rest by key — see [`ColumnSpec`]).
///
/// `None` at the call site means no `rules.tabular_data` rule matched the file. A reader that
/// needs the answer emits nothing rather than guessing a name, so a missing declaration reads
/// back as an empty table rather than as rows in the wrong one.
pub struct DeclaredTable<'a> {
    /// The DuckDB table the file routes to.
    pub table: &'a str,
    /// Its columns, in the order the schema declares them.
    pub columns: &'a [ColumnSpec],
}

/// Rows a content reader produced for one target table (JSON objects keyed by column name).
pub struct ReaderRows {
    /// The data table these rows are appended to. It must be a table the *effective* schema
    /// declares: one that an adapter's overlay added (`freesurfer_aseg`, `feat_icstats`), or
    /// one of BIDS's own where BIDS defines the content (`events`).
    ///
    /// Usually it is [`DeclaredTable::table`] — the table the file routed to — copied through.
    /// A reader names one itself only for a payload the routing cannot reach, which is why one
    /// call returns a vector rather than one batch: a single `?h.aparc.stats` yields both
    /// per-structure rows, whose table the projected suffix decides, and `# Measure` rows, whose
    /// table it cannot.
    ///
    /// Nothing validates the name before the write. A table the schema does not declare fails
    /// when the appender is opened, and the caller logs that and drops the batch while still
    /// marking the file `ingested` — so a typo here reads back as an empty table, not as an
    /// error.
    pub table: String,
    /// One JSON object per row, keyed by column name. Values are raw (readers emit strings and
    /// let [`Schema::row_values`](crate::schema::Schema) coerce each to its column's declared
    /// type), and a key `table` does not declare is routed into `other_data` rather than
    /// refused — so a reader may emit more than the overlay describes without failing.
    ///
    /// Every row should carry the file's `file_id`. These tables are per-row and so have no
    /// primary key for an upsert to conflict on; a re-index instead clears the file's earlier
    /// rows by `file_id` before it writes any. A row without one is invisible to that and gains
    /// a duplicate copy on every run.
    pub rows: Vec<Value>,
    /// Columns that the file has and this reader leaves out of `rows`, by name.
    ///
    /// For a table whose undeclared columns are cataloged rather than stored
    /// ([`Undeclared::Catalog`](crate::schema::ingestion::Undeclared)), where they are recorded
    /// in `tabular_undeclared_columns` as the ones of a TSV are. That record is what tells
    /// someone the file holds more than the table does. It is also how a later run finds the
    /// table, if that run is not given the overlay that declares it
    /// ([`BidsDb::clear_files`](crate::db::BidsDb::clear_files)). Ignored for any other table.
    pub undeclared: Vec<String>,
}

/// The file that a [`ContentReader`] is given, with what is known of it before its body is
/// parsed.
pub struct SourceFile<'a> {
    /// The registry surrogate key of this file (ADR 0006). It is the only tie the emitted rows
    /// have back to a path, so it belongs on every row (see `seed_row`).
    pub file_id: Uuid,
    /// Where the file is, relative to the dataset root. For a producer that puts in the name
    /// what BIDS puts in a column.
    pub path: &'a str,
    /// The whole decoded body. A reader is handed text, never a handle, so a `read` disposition
    /// is only appropriate for files that fit in memory.
    pub content: &'a str,
    /// What the term map projected onto the path (subject/session entities, datatype, suffix):
    /// the same values the ingestion rule was selected on, and the ones that make a row
    /// queryable by concept.
    pub facts: &'a FileFacts,
    /// The table those same values route to, so a reader takes its target from the schema
    /// rather than restating a name the schema already holds.
    pub declared: Option<DeclaredTable<'a>>,
    /// The bodies of the files that [`ContentReader::siblings`] named, by the path it gave.
    /// Those that the dataset does not have, or that could not be read, are not in here.
    pub siblings: &'a HashMap<String, String>,
}

/// Parses a standardized non-BIDS file body into rows for one or more data tables.
pub trait ContentReader: Send + Sync {
    /// Other files whose contents belong in the rows of the file at `path`, as paths relative
    /// to the dataset root.
    ///
    /// For a producer that spreads the columns of one table over several files. The rows are
    /// keyed by the file that is read, and the siblings only fill columns of them.
    ///
    /// They have to be named before any body is parsed, because bidslake fetches them together
    /// with every other file it reads instead of one at a time. A path that the dataset does not
    /// have costs nothing, so a reader names each one that the producer *may* write and then
    /// looks at which it got ([`SourceFile::siblings`]).
    fn siblings(&self, _path: &str) -> Vec<String> {
        Vec::new()
    }

    /// Parse one file body into the rows it describes.
    ///
    /// One [`ReaderRows`] per table the content turned out to target. An empty vector is a
    /// legitimate answer — "nothing here I recognize" — and the file is still recorded
    /// `ingested`. `Err` is for fatal I/O and nothing else: the caller logs it and moves on,
    /// and unlike a failed tabular batch it records no `failed` status, so such a file reads
    /// back from the registry as though no rule ever routed it.
    fn read(&self, file: &SourceFile<'_>) -> anyhow::Result<Vec<ReaderRows>>;
}

/// Seed a row with its source file's `file_id` and every projected entity. Any entity a
/// target table doesn't declare as a materialized concept falls through to `other_data` via
/// [`Schema::row_values`](crate::schema::Schema).
///
/// `file_id` rather than `(dataset_id, file_path)`: a data table points at the registry, and
/// the path it points to is a column of that (docs/adr/0006).
pub(crate) fn seed_row(file_id: Uuid, facts: &FileFacts) -> Map<String, Value> {
    let mut obj = Map::new();
    obj.insert("file_id".to_string(), Value::String(file_id.to_string()));
    for (k, v) in &facts.entities {
        obj.insert(k.clone(), Value::String(v.clone()));
    }
    obj
}

/// The content readers bidslake ships, keyed by the `reader` name used in ingestion rules.
///
/// Short, and meant to stay so: a file whose columns the schema can name positionally belongs
/// to the `matrix` engine, not here. Each of these has something that a list of columns cannot
/// say:
///
/// - `fs_stats`: a `.stats` file carries its column names in a comment and holds a second
///   payload besides.
/// - `hcp_confounds`: the columns are spread over five files, and one of them is in degrees
///   where the column is in radians.
/// - `fsl_timing`: the event's `trial_type` is the name of the file.
/// - `hcp_contrasts`: a contrast's number is the number of its line, and its name may contain
///   any character.
pub fn default_readers() -> HashMap<String, Box<dyn ContentReader>> {
    let readers: [(&str, Box<dyn ContentReader>); 4] = [
        ("fs_stats", Box::new(freesurfer_stats::FreeSurferStats)),
        ("hcp_confounds", Box::new(hcp_confounds::HcpConfounds)),
        ("fsl_timing", Box::new(fsl_timing::FslTiming)),
        ("hcp_contrasts", Box::new(hcp_contrasts::HcpContrasts)),
    ];
    readers
        .into_iter()
        .map(|(name, reader)| (name.to_string(), reader))
        .collect()
}

/// What the readers' own tests share.
#[cfg(test)]
mod testing {
    use super::*;
    use crate::schema::tabular::ColumnSpec;

    /// What `reader` makes of a file at `path` that routes to `table`.
    pub fn read(
        reader: &dyn ContentReader,
        table: &str,
        path: &str,
        content: &str,
        siblings: &[(&str, &str)],
    ) -> Vec<ReaderRows> {
        let columns: Vec<ColumnSpec> = Vec::new();
        reader
            .read(&SourceFile {
                file_id: Uuid::nil(),
                path,
                content,
                facts: &FileFacts::of_name(path),
                declared: Some(DeclaredTable {
                    table,
                    columns: &columns,
                }),
                siblings: &siblings
                    .iter()
                    .map(|(path, body)| (path.to_string(), body.to_string()))
                    .collect(),
            })
            .expect("these readers have no fatal error to return")
    }
}
