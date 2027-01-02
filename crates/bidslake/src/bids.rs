//! The ingestion pipeline: BIDS dataset → DuckDB rows.
//!
//! [`BidsParser::parse`] runs the whole ingest against a [`BidsFileSystem`]
//! (local or S3), driven by a [`Schema`]. The steps:
//!
//! 1. **Walk.** List every file, and leave out the hidden and the ignored ones.
//! 2. **Resolve the dataset id** from the root `dataset_description.json` (nested
//!    ones under `derivatives/` are sorted shallowest-first so the root wins).
//! 3. **Index the files, one part of the dataset after the other.** Of the other parts, a run
//!    holds little more than the path, size and time of each file. For each part:
//!    1. **Process its files** via `process_file`. Filename entities are parsed here
//!       (`sub-01` → `sub`), participants/sessions are implicitly created (deduped in-memory
//!       via `seen_participants`/`seen_sessions`), and TSV/JSON/bval-bvec files are dispatched
//!       to handlers.
//!    2. **Flush deferred work**: the file registry, the tables read from the files, file
//!       associations (`IntendedFor` plus the schema's structural ones), and parsed
//!       `.bval`/`.bvec` values.
//!    3. **Apply BIDS inheritance** to build `sidecars`: for each imaging file, the
//!       applicable dataset-/subject-level JSON sidecars are merged (more-specific wins).
//!       Candidates are found through a `SidecarIndex` keyed by
//!       `(dataset_id, suffix, directory)`, so a file consults only the sidecars on its own
//!       ancestor path rather than every sidecar the part holds.
//! 4. **Flush the tables that are keyed by an entity or by another file** (`participants`,
//!    `samples`, `sessions`, `scans`), whose rows can be about files of any part.
//!
//! A file that a term map names, because its layout is not BIDS, takes the same steps with the
//! concepts that the map projected onto it in place of the ones BIDS would read from its name. Two
//! of them pair files by name, and do that differently for these: each image has the metadata of
//! the `.json` with its own name and no other, and a file that describes images is linked to the
//! ones in its folder, or above it, that have its labels.
//!
//! Two things about how rows reach the database. Tabular files are deferred and ingested in
//! header-grouped batches — one `read_csv` over many files — while the rows made here, such as
//! those of `file_registry` and `sidecars`, go through the DuckDB `Appender` (see
//! [`BidsDb::append_rows`]). And the entire parse runs inside a single transaction (opened by the
//! caller in `main`), so it commits atomically.

use crate::db::{
    BidsDb, BvalFile, BvecFile, FileAssociation, RemovedRows, RowAppender, TabularStatus,
};
use crate::fs::{BidsFileSystem, FileStat};
use crate::links;
use crate::parts;
use crate::readers::{
    self, CSV_READER, ContentReader, DIFFUSION_READER, DeclaredTable, MATRIX_READER, SourceFile,
};
use crate::s3::S3Httpfs;
use crate::schema::dynamic::{quote_ident, sql_file, sql_lit, sql_uuid_lit};
use crate::schema::ingestion::{Disposition, IngestionRule, Undeclared};
use crate::schema::recording::ColumnNames;
use crate::schema::tabular::{ColumnSpec, FileContext, RowIdentity, TableSpec};
use crate::schema::{DESCRIPTIONS_TABLE, Schema, Tenure, formats};
use crate::timing::{self, Counter, Phase};
use anyhow::{Context, Result};
use bids_core::entities::read_entities;
use bids_core::filetree::FileTree;
use bids_schema::term_map::{FileFacts, TermMap, filename_extension};
use duckdb::{Connection, OptionalExt as _};
use futures::stream::StreamExt as _;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// The `read_csv` options every TSV read shares: the tab, BIDS's `n/a`, the relaxations that make
/// a read non-poisoning, and `hive_partitioning=false`. Both TSV reads use them: the batched read
/// of every header-bearing file ([`build_tabular_batch_select`]) and the headerless recording read
/// ([`BidsParser::ingest_recording`]). Each also states `auto_detect=false` and declares every
/// column, as `VARCHAR`, so no TSV is read in a dialect DuckDB's sniffer guessed. A macro (not a
/// `const`) so the literal can be spliced into a `format!`.
///
/// Without `hive_partitioning=false`, DuckDB takes a folder called `trial_type=go` for the value of
/// that column. If all files of a read are below it, their own `trial_type` is replaced by `go`.
///
/// Three relaxations make `read_csv` **non-erroring** on real-world-but-imperfect TSVs, so a bad
/// file can never abort (poison) the ingest transaction:
/// - `strict_mode=false` reads what breaks the CSV standard but can still be read. Inconsistent
///   line endings *within* a file — CRLF lines and then a bare LF, as in bids-examples
///   `xeeg_hed_score`, which `bids-validator-rs` accepts — would otherwise fail the whole read,
///   as would lines that end in a bare CR, with an error that `ignore_errors` does not catch. A
///   row with more fields than the read declares keeps its first fields rather than being
///   dropped.
/// - `null_padding=true` pads a short row (too few fields) with NULLs, where it would otherwise
///   error, or be dropped under `ignore_errors`.
/// - `ignore_errors=true` skips any row that still can't be parsed rather than failing the
///   whole read.
///
/// Two things they do not cover:
/// - DuckDB refuses `null_padding` for a file with a line break inside quotes, unless one thread
///   reads the whole file. So the batched read also says `parallel=false`.
/// - A value that begins with a quotation mark goes on until the next one, or to the end of the
///   file. If the first was a slip, the rows in between are lost, and nothing reports it. Nor does
///   `bids-validator-rs`, which knows no quotes.
///
/// This is a deliberate division of labour. Because these never error, bidslake ingests every
/// other good row and **relies on `bids-validator-rs` — not itself — to be the authority on tabular
/// malformation**: a genuinely malformed row is padded/dropped rather than refusing the dataset.
/// It's a catalog, not a validator. A file's rows in its data table reflect exactly what landed,
/// so a file that lost rows is still observable; DuckDB's reject-table can surface the specifics
/// if a hard accounting is ever needed. Not erroring is also what lets the batched flush skip its
/// validator dry-run, so each file is read once rather than twice.
macro_rules! non_poisoning_read_flags {
    () => {
        "delim='\\t', nullstr='n/a', strict_mode=false, null_padding=true, ignore_errors=true, \
         hive_partitioning=false"
    };
}

/// The same options again, for the whole-line read the `matrix` engine does
/// ([`BidsParser::ingest_matrix`]). Second of two: read them together, because they differ only
/// in the dialect they state and drifting apart would make one file class malformation-poisoning
/// while the others are not.
///
/// A headerless whitespace-delimited matrix has no delimiter DuckDB's CSV reader can express —
/// its columns are separated by *runs* of spaces, and `delim` is a fixed string — so the read
/// takes each line whole and the split happens in SQL. That needs a delimiter, quote and escape
/// that cannot occur in the text: `\x1e` is ASCII RECORD SEPARATOR, and an empty `quote`/`escape`
/// turns off quoting entirely, so a `"` inside a line is one more character rather than the start
/// of a quoted field. `comment='#'` drops comment lines in the reader, which is what lets
/// FreeSurfer's `.ctab` headers through the same path as FSL's `.par`.
macro_rules! non_poisoning_read_flags_lines {
    () => {
        "delim='\\x1e', quote='', escape='', comment='#', \
         nullstr='n/a', strict_mode=false, null_padding=true, ignore_errors=true, \
         hive_partitioning=false"
    };
}

/// The file that says what a dataset is.
const DESCRIPTION_FILE: &str = "dataset_description.json";

/// The `dataset_description.json` fields that decide whether two ingest roots are the
/// same dataset, when the `dataset_id` was inferred rather than asserted
/// (`BidsParser::resolve_root`, docs/adr/0005).
///
/// `Name` and `BIDSVersion` say what the dataset is and which standard it targets;
/// `GeneratedBy` pins the pipeline and version that wrote it; `SourceDatasets` says what
/// it was derived from. That last one carries the weight: a pipeline writes its *own*
/// name into `Name`, identically for every study it ever processes, so `SourceDatasets`
/// is what separates two studies' fMRIPrep output from two shards of one study's.
///
/// Deliberately not the whole file. `GeneratedBy` already varies between shards processed
/// months apart, and fields like `Authors` or `HowToAcknowledge` drifting between shards
/// is untidy, not evidence of a different dataset.
const IDENTITY_FIELDS: [&str; 4] = ["Name", "BIDSVersion", "GeneratedBy", "SourceDatasets"];

/// Whether the text stored in a `dataset_description` column represents `want`.
///
/// Mirrors how [`Schema::row_values`](crate::schema::Schema::row_values) writes one: a
/// string goes in verbatim, anything else as its JSON rendering. Non-scalars are compared
/// by parsing the stored text back, so key order does not make two equal descriptions
/// look different.
fn stored_matches(have: Option<&str>, want: Option<&Value>) -> bool {
    match (have, want) {
        (None, None) => true,
        // A string column holds the string itself, which need not be valid JSON
        // (`7t_trt`, `fMRIPrep - fMRI PREProcessing workflow`).
        (Some(have), Some(Value::String(want))) => have == want,
        // Everything else was written as its JSON rendering, so text that will not parse
        // cannot be one — report a difference rather than guessing. That is the safe
        // direction: on the inferred path an unexplained difference refuses the merge.
        (Some(have), Some(want)) => {
            serde_json::from_str::<Value>(have).is_ok_and(|parsed| &parsed == want)
        }
        _ => false,
    }
}

/// One ingest run: the [`BidsFileSystem`] to walk, the [`Schema`] to interpret it with, and
/// what the run has learnt from the files so far.
///
/// One parser, one root, one use. [`Self::parse`] leaves in place what it learnt about the
/// dataset, such as its id, its type and its subjects. A dataset that spans several ingest roots
/// (ADR 0005) is several runs against the same database, each with its own parser and its own
/// `root_uri`.
///
/// Most of what a file says cannot be written when it is read, because it depends on other files:
/// which of them the dataset has, what every sidecar says, which tables share a header and can be
/// read in one `read_csv`. It is collected until those have been seen. The files of one part of
/// the dataset are enough for that, together with the ones in the folders above it. So a run
/// finishes one part before it reads the next, and what it has to hold goes with
/// [the size of a part](Self::with_part_files). Two things grow with the dataset: the list of its
/// files, by about 150 bytes for each, and what DuckDB keeps of the catalog, which are the indexes
/// of its keys and up to about 600,000 new rows of each table.
///
/// Built by [`Self::new`], adjusted by the `with_*` builders, then driven by [`Self::parse`];
/// nothing else on it is public.
pub struct BidsParser {
    fs: Box<dyn BidsFileSystem>,
    dataset_id: Option<String>,
    /// This run's ingest root, as the URI every row it writes is resolved against.
    /// A run walks exactly one root, so this is `self.fs.root()` cached — that call
    /// allocates, and step-3 write paths need the value once per row. Settled by
    /// [`Self::resolve_root`]; empty before `parse` reaches that point, never read before.
    root_uri: String,
    /// S3/httpfs config for the read-preflight connection, applied at the start of
    /// [`Self::parse`]. `None` for local datasets.
    s3_httpfs: Option<S3Httpfs>,
    ignore_set: Gitignore,
    /// Whether to honor the dataset's `.bidsignore`. False (via `--no-bidsignore`)
    /// walks and classifies every file, so overlay-described derivative outputs a
    /// pipeline hides (e.g. fMRIPrep's `*_timeseries.tsv`, `*_xfm.*`) are indexed.
    apply_bidsignore: bool,
    schema: Schema,
    /// Whether to record each file's size and mtime at all (`--no-stat` turns it off).
    stat_files: bool,
    /// The tenure this run asserts for its root (docs/adr/0007). Defaults to
    /// [`Tenure::Attached`]; `--managed` is what raises it.
    tenure: Tenure,
    /// How many files to index at a time. See [`Self::with_part_files`].
    part_files: usize,
    /// Every file of the dataset that this run looks at: what the walk found, without hidden and
    /// `.bidsignore`d files. In [the order that they are indexed in](parts::order), which is also
    /// what makes it quick to tell whether the dataset has a file.
    walked: Vec<PathBuf>,
    /// Size and mtime of each file in `walked`, or nothing if a local run does not record them.
    stats: Vec<Option<FileStat>>,
    /// What the files of the part that is being indexed have said.
    part: Collected,
    /// What that part can need from earlier ones.
    above: Above,
    /// The files with rows for the tables that are keyed by an entity or by another file
    /// (`participants`, `samples`, `sessions`, `scans`), each with its size and time if they are
    /// known. They are read at the end of the run ([`Self::flush_keyed_tabular`]).
    keyed_tabular: Vec<(PendingTabular, Option<FileStat>)>,
    /// The columns, with their table, that this run has recorded as undeclared. A producer writes
    /// the same ones into each of its files, and recording a name takes a statement.
    recorded_undeclared: HashSet<(String, String)>,
    /// The files that repeat a column name in their header, by table and repeated names: the
    /// first one, and how many there are. For a warning at the end of the run.
    repeated_columns: BTreeMap<(String, Vec<String>), (String, usize)>,
    /// `dataset_description.json`'s `DatasetType` (`raw`/`derivative`), needed to
    /// evaluate the `derivatives.*` tabular selectors (e.g. `dseg` lookups).
    dataset_type: Option<String>,
    /// The BIDS datatype directory names, cached from the schema for classifying
    /// each file's datatype from its path.
    datatypes: HashSet<String>,
    /// The datatypes that each folder has somewhere below it, such as `eeg` and `meg` for `sub-01`.
    /// Used to infer the datatype of a tabular file that sits *above* a datatype directory (a
    /// session- or subject-level `channels.tsv` that applies to the `meg/` runs below it) so it can
    /// still be routed.
    datatypes_below: HashMap<PathBuf, BTreeSet<String>>,
    /// A throwaway in-memory connection used to pre-flight `read_csv` on a file
    /// before the real INSERT. A malformed TSV (empty, truncated, or a non-gzip
    /// git-annex placeholder with a `.gz` name) makes `read_csv` error, and inside
    /// the ingest transaction that error would poison every later statement. Testing
    /// the read here first — off the main connection — keeps a bad file from
    /// aborting the whole dataset's ingest.
    validator: Connection,
    // Track which implicit participants/sessions we've already inserted so the
    // per-file loop doesn't re-issue an insert for every file of a subject.
    seen_participants: HashSet<(String, String)>, // (dataset_id, participant_id)
    seen_sessions: HashSet<(String, String, String)>, // (dataset_id, participant_id, session_id)
    /// Term maps (FreeSurfer, …) that recognize standardized non-BIDS files. Empty for an
    /// ordinary BIDS ingest, so `process_file` pays only one `is_empty()` check per file.
    term_maps: Vec<TermMap>,
    /// For each of `term_maps`, the `desc` labels of the files that it named and that are in the
    /// catalog. See [`Self::explained_labels`].
    desc_labels: Vec<BTreeSet<String>>,
    /// Content readers keyed by name (`fs_stats`, …); parse a recognized file's body into
    /// rows. Selected by the ingestion schema's `reader`.
    readers: HashMap<String, Box<dyn ContentReader>>,
    /// The dataset's own `dataset_description.json`, as [`Self::read_descriptions`] found it,
    /// which [`Self::record_links`] reads for `SourceDatasets`/`DatasetLinks`/`DatasetDOI`.
    /// Nested descriptions under `derivatives/` describe *other* datasets and are ignored.
    root_description_json: Option<Value>,
    /// `--source-dataset` references declared on the CLI; recorded as `declared` links.
    declared_sources: Vec<String>,
}

/// What the files of one part have said, held until the rows about it are written. What later
/// parts need of it is taken over into [`Above`].
#[derive(Default)]
struct Collected {
    /// The files that sidecars name in their `IntendedFor`.
    intended_for: Vec<FileAssociation>,
    /// Parsed gradient files, keyed by the gradient file's **own** dataset-relative path.
    pending_gradients: Vec<(String, String, PendingGradient)>,
    imaging_files: Vec<ImagingFile>,
    /// Every walked file that is **not** a primary data file, for the file registry
    /// (docs/adr/0006): sidecars, tabular files, gradients, READMEs — everything an `ignore`
    /// rule did not claim.
    ///
    /// Separate from `imaging_files` rather than one mixed list because
    /// `promote_orphan_sidecars` builds its `by_dir` index with positions aligned to
    /// `imaging_files`; a mixed list would put sidecars and READMEs into the orphan check.
    /// The two are merged at the flush, where a path in both (a `.json` that is a record of its
    /// own) resolves to its data-file row.
    registry_extra: Vec<RegistryEntry>,
    /// Size and mtime per dataset-relative path.
    ///
    /// Empty when a local run was given `--no-stat`, and missing an entry for a file the
    /// backend could not stat. Both cases leave the registry columns NULL, which is what
    /// `verify` reads as "presence is all this catalog can tell you". A run from S3 has them
    /// even with that option, for its reads, and does not record them.
    file_stats: HashMap<String, FileStat>,
    /// What became of the files that were read, keyed by dataset-relative path.
    ///
    /// The registry is written after that, so a `record_file_status` UPDATE issued then
    /// would match no row and be silently lost. These are folded into the rows
    /// instead. A file whose rows are written later still counts as `ingested` here, and only if
    /// that fails is its row updated, because an UPDATE scans the whole registry.
    walk_status: HashMap<String, TabularStatus>,
    sidecars: Vec<SidecarInfo>,
    /// How many of `sidecars` became data files themselves
    /// ([`BidsParser::promote_orphan_sidecars`]).
    promoted: usize,
    /// What each `.json` that a term map claimed says, by its path without the extension. Kept
    /// apart from `sidecars`, because it is the metadata of one image and nothing inherits it (see
    /// [`own_metadata`]).
    projected_sidecars: HashMap<String, serde_json::Map<String, Value>>,
    /// Term-mapped files whose rows describe images, which are looked for once all of them are
    /// known (see [`BidsParser::resolve_projected_associations`]).
    companions: Vec<Companion>,
    /// Headerless recordings, ingested once all sidecars are known.
    pending_recordings: Vec<PendingRecording>,
    /// Per-row tabular files deferred for batched ingestion (Lever 1b).
    pending_tabular: Vec<PendingTabular>,
    /// Rows produced by adapter [`ContentReader`]s, accumulated per target table in arrival
    /// order, and appended once per window rather than once per file. See
    /// [`BidsParser::flush_reader_table`].
    pending_reader_rows: HashMap<String, Vec<Value>>,
    /// The columns those readers left out of their rows, per table that catalogs the names of
    /// such columns ([`ReaderRows::undeclared`](readers::ReaderRows::undeclared)).
    reader_undeclared: BTreeMap<String, BTreeSet<String>>,
    /// Matrix-engine files deferred for batched ingestion. See
    /// [`BidsParser::flush_matrix`].
    pending_matrix: Vec<PendingMatrix>,
    /// Stub `participants` rows for subjects seen only as a path component, deferred so the
    /// whole set is one statement. See [`BidsParser::flush_implicit_entities`].
    pending_participants: Vec<Value>,
    /// Stub `sessions` rows, deferred for the same reason.
    pending_sessions: Vec<Value>,
    /// Prefetched file bodies read in Rust (rel path → content): JSON sidecars,
    /// `.bval`/`.bvec`, and adapter `read`-disposition files. Filled concurrently
    /// before the serial pass so each read isn't a separate round-trip on a
    /// network filesystem. (TSV bodies are read by DuckDB, not here — only their
    /// headers are prefetched, into `tabular_header`.)
    content_cache: HashMap<String, String>,
    /// Prefetched TSV headers (rel path → what [`BidsParser::read_headers`] finds), same rationale.
    tabular_header: HashMap<String, Option<Result<Vec<String>>>>,
    /// The other files that an adapter's reader wants with the one it reads, by the latter's path:
    /// those of its [`siblings`](ContentReader::siblings) that the walk found. Their bodies are
    /// prefetched like any other.
    siblings: HashMap<String, Vec<String>>,
}

/// The files of earlier parts that lie directly in a folder above the part that is being indexed.
/// The rows about them are written, and this is what the files below can still ask for.
#[derive(Default)]
struct Above {
    /// The metadata to inherit.
    sidecars: Vec<SidecarInfo>,
    /// The paths of the registered files that BIDS associates with others, such as `events.tsv`.
    /// Only of those, because every part goes through them, and a folder can have a file for each
    /// image below it: MRIQC writes its reports like that.
    registered: Vec<String>,
    /// The files that a term map named. Among them are the images that a file further down can
    /// have rows about.
    projected: Vec<ImagingFile>,
}

impl Above {
    /// Go on from the part that `indexed` is about to the one that begins with `next`.
    /// `associations` are the schema's.
    fn enter(&mut self, next: &Path, indexed: Collected, associations: &Value) {
        let is_above = |path: &str| parts::is_above(Path::new(path), next);
        let can_be_target = |path: &str| {
            let name = path.rsplit('/').next().unwrap_or(path);
            bids_schema::associations::can_be_target(associations, name)
        };
        self.sidecars.retain(|s| is_above(&s.file_path));
        self.registered.retain(|path| is_above(path));
        self.projected.retain(|f| is_above(&f.file_path));

        let sidecars = indexed.sidecars.into_iter();
        self.sidecars
            .extend(sidecars.filter(|s| is_above(&s.file_path)));
        let extra = indexed.registry_extra.iter().map(|e| &e.file_path);
        let registered = extra.chain(indexed.imaging_files.iter().map(|f| &f.file_path));
        self.registered.extend(
            registered
                .filter(|path| is_above(path) && can_be_target(path))
                .cloned(),
        );
        let projected = indexed.imaging_files.into_iter();
        self.projected
            .extend(projected.filter(|f| f.projected.is_some() && is_above(&f.file_path)));
    }
}

#[derive(Clone)]
struct ImagingFile {
    dataset_id: String,
    file_path: String,
    /// The term-map projection for this file, serialized, or `None` for a BIDS-named
    /// file (whose concepts the generated columns read straight off `file_path`).
    ///
    /// A projected path carries almost none of its concepts in its name, so without
    /// this the `FileFacts` a term map computed would be used to pick an ingestion
    /// rule and then thrown away — leaving the row's `datatype`/`suffix`/entity
    /// columns NULL. Lands in the `projected` column that
    /// `Schema::generated_bids_columns` makes the concept columns fall back from.
    projected: Option<Value>,
}

/// A term-mapped file whose rows describe images: the timing of a run's events, its head motion, a
/// scan's gradients.
struct Companion {
    file_path: String,
    /// The `meta.associations` entry that leads to it from the images, as the policy of its table
    /// names it ([`Describes`](crate::schema::ingestion::Describes)).
    association: String,
    entities: BTreeMap<String, String>,
}

/// A walked file that is not a primary data file, held until the registry is written
/// (docs/adr/0006).
///
/// `dataset_id` and `root_uri` are not on it: a run resolves one of each, so carrying them per
/// row would clone two strings per file for values the flush already has.
#[derive(Clone)]
struct RegistryEntry {
    /// Relative to this run's ingest root.
    file_path: String,
    /// What a term map projected onto this file, if one claimed it — the same value an
    /// [`ImagingFile`] carries, kept so a non-data projected file still answers concept
    /// queries through the registry.
    projected: Option<Value>,
}

/// Serialize the concepts a term map projected onto a file, for the `projected` column.
///
/// `extension` is stored only where the term map read it differently from the file's name.
/// Anywhere else it would cost every row's JSON a key to restate what the generated column
/// already computes. `None` when the projection is empty, so a mapping that binds nothing
/// writes no JSON at all.
///
/// Returns the `Value` itself rather than serialized text: handing the appender a
/// `Value::String` of JSON stores a JSON *string* (`"{\"seg\":\"wmparc\"}"`, whose
/// `json_type` is VARCHAR), and `json_extract_string` then returns NULL for every key.
fn projected_json(rel_path: &str, facts: &FileFacts) -> Option<Value> {
    let mut map = serde_json::Map::new();
    for (k, v) in &facts.entities {
        map.insert(k.clone(), Value::String(v.clone()));
    }
    if let Some(dt) = &facts.datatype {
        map.insert("datatype".to_string(), Value::String(dt.clone()));
    }
    if let Some(sfx) = &facts.suffix {
        map.insert("suffix".to_string(), Value::String(sfx.clone()));
    }
    if let Some(ext) = &facts.extension
        && filename_extension(rel_path) != Some(ext)
    {
        map.insert("extension".to_string(), Value::String(ext.clone()));
    }
    if map.is_empty() {
        return None;
    }
    Some(Value::Object(map))
}

/// What a term map said about the file at `rel_path`, read back from its [`projected_json`].
fn projected_facts(rel_path: &str, projected: &Value) -> FileFacts {
    let mut facts = FileFacts::of_name(rel_path);
    for (name, value) in projected.as_object().into_iter().flatten() {
        if let Some(value) = value.as_str() {
            facts.state(name, value);
        }
    }
    facts
}

/// The context that a routing or ingestion selector is evaluated in, for a file that a term map
/// described. `leading` is its path relative to the dataset root with a slash in front, which is
/// how selectors spell a path.
fn projected_context<'a>(
    leading: &'a str,
    facts: &'a FileFacts,
    dataset_type: Option<&'a str>,
) -> FileContext<'a> {
    FileContext {
        path: leading,
        datatype: facts.datatype.as_deref(),
        suffix: facts.suffix.as_deref(),
        extension: facts.extension.as_deref(),
        sidecar: &Value::Null,
        dataset_type,
    }
}

/// One parsed gradient file, held until the file registry has been written (the `bvals`/
/// `bvecs` foreign key needs its row to exist).
///
/// An enum rather than a struct of four `Option`s because a path is a `.bval` **or** a
/// `.bvec`, never both. The old shape keyed a struct by the *image* path so the two files
/// could meet in it — which is exactly the bug: a pair split across inheritance levels
/// hashed to different keys and both halves were dropped. Nothing pairs them at write time
/// any more; the `diffusion` view does it through the image they are associated with.
enum PendingGradient {
    Bvals(Vec<f64>),
    Bvecs(Vec<f64>, Vec<f64>, Vec<f64>),
}

struct SidecarInfo {
    dataset_id: String,
    file_path: String, // Relative path in dataset
    entities: HashMap<String, String>,
    suffix: String,
    content: Value,
}

/// Collected sidecars indexed by `(dataset_id, suffix, directory)`, for BIDS inheritance.
///
/// Inheritance asks, of a given file, which sidecars apply: same dataset and suffix,
/// directory an ancestor of the file's, entities a subset of the file's. Keying on all
/// three of those makes the answer a handful of lookups — one per ancestor directory —
/// where indexing on dataset and suffix alone left the directory test as a scan over
/// every same-suffix sidecar. In ordinary raw BIDS each run ships its own `_bold.json`,
/// so that bucket holds one sidecar per data file and the scan was quadratic in dataset
/// size.
struct SidecarIndex<'a> {
    sidecars: Vec<&'a SidecarInfo>,
    by_dir: HashMap<(&'a str, &'a str, &'a Path), Vec<usize>>,
}

impl<'a> SidecarIndex<'a> {
    fn new(sidecars: impl IntoIterator<Item = &'a SidecarInfo>) -> Self {
        let sidecars: Vec<&'a SidecarInfo> = sidecars.into_iter().collect();
        let mut by_dir: HashMap<(&'a str, &'a str, &'a Path), Vec<usize>> = HashMap::new();
        for (i, s) in sidecars.iter().copied().enumerate() {
            let dir = Path::new(&s.file_path)
                .parent()
                .unwrap_or_else(|| Path::new(""));
            by_dir
                .entry((s.dataset_id.as_str(), s.suffix.as_str(), dir))
                .or_default()
                .push(i);
        }
        Self { sidecars, by_dir }
    }

    /// The metadata applying to `rel_path`, merged under BIDS inheritance.
    ///
    /// The *nearer* sidecar wins. Visiting the file's ancestor directories
    /// shallowest-first and merging in that order lets a deeper sidecar overwrite a
    /// shallower one, matching the tree-based reference resolver — and it replaces a
    /// sort by directory depth, since the visit order *is* depth order. Two sidecars at
    /// equal depth necessarily share a directory, so that tie is broken within a bucket,
    /// by entity count (the invalid-BIDS case of two sidecars side by side).
    fn merged(
        &self,
        dataset_id: &str,
        rel_path: &str,
        suffix: &str,
        entities: &HashMap<String, String>,
        scratch: &mut Vec<usize>,
    ) -> serde_json::Map<String, Value> {
        let dir = Path::new(rel_path)
            .parent()
            .unwrap_or_else(|| Path::new(""));
        // `ancestors()` runs deepest-first; collect and reverse.
        let mut ancestors: Vec<&Path> = dir.ancestors().collect();
        ancestors.reverse();

        scratch.clear();
        for ancestor in ancestors {
            let Some(candidates) = self.by_dir.get(&(dataset_id, suffix, ancestor)) else {
                continue;
            };
            let start = scratch.len();
            // Dataset, suffix, and directory are all answered by the key; all that is
            // left is the entity-subset test.
            scratch.extend(candidates.iter().copied().filter(|&i| {
                self.sidecars[i]
                    .entities
                    .iter()
                    .all(|(key, value)| entities.get(key) == Some(value))
            }));
            // Path is the secondary key, not decoration: entity count alone leaves two
            // equally-specific sidecars in the same directory ordered by *arrival*, so
            // nearest-wins would silently depend on the order they were read in. Sorting on the
            // path makes the winner a property of the dataset instead.
            scratch[start..].sort_by_key(|&i| {
                (
                    self.sidecars[i].entities.len(),
                    self.sidecars[i].file_path.as_str(),
                )
            });
        }

        let mut merged = serde_json::Map::new();
        for &i in scratch.iter() {
            if let Value::Object(map) = &self.sidecars[i].content {
                for (k, v) in map {
                    merged.insert(k.clone(), v.clone());
                }
            }
        }
        merged
    }
}

/// What matching a sidecar to a data file needs to know about that file: which dataset
/// and suffix it belongs to, and what its filename names. Precomputed so the orphan
/// check parses each data file's entities once rather than once per sidecar.
struct DataFileFacts<'a> {
    dataset_id: &'a str,
    suffix: String,
    entities: HashMap<String, String>,
}

/// Data files indexed by `(dataset_id, suffix, ancestor directory)` — each file
/// registered under *every* directory it sits at or below.
///
/// The orphan check asks "is there a data file at or below this sidecar's directory?",
/// which the reverse index (file → its own directory) could only answer by scanning
/// every same-suffix file and testing the prefix — quadratic once a dataset has one
/// sidecar per run. Registering each file under its ancestors instead costs one entry
/// per path component and turns the question into a single lookup.
type DataFilesByDir<'a> = HashMap<(&'a str, &'a str, &'a Path), Vec<usize>>;

/// Whether `sidecar` describes any indexed data file, by the same rule inheritance uses:
/// same dataset and suffix, the data file at or below the sidecar's directory (both
/// already answered by the index key), and the sidecar's entities a subset of the data
/// file's.
fn describes_a_data_file(
    sidecar: &SidecarInfo,
    by_dir: &DataFilesByDir,
    facts: &[DataFileFacts],
) -> bool {
    let dir = Path::new(&sidecar.file_path)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    let key = (sidecar.dataset_id.as_str(), sidecar.suffix.as_str(), dir);
    let Some(candidates) = by_dir.get(&key) else {
        return false;
    };
    candidates.iter().any(|&i| {
        sidecar
            .entities
            .iter()
            .all(|(key, value)| facts[i].entities.get(key) == Some(value))
    })
}

/// A headerless continuous recording (`*_physio.tsv.gz`, `*_stim.tsv.gz`,
/// `*_physioevents.tsv.gz`, `*_motion.tsv`) deferred to the flush phase: its column
/// names come from the merged sidecar's `Columns` (or, for motion, the associated
/// `_channels.tsv`), which is only known once every sidecar of the part has been collected.
struct PendingRecording {
    dataset_id: String,
    rel_path: String,
    suffix: String,
    entities: HashMap<String, String>,
}

/// A matrix-engine file deferred for batched ingestion.
///
/// The per-file path issued three statements each — a preflight, a `DELETE` and an `INSERT` —
/// and DuckDB re-planned all three, because the catalog keeps changing inside the ingest's open
/// transaction. On a 1,000-subject FreeSurfer tree that is 9,000 files and about 70% of the run.
struct PendingMatrix {
    /// The target table; every file sharing it also shares its column mapping and its ordering
    /// policy, so the table name is the whole batch key.
    table: String,
    /// Dataset-relative path, for diagnostics.
    rel_path: String,
    /// Absolute local path or `s3://` URL, joined back through the emitted `__src` column.
    source: String,
    /// This file's registry key, carried into the batch's join map.
    file_key: Uuid,
    /// Materialized concept values for this file, in `materialized_concepts` order. A non-BIDS
    /// path encodes nothing in its name, so these come from the projection rather than the path.
    concepts: Vec<Option<String>>,
}

/// How many accumulated adapter-reader rows force an early flush of one table.
///
/// A bound on memory. The rows are only ever appended, so flushing early is equivalent to
/// flushing at the end, unless DuckDB refuses a row: then all that are appended with it are lost
/// (see [`BidsParser::flush_reader_table`]). Sized so a wide FreeSurfer tree holds tens of MB, not
/// all that the files of a part say.
const READER_ROW_WINDOW: usize = 20_000;

/// A header-bearing tabular file deferred so it can be ingested in a **batch** with its
/// siblings (Lever 1b). Files of one table whose headers name the same columns go into one
/// `read_csv([f1,…,fN])` INSERT rather than N, which amortizes the fixed per-file `read_csv`
/// setup — open, plan, state-machine build and teardown — over the whole group.
///
/// **Every** routed tabular file is deferred, whatever its [`RowIdentity`]. `sessions` and
/// `scans` need a per-file value the batch cannot derive from the rows themselves, so it
/// travels with the file in [`Self::aux`]; and because the keyed tables are read after the
/// stub rows have been synthesized, they insert with `INSERT OR REPLACE` so
/// the file's own row wins (see [`BidsParser::flush_tabular`]).
struct PendingTabular {
    /// The table that its rows go to.
    table: String,
    /// Dataset-relative path (→ `file_path`).
    rel_path: String,
    /// Canonical local path or `s3://` URL, passed to
    /// `read_csv` and joined back to `rel_path` through the emitted `__src` column — named
    /// that rather than taking `filename=true`'s default because `scans.tsv` has a literal
    /// `filename` column of its own (see [`build_tabular_batch_select`]).
    source: String,
    /// The per-file value this table's row identity needs, carried into the batch's
    /// path map: the containing directory for a `PerFile` table (whose `file_path` is
    /// built from its `filename` column), or the `sub-…` label for a session table.
    /// Empty when the identity needs neither.
    aux: String,
    /// The file's own column names, in file order (see [`tsv_header_from_line`]). With the
    /// table they are the batch key, so every file in a group declares the same columns to
    /// one `read_csv`, and `other_data` stays exact (no `union_by_name` NULL fillers). Those of a
    /// keyed table's file are filled in at the end of the run.
    columns: Vec<String>,
}

impl BidsParser {
    /// A parser for one ingest root, with everything the walk needs settled up front.
    ///
    /// `dataset_id` is the caller's *assertion* that this root belongs to that dataset, and is
    /// treated as one. `None` infers it instead — the root `dataset_description.json`'s `Name`,
    /// falling back to the root directory or S3 prefix name — and an inferred id that collides
    /// with a dataset already in the catalog is refused unless the two descriptions agree
    /// (ADR 0005), because a pipeline writes its own name into `Name` identically for every
    /// study it processes.
    ///
    /// `schema` must be the *effective* schema already — base plus every overlay, ingestion
    /// fragment and term map this catalog uses — since the parser reads it and never augments
    /// it. `s3_httpfs` is `Some` only for an `s3://` root
    /// ([`crate::s3::S3FileSystem::httpfs`] builds it) and is applied at the start of
    /// [`Self::parse`], not here. `apply_bidsignore = false` (`--no-bidsignore`) stops both the
    /// walk and the parser filtering, which is how a pipeline's deliberately hidden outputs get
    /// indexed. `stat_files = false` (`--no-stat`) leaves `size_bytes`/`mtime_ns` NULL on every
    /// registry row, which downgrades `verify` to a presence check.
    ///
    /// Everything else takes a default: `attached` tenure ([`Self::with_tenure`]), no term maps
    /// ([`Self::with_term_maps`]), no declared sources ([`Self::with_declared_sources`]), and
    /// the readers bidslake ships. Construction opens the in-memory read-preflight connection
    /// eagerly, so it touches DuckDB — but never the dataset, which is not read until
    /// [`Self::parse`].
    pub fn new(
        fs: Box<dyn BidsFileSystem>,
        dataset_id: Option<String>,
        schema: Schema,
        s3_httpfs: Option<S3Httpfs>,
        apply_bidsignore: bool,
        stat_files: bool,
    ) -> Self {
        let datatypes = schema.datatypes().into_iter().collect();
        Self {
            fs,
            dataset_id,
            root_uri: String::new(),
            s3_httpfs,
            ignore_set: Gitignore::empty(),
            apply_bidsignore,
            stat_files,
            tenure: Tenure::default(),
            part_files: PART_FILES,
            walked: Vec::new(),
            stats: Vec::new(),
            part: Collected::default(),
            above: Above::default(),
            keyed_tabular: Vec::new(),
            recorded_undeclared: HashSet::new(),
            repeated_columns: BTreeMap::new(),
            schema,
            dataset_type: None,
            datatypes,
            datatypes_below: HashMap::new(),
            validator: Connection::open_in_memory().expect("open in-memory validator connection"),
            seen_participants: HashSet::new(),
            seen_sessions: HashSet::new(),
            term_maps: Vec::new(),
            desc_labels: Vec::new(),
            readers: readers::default_readers(),
            root_description_json: None,
            declared_sources: Vec::new(),
        }
    }

    /// Assert that this run's root is bidslake-managed (docs/adr/0007).
    ///
    /// A builder rather than another `new` parameter because it is the CLI's `--managed` and
    /// nothing else: every other construction — tests, benches, embedders — wants the
    /// `attached` default, which is the tier that promises nothing beyond durability.
    #[must_use]
    pub fn with_tenure(mut self, tenure: Tenure) -> Self {
        self.tenure = tenure;
        self
    }

    /// Record CLI `--source-dataset` references as `declared` cross-dataset links, so a
    /// dataset with no `SourceDatasets` DOI can still be tied to a catalog dataset.
    pub fn with_declared_sources(mut self, sources: Vec<String>) -> Self {
        self.declared_sources = sources;
        self
    }

    /// Index `files` files at a time (5,000 if this is not called), and so set how much of the
    /// dataset is held in memory at once.
    ///
    /// What the catalog says does not depend on it. A part can be larger, because no folder is
    /// divided.
    #[must_use]
    pub fn with_part_files(mut self, files: usize) -> Self {
        self.part_files = files;
        self
    }

    /// Attach term maps that recognize standardized non-BIDS files (FreeSurfer, …).
    /// Ordinary BIDS ingestion configures none, so the classify hot path in
    /// `process_file` short-circuits on an empty term-map list.
    pub fn with_term_maps(mut self, term_maps: Vec<TermMap>) -> Self {
        self.desc_labels = vec![BTreeSet::new(); term_maps.len()];
        self.term_maps = term_maps;
        self
    }

    /// Teach the read-preflight [`Self::validator`] connection to open `s3://` URLs, from
    /// the [`S3Httpfs`] given to [`Self::new`], so its `read_csv` sniff can read the files
    /// the write connection reads. Called once at the start of [`Self::parse`]. A no-op for
    /// a local root.
    fn configure_s3_httpfs(&self) -> Result<()> {
        if let Some(cfg) = &self.s3_httpfs {
            crate::s3::configure_httpfs(&self.validator, cfg)?;
            // This connection reads a file once, unless another one in its batch cannot be read, or
            // a recording has one column more than names. So keeping the contents would be of
            // little use.
            self.validator
                .execute_batch("SET GLOBAL enable_external_file_cache = false;")
                .context("turn off the preflight connection's cache of remote files")?;
        }
        Ok(())
    }

    /// The first `line` that DuckDB reads in this [`csv_file`](Self::csv_file) and for which
    /// `condition` is true, if there is one. It is read on the throwaway [`Self::validator`]
    /// connection, so that a file that DuckDB cannot open can't poison the main ingest transaction.
    ///
    /// The line comes whole, as the `matrix` engine reads it (`non_poisoning_read_flags_lines!`),
    /// except that a `#` starts no comment and `n/a` is not NULL.
    ///
    /// `LIMIT 1` lets a streaming read stop at its first row, so this vouches for one file's
    /// opening, not for every file in a list: see [`Self::preflight_whole_read`].
    fn first_csv_line(&self, file: &str, condition: &str) -> duckdb::Result<Option<String>> {
        let sql = format!(
            "SELECT line FROM read_csv([{file}], header=false, auto_detect=false, \
             columns={{'line': 'VARCHAR'}}, delim='\\x1e', quote='', escape='', \
             strict_mode=false, ignore_errors=true, hive_partitioning=false, parallel=false) \
             WHERE {condition} LIMIT 1"
        );
        self.validator
            .query_row(&sql, [], |row| row.get(0))
            .optional()
    }

    /// Read every row of this `read_csv(...)` call on the throwaway [`Self::validator`]
    /// connection, and return DuckDB's error if it cannot. This is the `matrix` engine's
    /// preflight, for its batched windows and its per-file fallback alike; the error is what
    /// the fallback's warning reports.
    ///
    /// `count(*)` has to consume every row, so every file in the read is opened and read to its
    /// end. [`Self::first_csv_line`]'s `LIMIT 1` can stop at the first row, and a multi-file read
    /// yields rows from whichever files it opens first. The ordered read's `MATERIALIZED` CTE
    /// does not change that: DuckDB 2.0.1 streams it rather than finishing it before `LIMIT`
    /// applies. Measured on `.par` files, with the 50th of 60 unreadable, a `LIMIT 1` probe of
    /// the ordered read passed on every run with DuckDB on 2 or 4 threads, and one of the
    /// unordered read (which no matrix table uses yet) passed on every run on 18. With the
    /// unreadable file past the 200th of 512, the ordered probe passed on every run on 18 threads
    /// too. The batched insert then fails on that file with an IO error, which aborts the whole
    /// ingest transaction under any invalidation policy.
    ///
    /// Pass the bare `read_csv(...)` call, not a read shaped on top of it. Counting the ordered
    /// read costs as much as the insert does: about 190 ms for a window of 512 `.par` files of
    /// 450 lines each, where the bare call takes about 25 ms.
    fn preflight_whole_read(&self, read_csv: &str) -> duckdb::Result<()> {
        let sql = format!("SELECT count(*) FROM {read_csv}");
        self.validator.query_row(&sql, [], |_| Ok(()))
    }

    /// This run's registry key for a dataset-relative path — the value every satellite table
    /// stores instead of `(dataset_id, file_path)`.
    ///
    /// `root_uri` is the run's, because a run walks exactly one root and every path it hands
    /// this is relative to that root.
    fn file_key(&self, dataset_id: &str, rel_path: &str) -> Uuid {
        file_id(dataset_id, &self.root_uri, rel_path)
    }

    /// One `file_registry` row (docs/adr/0006).
    ///
    /// `root_uri` comes from the run rather than the file: a run walks exactly one root, and
    /// that root is what this file's `file_path` is relative to. Together with `dataset_id`
    /// they give `file_id`, which is the key every satellite table points at.
    fn registry_row(&self, dataset_id: &str, file_path: &str, projected: Option<&Value>) -> Value {
        let mut row = serde_json::Map::new();
        row.insert(
            "file_id".to_string(),
            // The canonical hyphenated spelling, which is what `UUID` columns take and
            // what the Arrow bridge hands back (see [`file_id`]). `serde_json` has no
            // 128-bit number, so a string is the representation rather than a detour.
            Value::String(file_id(dataset_id, &self.root_uri, file_path).to_string()),
        );
        row.insert(
            "dataset_id".to_string(),
            Value::String(dataset_id.to_string()),
        );
        row.insert("root_uri".to_string(), Value::String(self.root_uri.clone()));
        row.insert(
            "file_path".to_string(),
            Value::String(file_path.to_string()),
        );
        // What the walk observed about the file itself. Absent for a file the backend could
        // not stat, and for every file under `--no-stat`: left out of the row rather than
        // written as a JSON null, so the column is NULL by the write path's own default and
        // "unknown" has one representation.
        if self.stat_files
            && let Some(st) = self.part.file_stats.get(file_path)
        {
            row.insert(
                "size_bytes".to_string(),
                Value::Number(st.size_bytes.into()),
            );
            row.insert("mtime_ns".to_string(), Value::Number(st.mtime_ns.into()));
        }
        // A status decided when the file was read, before this row existed to UPDATE.
        if let Some(status) = self.part.walk_status.get(file_path) {
            row.insert(
                "status".to_string(),
                Value::String(status.as_str().to_string()),
            );
        }
        if let Some(projected) = projected {
            row.insert("projected".to_string(), projected.clone());
        }
        Value::Object(row)
    }

    /// The dataset-relative path of every file that this part registers, and of [those above
    /// it](Above::registered): what a file of the part can be linked to by where it is.
    fn registered_paths(&self) -> HashSet<&str> {
        let extra = self.part.registry_extra.iter().map(|e| &e.file_path);
        let data = self.part.imaging_files.iter().map(|f| &f.file_path);
        let above = self.above.registered.iter();
        extra.chain(data).chain(above).map(String::as_str).collect()
    }

    /// Whether this run registers a file at `rel_path`: the walk found one, and no rule has it
    /// ignored.
    ///
    /// Asked about a path that another file names, whose own turn may be yet to come. So it takes
    /// the decisions of [`Self::process_file`] without looking at what that has registered.
    fn is_registered(&self, rel_path: &str) -> bool {
        if !parts::contains(&self.walked, rel_path) {
            return false;
        }
        let rule = if let Some((_, facts)) = self.project(rel_path) {
            let leading = format!("/{rel_path}");
            let context = projected_context(&leading, &facts, self.dataset_type.as_deref());
            self.schema.ingestion().classify(&context)
        } else {
            let name = read_entities(rel_path.rsplit('/').next().unwrap_or(rel_path));
            let datatype = bids_core::datatype::parent_datatype(rel_path, &self.datatypes);
            if rel_path.ends_with(".json") || is_primary_data(&name.extension, datatype) {
                return true;
            }
            self.companion_rule(rel_path, &name.suffix, &name.extension)
        };
        rule.is_none_or(|rule| rule.disposition != Disposition::Ignore)
    }

    /// The ingestion rule for a BIDS-named file that is neither a data file nor a `.json`.
    ///
    /// It is asked for by suffix and extension. `datatype` is intentionally not bound, so that a
    /// configured adapter's datatype-keyed rules can't claim ordinary BIDS files.
    fn companion_rule(
        &self,
        rel_path: &str,
        suffix: &str,
        extension: &str,
    ) -> Option<&IngestionRule> {
        self.schema.ingestion().classify(&FileContext {
            path: &format!("/{rel_path}"),
            datatype: None,
            suffix: Some(suffix),
            extension: Some(extension),
            sidecar: &Value::Null,
            dataset_type: self.dataset_type.as_deref(),
        })
    }

    /// Every file of the part, as registry rows: the non-data files that were collected, then the
    /// data files.
    ///
    /// A path in both lists is a `.json` that is a record of its own: one that other files can be
    /// linked to ([`Self::process_json_file`]), or a **promoted** metadata-only record — a sidecar
    /// whose data file the dataset does not ship (MRIQC), which `promote_orphan_sidecars` turns
    /// into a data file after the walk already registered it. Only the data-file copy is written,
    /// because both would have the same `file_id`.
    fn registry_rows(&self, dataset_id: &str) -> Vec<Value> {
        let data_paths: HashSet<&str> = self
            .part
            .imaging_files
            .iter()
            .map(|f| f.file_path.as_str())
            .collect();
        let mut rows =
            Vec::with_capacity(self.part.registry_extra.len() + self.part.imaging_files.len());
        rows.extend(
            self.part
                .registry_extra
                .iter()
                .filter(|e| !data_paths.contains(e.file_path.as_str()))
                .map(|e| self.registry_row(dataset_id, &e.file_path, e.projected.as_ref())),
        );
        rows.extend(
            self.part
                .imaging_files
                .iter()
                .map(|f| self.registry_row(&f.dataset_id, &f.file_path, f.projected.as_ref())),
        );
        rows
    }

    /// Bind this run's ingest root to `dataset_id`, and decide whether an existing dataset
    /// of that name is *this* dataset (docs/adr/0005).
    ///
    /// A dataset may have many roots — subject-sharded pipeline output, the normal way
    /// fMRIPrep and FreeSurfer are run at scale, is one logical dataset with one root per
    /// subject — so a second root is additive rather than refused. `root_id` is what keeps
    /// them apart: `file_path` is relative to the root it came from, and resolution joins
    /// through `dataset_roots`.
    ///
    /// Two roots is only unambiguous when the *user* said so. When `--dataset-id` was
    /// asserted, this trusts it and merely warns if the descriptions disagree. When the id
    /// was **inferred**, it cannot be trusted on its own: `Name` is not an identity —
    /// every fMRIPrep output declares `"fMRIPrep - fMRI PREProcessing workflow"`, the
    /// tool's name — so two unrelated studies infer the same id. There the descriptions
    /// must agree on [`IDENTITY_FIELDS`] before the roots merge; `SourceDatasets` is what
    /// actually separates those two studies.
    ///
    /// Returns this run's `root_uri`, now registered, and whether an earlier run had registered it
    /// already. If none had, the catalog holds no rows of this root's files, because a run
    /// registers its root in the same transaction that it writes them in.
    fn resolve_root(
        &self,
        db: &BidsDb,
        dataset_id: &str,
        id_was_asserted: bool,
    ) -> Result<(String, bool)> {
        let root_uri = self.fs.root();
        let existing = db.dataset_roots(dataset_id)?;

        // Re-indexing a root already registered: nothing to decide about *identity*. Still
        // re-register, because tenure may have been raised since — `--managed` on a re-index
        // has to take effect, and the attached default is a no-op here by construction.
        if existing.iter().any(|uri| uri == &root_uri) {
            db.register_dataset_root(dataset_id, &root_uri, self.tenure)?;
            return Ok((root_uri, true));
        }

        // A new root joining an existing dataset — the one genuinely ambiguous case.
        if !existing.is_empty() {
            let differing = self.description_mismatches(db, dataset_id)?;
            if !differing.is_empty() {
                if id_was_asserted {
                    // The user named the dataset, so the merge stands. Say what disagrees
                    // anyway: under an asserted id, a differing `Name` is the strongest
                    // signal available that --dataset-id was mistyped.
                    eprintln!(
                        "Warning: adding root {root_uri} to dataset {dataset_id:?}, whose \
                         dataset_description.json differs from the stored one ({}). \
                         Proceeding because --dataset-id was given; check it if that is a \
                         surprise.",
                        differing.join(", ")
                    );
                } else {
                    let roots = existing
                        .iter()
                        .map(|uri| format!("\n  {uri}"))
                        .collect::<String>();
                    anyhow::bail!(
                        "dataset {dataset_id:?} is already in this catalog with {} root(s):{roots}\n\
                         and its dataset_description.json differs from this run's ({}).\n\n\
                         The dataset name was inferred from that file, so bidslake cannot tell \
                         whether {root_uri} is another root of it or a different dataset. Say \
                         which:\n\n  \
                         --dataset-id {dataset_id:?}   another root of it\n  \
                         --dataset-id <other-name>     a different dataset",
                        existing.len(),
                        differing.join(", ")
                    );
                }
            }
        }

        db.register_dataset_root(dataset_id, &root_uri, self.tenure)?;
        Ok((root_uri, false))
    }

    /// Which of [`IDENTITY_FIELDS`] differ between this run's root
    /// `dataset_description.json` and the row already stored for `dataset_id`. Empty when
    /// they agree, and empty when there is no stored row yet (nothing to disagree with).
    ///
    /// Compared as parsed [`Value`]s rather than as text, so that two files carrying the
    /// same `SourceDatasets` with their keys in a different order still count as equal.
    /// The stored side is text because these are `VARCHAR` columns — `row_values` writes an
    /// array or object into one as compact JSON — so it is parsed back before comparing.
    fn description_mismatches(&self, db: &BidsDb, dataset_id: &str) -> Result<Vec<&'static str>> {
        let cols = IDENTITY_FIELDS
            .iter()
            .map(|f| quote_ident(f))
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = db.conn.prepare(&format!(
            "SELECT {cols} FROM dataset_description WHERE dataset_id = ? LIMIT 1"
        ))?;
        let stored: Option<Vec<Option<String>>> = stmt
            .query_map([dataset_id], |r| {
                (0..IDENTITY_FIELDS.len())
                    .map(|i| r.get::<_, Option<String>>(i))
                    .collect()
            })?
            .next()
            .transpose()?;
        let Some(stored) = stored else {
            return Ok(Vec::new());
        };

        let incoming = self.root_description_json.as_ref();
        Ok(IDENTITY_FIELDS
            .iter()
            .zip(stored)
            .filter(|(field, have)| {
                let want = incoming
                    .and_then(|d| d.get(**field))
                    .filter(|v| !v.is_null());
                !stored_matches(have.as_deref(), want)
            })
            .map(|(field, _)| *field)
            .collect())
    }

    /// Run the whole ingest into `db`: walk the dataset, then index one part of it after the
    /// other.
    ///
    /// `db` must already carry this run's [`Schema`] (via [`BidsDb::create_tables`]), and the
    /// caller owns the transaction — `main` wraps this call in one, which is what makes a
    /// failed run leave no half-written catalog behind. Nothing here commits.
    ///
    /// Per-file trouble is a warning on stderr, never an error: an unparseable
    /// `dataset_description.json`, a TSV that `read_csv` cannot open, a content reader that
    /// fails, a file that disappeared between the walk and the read. Where the catalog can say
    /// so it does — a failed tabular batch, or a tabular file that cannot be read, leaves
    /// `status = 'failed'` on those rows — and the run carries on. What *does* return `Err` is
    /// the small set of writes every other table depends on: the file registry, the file
    /// associations, the gradient payloads, plus a dataset id that cannot be resolved
    /// unambiguously (see [`Self::new`]).
    ///
    /// The ordering is load-bearing rather than incidental. The descriptions are read first,
    /// because the dataset's id and type decide what becomes of every other file. The root is
    /// registered as soon as the id is settled, before any per-file pass, so a refused id costs no
    /// writes. A re-index clears what earlier runs wrote for the files it found before it writes a
    /// row of its own, because the clear could not tell the two apart. And what is about files
    /// of any part waits for the last one.
    pub async fn parse(&mut self, db: &BidsDb) -> Result<()> {
        // Whether the caller named the dataset. Captured before the walk resolves an
        // inferred one, because `resolve_root` treats the two differently: an asserted id
        // is the user's claim that this root belongs to that dataset, an inferred one is
        // only a `Name` — which pipelines reuse across every study they process.
        let id_was_asserted = self.dataset_id.is_some();

        // Configure httpfs on the read-preflight connection (if this is an S3
        // ingest) before any `read_csv` sniff runs. No-op for local datasets.
        self.configure_s3_httpfs()?;

        self.walk().await?;
        let description = self.read_descriptions().await?;
        let dataset_id = self.settle_dataset_id();

        // The id is settled, so this root can be bound to it — additively, since a dataset
        // may have many roots. Deliberately here rather than before the walk: an inferred
        // id does not exist until now, and it is the inferred case that needs deciding.
        let (root_uri, indexed_before) = self.resolve_root(db, &dataset_id, id_was_asserted)?;
        self.root_uri = root_uri;

        // A first index of a root has no earlier rows to clear, and does not pay for looking.
        let cleared = if indexed_before {
            let _process = timing::scope(Phase::Process);
            let _t = timing::scope(Phase::ClearOldRows);
            let found = self
                .walked
                .iter()
                .map(|path| self.file_key(&dataset_id, &path.to_string_lossy()));
            Some(db.clear_files(&self.schema, found)?)
        } else {
            None
        };
        self.write_description(db, &dataset_id, description)?;

        // For all files at once, because one listing in S3 answers for up to 1,000 of them. The
        // sizes are needed there in any case: without them, reading a table takes one more request.
        if self.stat_files || self.s3_httpfs.is_some() {
            let _t = timing::scope(Phase::Stat);
            timing::count(Counter::Stats, self.walked.len() as u64);
            self.stats = self.fs.stat_many(&self.walked).await?;
        }

        let parts = parts::divide(&self.walked, &self.datatypes, self.part_files);
        let (mut data_files, mut promoted) = (0, 0);
        for part in &parts {
            if parts.len() > 1 {
                println!(
                    "Indexing files {} to {} of {}...",
                    part.start + 1,
                    part.end,
                    self.walked.len()
                );
            }
            self.index_part(db, &dataset_id, part.clone(), indexed_before)
                .await?;
            let indexed = std::mem::take(&mut self.part);
            data_files += indexed.imaging_files.len();
            promoted += indexed.promoted;
            if let Some(next) = self.walked.get(part.end) {
                db.forget_remote_files()?;
                self.above.enter(next, indexed, self.schema.associations());
            }
        }
        if promoted > 0 {
            println!(
                "Promoted {promoted} metadata-only record(s): sidecars whose data file this \
                 dataset does not ship."
            );
        }

        self.flush_keyed_tabular(db, &dataset_id).await?;
        for ((_, names), (first, files)) in &self.repeated_columns {
            eprintln!(
                "Warning: {files} file(s) repeat column(s) {names:?} in their header, such as \
                 {first}; only the first column of each name is ingested"
            );
        }

        let _finalize = timing::scope(Phase::Finalize);
        // What the labels of the run's files mean, where an adapter says so. A catalog without a
        // term map has none of this, and no `projected` column to look labels up in.
        let unused_descriptions = if self.term_maps.is_empty() {
            None
        } else {
            db.replace_adapter_descriptions(
                &self.schema,
                &dataset_id,
                &self.root_uri,
                &self.explained_labels(),
            )?
        };

        // Cross-dataset links: record what this dataset declares it came from and what it
        // *is*, for the query-time `dataset_relations` view (docs/adr/0003).
        self.record_links(db, &dataset_id)?;

        // An empty catalog is almost always a `.bidsignore` that hid the very files the
        // caller wanted. MRIQC, for instance, lists its own `*_T1w.json`/`*_bold.json`
        // IQMs there (they are deliberately not valid BIDS on their own), so a plain
        // index silently yields nothing. Say so, rather than reporting success over an
        // empty database.
        if data_files == 0 && self.apply_bidsignore && self.ignore_set.num_ignores() > 0 {
            eprintln!(
                "Note: no data files were indexed, and this dataset's .bidsignore is in \
                 force. Pipelines hide their non-standard outputs there (MRIQC hides the \
                 very JSON sidecars holding its metrics); re-run with --no-bidsignore to \
                 index them."
            );
        }

        let mut removed: Vec<RemovedRows> = Vec::new();
        if let Some(cleared) = cleared {
            removed = db.rows_not_replaced(cleared)?;
        }
        removed.extend(unused_descriptions);
        self.report_removed_rows(&removed);

        Ok(())
    }

    /// Find the files that this run looks at, and the datatype folders that they are in.
    async fn walk(&mut self) -> Result<()> {
        // Opt-in phase accounting (`BIDSLAKE_TIMING`); see `crate::timing`.
        let _t = timing::scope(Phase::Walk);

        // Load .bidsignore patterns before parsing (unless `--no-bidsignore`, which
        // leaves `ignore_set` empty so nothing is filtered on the parser side either).
        if self.apply_bidsignore {
            self.load_bidsignore().await?;
        }

        // Pseudo-file extensions (`.ds/`, `.ome.zarr/`, …) from the schema, so opaque BIDS
        // directories are emitted as single files (and become association sources).
        let pseudo_exts = bids_schema::pseudo_file_extensions(self.schema.raw());
        let mut files = self.fs.walk(&pseudo_exts, self.apply_bidsignore).await?;
        timing::count(Counter::Files, files.len() as u64);

        // Skip dotfiles, and what matches a .bidsignore pattern. `matched_path_or_any_parents`
        // applies gitignore semantics — crucially it also tests parent dirs, so a
        // directory pattern like `logs/` excludes everything beneath it.
        files.retain(|path| {
            let file_name = path.file_name().unwrap().to_str().unwrap();
            !file_name.starts_with('.')
                && !self
                    .ignore_set
                    .matched_path_or_any_parents(path, false)
                    .is_ignore()
        });
        files.sort_unstable_by(|a, b| parts::order(a, b));
        // Two files can have one path. A file called `anat\T1w.nii.gz`, as some programs unpack a
        // ZIP archive from Windows, has that of the `T1w.nii.gz` in `anat/`. The catalog can only
        // have one of them.
        files.dedup_by(|a, b| a.as_os_str() == b.as_os_str());

        // Tell the folders above each datatype directory of it, so that a tabular file sitting
        // there (a session- or subject-level channels.tsv) can still be routed.
        let datatype = |folder: &Path| {
            let name = folder.file_name()?.to_str()?;
            self.datatypes.contains(name).then(|| name.to_string())
        };
        let mut last = Path::new("");
        for path in &files {
            // A link to a folder is listed like a file, because the walk does not follow it.
            let folder = match datatype(path) {
                Some(_) => path,
                None => path.parent().unwrap_or(path),
            };
            // The files of a folder come one after the other.
            if folder == last {
                continue;
            }
            last = folder;
            for directory in folder.ancestors() {
                let Some(name) = datatype(directory) else {
                    continue;
                };
                for above in directory.ancestors().skip(1) {
                    let below = self.datatypes_below.entry(above.to_path_buf()).or_default();
                    below.insert(name.clone());
                }
            }
        }
        self.walked = files;
        Ok(())
    }

    /// Read every `dataset_description.json`, and take from them what the rest of the run needs:
    /// the dataset's id if the caller did not name it, its type, and what
    /// [`Self::resolve_root`] compares and [`Self::record_links`] records.
    ///
    /// Returns the one to store: the shallowest, and so the dataset's own if it has one. A nested
    /// one, under `derivatives/` say, describes a *different* dataset. One that a term map claims
    /// is not stored here, but ingested like the producer's other files.
    async fn read_descriptions(&mut self) -> Result<Option<Value>> {
        let _t = timing::scope(Phase::Prefetch);
        let mut paths: Vec<&PathBuf> = self
            .walked
            .iter()
            .filter(|path| path.ends_with(DESCRIPTION_FILE))
            .collect();
        // Shallowest-first, so the dataset root wins. Depth alone does not order them:
        // `derivatives/fmriprep/` and `derivatives/mriqc/` sit at the same depth, and the first
        // *parseable* one supplies the inferred `dataset_id`. Left to arrival order that is a
        // walk-order dependency in the one place it is most visible — which dataset the catalog
        // thinks it ingested — so the path breaks the tie.
        paths.sort_by_key(|path| (path.components().count(), *path));
        let contents: Vec<Result<String>> = futures::stream::iter(&paths)
            .map(|path| self.fs.read_to_string(path))
            .buffered(crate::concurrency::data())
            .collect()
            .await;

        let mut own = None;
        for (path, content) in paths.into_iter().zip(contents) {
            timing::count(Counter::BodiesRead, 1);
            let is_claimed = self.project(&path.to_string_lossy()).is_some();
            let content = match content {
                // A producer's file that cannot be read gets a warning when its turn comes.
                Err(_) if is_claimed => continue,
                content => content?,
            };
            let description: Value = match serde_json::from_str(&content) {
                Ok(description) => description,
                Err(e) => {
                    eprintln!(
                        "Warning: skipping unparseable dataset_description.json at {}: {}",
                        path.display(),
                        e
                    );
                    continue;
                }
            };
            if self.dataset_id.is_none()
                && let Some(name) = description.get("Name").and_then(|v| v.as_str())
            {
                println!("Using dataset name from dataset_description.json: {}", name);
                self.dataset_id = Some(name.to_string());
            }
            if self.root_description_json.is_none() {
                self.root_description_json = Some(description.clone());
            }
            if is_claimed {
                continue;
            }
            // The `derivatives.*` tabular selectors (dseg lookups) gate on it.
            if self.dataset_type.is_none()
                && let Some(dt) = description.get("DatasetType").and_then(|v| v.as_str())
            {
                self.dataset_type = Some(dt.to_string());
            }
            own.get_or_insert(description);
        }
        Ok(own)
    }

    /// The id of the dataset: the caller's, or the `Name` that [`Self::read_descriptions`] found,
    /// or else the name of the root's folder.
    fn settle_dataset_id(&mut self) -> String {
        if let Some(id) = &self.dataset_id {
            return id.clone();
        }
        // For S3, root might be s3://bucket/prefix/
        // We can try to extract the last part of the prefix
        let root = self.fs.root();
        let dir_name = if root.starts_with("s3://") {
            root.trim_end_matches('/')
                .split('/')
                .next_back()
                .unwrap_or("unknown")
                .to_string()
        } else {
            Path::new(&root)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        };

        println!("Using directory/prefix name as dataset_id: {}", dir_name);
        self.dataset_id = Some(dir_name.clone());
        dir_name
    }

    /// Store the dataset's description.
    ///
    /// Every ingested dataset gets a `dataset_description` row, even one that has no
    /// `dataset_description.json` — the normal case for a dataset ingested through a
    /// layout adapter (FreeSurfer `recon-all`, …), which by definition has none. The row
    /// then holds nothing but the id, and that is the point: `lake.datasets()` reads this
    /// table, and the wide `files` view LEFT JOINs it, so without a row an adapter
    /// dataset would be absent from both. (Resolution does not depend on it — the roots
    /// are in `dataset_roots`.)
    fn write_description(
        &self,
        db: &BidsDb,
        dataset_id: &str,
        description: Option<Value>,
    ) -> Result<()> {
        let id = Value::String(dataset_id.to_string());
        let Some(mut description) = description else {
            // Inserted only if there is none, so that it never replaces a real description.
            let row = serde_json::json!({ "dataset_id": id });
            return db
                .insert(&self.schema, "dataset_description", &row)
                .with_context(|| {
                    format!("inserting synthesized dataset_description for {dataset_id}")
                });
        };
        if let Value::Object(ref mut map) = description {
            map.insert("dataset_id".to_string(), id);
        }
        // Replace rather than defer to whatever is stored (the `eh-04` follow-up). A
        // dataset's description is re-read on every index run, so first-writer-wins meant a
        // re-index kept a stale row: a `dataset_description.json` added or corrected since
        // the first run never reached the catalog. It matters more now that a dataset can
        // have several roots, since every one of them re-states this row.
        db.insert_or_replace(&self.schema, "dataset_description", &description)
            .with_context(|| format!("inserting dataset_description for {dataset_id}"))
    }

    /// Index one part of the dataset: read its files, and write everything about them except the
    /// rows of the keyed tables. `part` is where they are in [`Self::walked`], and `indexed_before`
    /// whether an earlier run may have registered them already.
    ///
    /// The registry is written first, because other tables have foreign keys to it, and because
    /// the status of a file that could not be read is an UPDATE of its row there. Inheritance
    /// comes after that, because a merged sidecar row cannot be built until every sidecar that
    /// might apply has been read. The recordings come last: their columns are named by those
    /// sidecars, or by the channels tables that the tabular flush wrote.
    async fn index_part(
        &mut self,
        db: &BidsDb,
        dataset_id: &str,
        part: Range<usize>,
        indexed_before: bool,
    ) -> Result<()> {
        let files = self.walked[part.clone()].to_vec();
        if let Some(stats) = self.stats.get(part) {
            self.part.file_stats = files
                .iter()
                .zip(stats)
                .filter_map(|(p, st)| Some((p.to_string_lossy().into_owned(), (*st)?)))
                .collect();
        }

        // Concurrently prefetch the file contents the serial pass will read —
        // JSON sidecars (full) and TSV headers (first line). On a network
        // filesystem these are per-file round-trips; reading them with bounded
        // concurrency overlaps the latency instead of paying it one file at a time.
        // Warm local disk sees a negligible change.
        {
            let _t = timing::scope(Phase::Prefetch);
            self.prefetch_contents(&files).await;
        }

        // Starts after the prefetch, so `process` is the serial pass alone.
        let process_phase = timing::scope(Phase::Process);
        for path in &files {
            self.process_file(path, db, dataset_id).await?;
        }

        // The prefetch caches are dead once the pass is done: every reader of
        // `content_cache`/`tabular_header` is inside it. Those readers take their entry
        // rather than copying it (see `take_cached`), so this drops only what nothing took.
        self.part.content_cache = HashMap::new();
        self.part.tabular_header = HashMap::new();

        // A metadata-only derivative (MRIQC's IQM sidecars, …) ships no data file for its
        // records, so promote those sidecars to data files before anything is written. Runs
        // here because orphanhood is decided against every data file that the sidecar could
        // describe, and the registry write below folds `imaging_files` in — the
        // promoted file's row must be settled first.
        self.promote_orphan_sidecars();

        // The registry, before any table that points at it (docs/adr/0006) — including the
        // batched tabular flush below.
        //
        // Fatal, not a warning. Every table below points at the registry, so a run that
        // failed to write it has produced no catalog at all — and swallowing the error
        // let that run go on to print "Conversion complete!" and exit 0. Returning here
        // drops the ingest transaction instead, leaving the catalog as it was.
        let registry_rows = self.registry_rows(dataset_id);
        let written = if indexed_before {
            db.replace_registry_rows(&self.schema, &registry_rows)
        } else {
            db.append_rows(&self.schema, "file_registry", &registry_rows)
        };
        written.with_context(|| {
            format!(
                "writing {} file registry rows for {dataset_id}",
                registry_rows.len()
            )
        })?;
        drop(registry_rows);

        // Rows for the subjects and sessions that the part's paths name. Those that a
        // `participants.tsv`/`_sessions.tsv` supplies replace them at the end of the run.
        self.flush_implicit_entities(db)?;

        // Ingest the deferred per-row tabular files in header-grouped batches, now that all of
        // them are collected.
        {
            let _t = timing::scope(Phase::TabularReadCsv);
            let pending = std::mem::take(&mut self.part.pending_tabular);
            self.flush_tabular(db, dataset_id, &pending)?;
        }
        // The adapter readers' rows, deferred for the same reason.
        self.flush_reader_rows(db)?;
        self.flush_matrix(db).await?;
        drop(process_phase);

        {
            let _t = timing::scope(Phase::Finalize);
            self.write_associations(db, dataset_id)?;
            self.write_gradients(db)?;
        }

        {
            let _t = timing::scope(Phase::Inherit);
            // Inheritance merges the JSON sidecars already collected in memory during
            // the pass (`process_json_file`) — it never re-reads them from disk. This
            // matches the tree-based reference resolver exactly (verified row-for-row
            // across the whole `bids-examples` corpus) and is the single path for every
            // backend, so a shared sidecar is read once regardless of how many imaging
            // files inherit it.
            self.apply_inheritance_collected(db)?;
        }

        // Ingest the deferred headerless recordings now that every sidecar and
        // channels file is available (their columns come from those).
        let _t = timing::scope(Phase::Flush);
        self.flush_recordings(db).await
    }

    /// Write the links between the part's files and those that belong with them: what sidecars
    /// name in `IntendedFor`, plus the schema's structural associations (events↔bold,
    /// bval/bvec↔dwi, channels↔eeg, …) resolved via the shared `bids_schema` resolver, plus the
    /// same for the files that a term map named.
    fn write_associations(&mut self, db: &BidsDb, dataset_id: &str) -> Result<()> {
        let mut associations = std::mem::take(&mut self.part.intended_for);
        {
            let _t = timing::scope(Phase::Associations);
            associations.extend(self.resolve_structural_associations(dataset_id));
            associations.extend(self.resolve_projected_associations(dataset_id));
        }
        timing::count(Counter::Associations, associations.len() as u64);

        // Two sidecar entries can name one target, and the table takes a link once. No other row
        // is in the way: one end of a link is in this part, and a re-index has cleared those of
        // earlier runs (see `BidsDb::clear_files`).
        fn primary_key(link: &FileAssociation) -> (Uuid, &str, &str) {
            (
                link.source_file_id,
                &link.target_file_path,
                &link.assoc_type,
            )
        }
        associations.sort_unstable_by(|a, b| primary_key(a).cmp(&primary_key(b)));
        associations.dedup_by(|a, b| primary_key(a) == primary_key(b));

        // Fatal, like the registry: a link that is lost leaves nothing in the catalog to say so.
        let _t = timing::scope(Phase::Writes);
        db.append_file_associations(&associations)
            .with_context(|| format!("writing {} file associations", associations.len()))
    }

    /// Write the part's gradient payloads, keyed by the gradient file itself.
    ///
    /// No lookup and no pairing: the path is a registered file by construction, so nothing can be
    /// skipped for naming an image that does not exist, and a `.bval` shipped without its `.bvec`
    /// (or either half inherited from a different level) is stored rather than dropped.
    /// Which images they describe is `file_associations`' answer, and the `diffusion`
    /// view's (docs/adr/0003).
    ///
    /// `(file_id, row_idx)` is unique, as the tables need it to be: `pending_gradients` takes one
    /// entry per walked gradient file and the walk yields a path once.
    fn write_gradients(&self, db: &BidsDb) -> Result<()> {
        let mut bvals: Vec<BvalFile<'_>> = Vec::new();
        let mut bvecs: Vec<BvecFile<'_>> = Vec::new();
        for (dataset, path, gradient) in &self.part.pending_gradients {
            let file_id = self.file_key(dataset, path);
            match gradient {
                PendingGradient::Bvals(b) => bvals.push((file_id, b)),
                PendingGradient::Bvecs(x, y, z) => bvecs.push((file_id, x, y, z)),
            }
        }
        let _t = timing::scope(Phase::Writes);
        // Fatal, unlike the tabular flush's per-file tolerance: a failed tabular file is
        // still recorded, with `status = "failed"`, so the catalog says the rows are
        // missing. Gradients have no such bookkeeping — a swallowed error here is a file
        // whose values are simply absent, indistinguishable from one that never had any.
        db.append_bvals(&bvals)
            .with_context(|| format!("writing b-values for {} gradient files", bvals.len()))?;
        db.append_bvecs(&bvecs)
            .with_context(|| format!("writing b-vectors for {} gradient files", bvecs.len()))
    }

    /// Say which rows a re-index removed without writing any for the same files again.
    ///
    /// They are gone from the catalog, and it may be this run that is wrong and not the last one:
    /// leaving out an `--adapter` removes everything the adapter had added for the dataset. So a
    /// table that this run's schema does not have gets a hint about that.
    fn report_removed_rows(&self, removed: &[RemovedRows]) {
        if removed.is_empty() {
            return;
        }
        eprintln!("Removed old rows that this run did not replace:");
        for r in removed {
            // Only an adapter's descriptions are of no file.
            if r.files == 0 {
                eprintln!("  {}: {} label(s) that no file has now", r.table, r.rows);
            } else {
                eprintln!("  {}: {} row(s) of {} file(s)", r.table, r.rows, r.files);
            }
        }
        let unknown: Vec<&str> = removed
            .iter()
            .map(|r| r.table.as_str())
            .filter(|table| !self.schema.has_table(table))
            .collect();
        if !unknown.is_empty() {
            eprintln!(
                "This run's schema has no table {}. If an earlier run used an --adapter or \
                 --overlay that this one did not, index again with it to get those rows back.",
                unknown.join(", ")
            );
        }
    }

    /// Build one merged-sidecar row: the merged metadata as `other_data`, plus each
    /// field also flattened to its own column (schema-known fields get typed
    /// columns). `None` when `merged` is empty. Written through the Appender, because
    /// `sidecars` is very wide and a per-row INSERT is especially slow.
    ///
    /// When the ingestion policy scopes `undeclared: catalog` onto this file, only the
    /// fields with dedicated columns are kept — the sidecar on disk stays the record of
    /// the rest. fMRIPrep's `desc-confounds_timeseries.json` is the case that motivates
    /// it: a 366 KB column dictionary describing ~2,200 confound regressors, one per
    /// BOLD run, and 100% of the sidecar JSON bytes in a real derivatives catalog.
    ///
    /// `projected` is what a term map said of the file, if one named it. What the policy and the
    /// schema ask about such a file is answered from that, and for any other from its path.
    ///
    /// The filter has to happen *here*, on the flatten loop, not by dropping the
    /// `other_data` insert below: [`Schema::row_values`] treats `other_data` as one of
    /// its own `schema_keys`, so it discards the map passed here and recomputes the
    /// column from these flattened top-level keys. Removing that insert is a no-op.
    fn build_sidecar_row(
        &self,
        dataset_id: &str,
        file_path: &str,
        projected: Option<&FileFacts>,
        merged: serde_json::Map<String, Value>,
    ) -> Option<Value> {
        if merged.is_empty() {
            return None;
        }
        // This runs once per data file, inside the inheritance loop, so the context is built
        // only when the policy will actually look at it — i.e. when some fragment scopes
        // `undeclared` with `undeclaredWhen`. Otherwise the answer is a property of the table
        // alone, and parsing the filename to derive a suffix nothing reads is pure waste.
        let ingestion = self.schema.ingestion();
        let sidecar = Value::Null;
        let keep_undeclared = if ingestion.undeclared_needs_context("sidecars") {
            // BIDS selector paths are dataset-relative with a leading slash.
            let path_with_slash = format!("/{file_path}");
            let dataset_type = self.dataset_type.as_deref();
            if let Some(facts) = projected {
                let context = projected_context(&path_with_slash, facts, dataset_type);
                ingestion.undeclared_for("sidecars", &context)
            } else {
                let (suffix, extension) = split_suffix_ext(file_path);
                let datatype = self.datatype_dir_in_path(file_path);
                ingestion.undeclared_for(
                    "sidecars",
                    &FileContext {
                        path: &path_with_slash,
                        datatype: datatype.as_deref(),
                        suffix: Some(&suffix),
                        extension: Some(&extension),
                        sidecar: &sidecar,
                        dataset_type,
                    },
                )
            }
        } else {
            ingestion.undeclared_for("sidecars", &FileContext::default())
        } == Undeclared::Store;

        // The merged map *is* the row: `Schema::row_values` reads each declared column
        // from it by key and rebuilds the `other_data` overflow from whatever is left
        // over, so nothing has to be copied into a fresh map first.
        //
        // What this replaces was two full copies of the metadata per row — one from
        // cloning every entry into a new map, and a second from also storing the whole
        // map under `other_data`, which `row_values` then ignored in favour of
        // recomputing the overflow itself. Sidecar values are not reliably small (a real
        // `_bold.json` can run to megabytes), so those copies dominated inheritance on a
        // metadata-heavy dataset.
        let mut sidecar_entry = merged;
        // Before the filter, which knows the fields by their columns' names.
        self.schema
            .senses()
            .rekey(file_path, projected, &mut sidecar_entry);
        if !keep_undeclared {
            sidecar_entry.retain(|k, _| self.schema.declares("sidecars", k));
        }
        // The key is the *data file*'s — a sidecars row is metadata about the file described, not
        // about the `.json` it was read from, which has a registry row of its own.
        sidecar_entry.insert(
            crate::schema::dynamic::SIDECARS_FILE_ID.to_string(),
            Value::String(self.file_key(dataset_id, file_path).to_string()),
        );
        Some(Value::Object(sidecar_entry))
    }

    /// Promote metadata-only records: file-level JSON sidecars whose data file this
    /// dataset does not ship.
    ///
    /// `sidecars` rows are keyed by the data file a sidecar describes (and foreign-key
    /// into `scans`), so a sidecar with no data file is silently dropped. That loses a
    /// whole class of derivative: MRIQC publishes its image-quality metrics as
    /// `sub-…_T1w.json` and never writes the matching `.nii.gz`, so every IQM vanished.
    /// For such a file the JSON *is* the record — treat it as a data file, so it earns a
    /// `scans` row (satisfying the FK, and making it queryable by concept) and its
    /// metrics reach `sidecars` through the ordinary inheritance path.
    ///
    /// Only a genuinely orphaned, *file-level* sidecar qualifies: one that describes no
    /// indexed data file, sits in a datatype directory, and names a subject. That
    /// excludes inheritance templates (a dataset- or subject-level `task-nback_bold.json`),
    /// which describe files elsewhere and must never become records themselves.
    ///
    /// A `.json` that other files can be linked to is a record already
    /// ([`Self::process_json_file`]). It is among the data files here, so it is not added twice.
    fn promote_orphan_sidecars(&mut self) {
        // Structural candidates first: a template — no subject, or outside a datatype
        // directory — can never be promoted, so an ordinary dataset usually stops here.
        let candidates: Vec<usize> = self
            .part
            .sidecars
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                s.entities.contains_key("sub") && self.datatype_dir_in_path(&s.file_path).is_some()
            })
            .map(|(i, _)| i)
            .collect();
        if candidates.is_empty() {
            return;
        }

        let promoted: Vec<ImagingFile> = {
            // Parse each data file's name once…
            let facts: Vec<DataFileFacts> = self
                .part
                .imaging_files
                .iter()
                .map(|f| {
                    let name = f.file_path.split('/').next_back().unwrap_or_default();
                    let parts = read_entities(name);
                    DataFileFacts {
                        dataset_id: f.dataset_id.as_str(),
                        suffix: parts.suffix,
                        entities: parts.entities,
                    }
                })
                .collect();
            // …then register it under every directory it sits at or below, so the
            // orphan check is a lookup rather than a scan (see `DataFilesByDir`).
            let mut by_dir: DataFilesByDir = HashMap::new();
            for (i, f) in facts.iter().enumerate() {
                let dir = Path::new(&self.part.imaging_files[i].file_path)
                    .parent()
                    .unwrap_or_else(|| Path::new(""));
                for ancestor in dir.ancestors() {
                    by_dir
                        .entry((f.dataset_id, f.suffix.as_str(), ancestor))
                        .or_default()
                        .push(i);
                }
            }
            candidates
                .into_iter()
                .filter(|&i| !describes_a_data_file(&self.part.sidecars[i], &by_dir, &facts))
                .map(|i| ImagingFile {
                    dataset_id: self.part.sidecars[i].dataset_id.clone(),
                    file_path: self.part.sidecars[i].file_path.clone(),
                    projected: None,
                })
                .collect()
        };

        self.part.promoted = promoted.len();
        self.part.imaging_files.extend(promoted);
    }

    /// BIDS inheritance for the `sidecars` table, merging the JSON sidecars already
    /// collected in memory — no disk re-read. Sidecars are keyed by
    /// `(dataset_id, suffix, directory)` with an entity-subset match, and visited
    /// ancestor-directory order so a nearer (deeper) sidecar overrides. This is the
    /// sole inheritance path (local and S3); it reproduces the tree-based reference
    /// resolver row-for-row across the corpus.
    ///
    /// A file that a term map named inherits nothing, and has the metadata of its own `.json`
    /// ([`own_metadata`]).
    ///
    /// Errors rather than warning if the write fails: these rows are the dataset's
    /// metadata, and a run that lost them has not produced the catalog it reports.
    fn apply_inheritance_collected(&self, db: &BidsDb) -> Result<()> {
        timing::count(Counter::ImagingFiles, self.part.imaging_files.len() as u64);
        let sidecars = self.part.sidecars.len() + self.part.projected_sidecars.len();
        timing::count(Counter::Sidecars, sidecars as u64);
        let index = self.sidecar_index();
        // By name, for the files that a term map named. Most ingests have none.
        let by_name: HashMap<&str, &serde_json::Map<String, Value>> = if self
            .part
            .imaging_files
            .iter()
            .any(|f| f.projected.is_some())
        {
            self.sidecars_by_name()
        } else {
            HashMap::new()
        };
        // Each row is written when it is made. All of them together are larger than the sidecars
        // they come from, because every file that inherits a sidecar has its own copy.
        //
        // No row is in the way: a file is in one part, and a re-index has cleared the rows of
        // earlier runs (see `BidsDb::clear_files`).
        //
        // The appender is opened for the first row. That takes 10 ms, the table having so many
        // columns, and it fails if the catalog's table lacks one of them, which does not matter to
        // a dataset without metadata.
        let mut rows: Option<RowAppender<'_>> = None;
        // Reused across files rather than reallocated per file.
        let mut scratch: Vec<usize> = Vec::new();
        for img_file in &self.part.imaging_files {
            // Split from the append below: the two are different kinds of work — merging
            // and shaping happen in Rust, appending happens inside DuckDB — and which of
            // them dominates decides where a fix goes.
            let merge_phase = timing::scope(Phase::InheritMerge);
            let (metadata, facts) = if let Some(projected) = &img_file.projected {
                let Some((metadata, facts)) =
                    own_metadata(&img_file.file_path, projected, &by_name)
                else {
                    continue;
                };
                (metadata, Some(facts))
            } else {
                // Extract entities and suffix from imaging file
                let file_name = img_file.file_path.split('/').next_back().unwrap();
                let img_parts = read_entities(file_name);

                let merged_metadata = index.merged(
                    &img_file.dataset_id,
                    &img_file.file_path,
                    &img_parts.suffix,
                    &img_parts.entities,
                    &mut scratch,
                );
                (merged_metadata, None)
            };
            // How much metadata inheritance actually moves, which the row count alone
            // does not say: a dataset whose sidecars carry ten keys and one whose
            // sidecars carry three hundred look identical by row count.
            timing::count(Counter::MergedKeys, metadata.len() as u64);

            let row = self.build_sidecar_row(
                &img_file.dataset_id,
                &img_file.file_path,
                facts.as_ref(),
                metadata,
            );
            drop(merge_phase);
            if let Some(row) = row {
                let _t = timing::scope(Phase::InheritAppend);
                let rows = match &mut rows {
                    Some(rows) => rows,
                    None => rows.insert(db.row_appender(&self.schema, "sidecars")?),
                };
                rows.append(&row)
                    .with_context(|| format!("writing the metadata of {}", img_file.file_path))?;
            }
        }
        let _t = timing::scope(Phase::InheritAppend);
        rows.map_or(Ok(()), RowAppender::finish)
    }

    /// The sidecars that can apply to a file of the part: its own, and those above it.
    fn sidecar_index(&self) -> SidecarIndex<'_> {
        SidecarIndex::new(self.above.sidecars.iter().chain(&self.part.sidecars))
    }

    /// Every sidecar of the part by its path without the extension, whichever way it was named.
    fn sidecars_by_name(&self) -> HashMap<&str, &serde_json::Map<String, Value>> {
        let bids_named = self
            .part
            .sidecars
            .iter()
            .filter_map(|s| Some((s.file_path.strip_suffix(".json")?, s.content.as_object()?)));
        self.part
            .projected_sidecars
            .iter()
            .map(|(name, metadata)| (name.as_str(), metadata))
            .chain(bids_named)
            .collect()
    }

    /// Read, with bounded concurrency, the file bodies and TSV headers the serial
    /// pass will consume, into [`Collected::content_cache`] / [`Collected::tabular_header`],
    /// so a network filesystem's per-file latency is overlapped rather than paid one
    /// round-trip at a time.
    ///
    /// A file's body is read either by Rust or by DuckDB; we prefetch every body Rust
    /// reads. Full bodies (→ `content_cache`): JSON sidecars, `.bval`/`.bvec` (the
    /// `diffusion` reader), and adapter `read`-disposition files (`fs_stats`/…) with the
    /// siblings their readers ask for (→ `siblings`) — see
    /// [`Self::read_in_rust`]. A `.tsv` body is DuckDB's (`read_csv`), so only
    /// its header is prefetched (→ `tabular_header`), or for a keyed table not even that
    /// ([`Self::flush_keyed_tabular`]). A body that cannot be read is left uncached: the
    /// consuming pass reads it directly, and handles the error there. A header that cannot be
    /// read is not asked for again.
    async fn prefetch_contents(&mut self, files: &[PathBuf]) {
        // The data dial: bounded so a huge dataset cannot open thousands of sockets at once,
        // and tunable because the ceiling that helps on one filesystem hurts on another.
        let concurrency = crate::concurrency::data();

        let mut body_paths: Vec<String> = Vec::new();
        for path in files.iter().map(|p| p.to_string_lossy()) {
            let Some(mut siblings) = self.read_in_rust(&path) else {
                continue;
            };
            // A reader asks for ones that its producer may not have written, and a failed read of
            // each would cost a round trip.
            siblings.retain(|sibling| parts::contains(&self.walked, sibling));
            if !siblings.is_empty() {
                body_paths.extend(siblings.iter().cloned());
                self.part.siblings.insert(path.to_string(), siblings);
            }
            body_paths.push(path.into_owned());
        }
        // Header candidates: uncompressed `.tsv` (`.tsv.gz` is never read here).
        let tsv_files: Vec<(String, Option<FileStat>)> = files
            .iter()
            .map(|p| p.to_string_lossy())
            .filter(|p| p.ends_with(".tsv"))
            .filter(|p| {
                self.table_of(p)
                    .is_none_or(|spec| spec.identity == RowIdentity::PerRow)
            })
            .map(|p| {
                let stat = self.part.file_stats.get(&*p).copied();
                (p.into_owned(), stat)
            })
            .collect();

        let (body_res, headers) = {
            let fs = &self.fs;
            let body_fut = futures::stream::iter(body_paths)
                .map(|p| async move {
                    let c = fs.read_to_string(Path::new(&p)).await.ok();
                    (p, c)
                })
                .buffer_unordered(concurrency)
                .collect::<Vec<_>>();
            futures::join!(body_fut, self.read_headers(tsv_files))
        };

        for (p, c) in body_res {
            if let Some(c) = c {
                timing::count(Counter::BodiesRead, 1);
                self.part.content_cache.insert(p, c);
            }
        }
        self.part.tabular_header = headers;
    }

    /// The column names in the header of each of these TSVs, by its path, or the error if it cannot
    /// be read. They are read side by side. `None` is for a file that has no header.
    async fn read_headers(
        &self,
        files: Vec<(String, Option<FileStat>)>,
    ) -> HashMap<String, Option<Result<Vec<String>>>> {
        timing::count(Counter::HeadsRead, files.len() as u64);
        futures::stream::iter(files)
            .map(|(path, stat)| async move {
                let line = self.fs.read_first_line(Path::new(&path), stat).await;
                let header = line.map(|line| tsv_header_from_line(&line)).transpose();
                (path, header)
            })
            .buffer_unordered(crate::concurrency::data())
            .collect()
            .await
    }

    /// What [`Self::read_headers`] finds in one file of the part.
    async fn read_header(&self, rel_path: &str) -> Option<Result<Vec<String>>> {
        let stat = self.part.file_stats.get(rel_path).copied();
        let mut read = self.read_headers(vec![(rel_path.to_string(), stat)]).await;
        read.remove(rel_path).flatten()
    }

    /// Whether a pass reads this file's body **in Rust** (so [`Self::prefetch_contents`]
    /// should cache it): `None` if not, and otherwise the other files that it wants with it.
    ///
    /// Rust reads the JSON sidecars, `.bval`/`.bvec` (the native `diffusion` reader), and the
    /// term-map adapter files that the ingestion schema classifies as `read` by a
    /// [`ContentReader`] (`fs_stats`) — mirroring [`Self::ingest_projected`]. Only the last of
    /// these can ask for other files ([`ContentReader::siblings`]). `.tsv` bodies are DuckDB's, as
    /// are the bodies of the `matrix` engine's files.
    fn read_in_rust(&self, rel_path: &str) -> Option<Vec<String>> {
        // The descriptions have been read already (`read_descriptions`).
        let is_sidecar = rel_path.ends_with(".json") && !is_description(rel_path);
        let Some((_, facts)) = self.project(rel_path) else {
            let read = is_sidecar || rel_path.ends_with(".bval") || rel_path.ends_with(".bvec");
            return read.then(Vec::new);
        };
        let leading = format!("/{rel_path}");
        let rule = self.schema.ingestion().classify(&projected_context(
            &leading,
            &facts,
            self.dataset_type.as_deref(),
        ));
        match rule.map(|rule| (rule.disposition, rule.reader.as_deref())) {
            Some((Disposition::Ignore, _)) | Some((Disposition::Read, Some(MATRIX_READER))) => None,
            Some((Disposition::Read, reader)) => Some(
                reader
                    .and_then(|name| self.readers.get(name))
                    .map(|reader| reader.siblings(rel_path))
                    .unwrap_or_default(),
            ),
            Some((Disposition::Catalog, _)) | None => is_sidecar.then(Vec::new),
        }
    }

    /// What the first term map that knows a path says of the file, and the position of that map in
    /// [`Self::term_maps`].
    fn project(&self, rel_path: &str) -> Option<(usize, FileFacts)> {
        self.term_maps
            .iter()
            .enumerate()
            .find_map(|(i, term_map)| Some((i, term_map.classify(rel_path)?)))
    }

    /// The `desc` labels on this run's files that a term map explains, each with what it means.
    fn explained_labels(&self) -> Vec<(String, String)> {
        let explained: BTreeSet<(String, String)> = self
            .term_maps
            .iter()
            .zip(&self.desc_labels)
            .flat_map(|(term_map, labels)| {
                labels.iter().filter_map(|label| {
                    let description = term_map.descriptions().get(label)?;
                    Some((label.clone(), description.to_string()))
                })
            })
            .collect();
        explained.into_iter().collect()
    }

    /// The file's content from the concurrent prefetch, or a direct read if it
    /// wasn't prefetched. `rel` is the dataset-relative key the prefetch used.
    ///
    /// *Moves* the body out of the cache. It is parsed once and dropped, so cloning it out of the
    /// cache would copy a whole file for nothing. Sidecars are not always small (a converter can
    /// attach megabytes of per-slice DICOM metadata to one `_bold.json`), and the copies would be
    /// live at the same time as the originals. Moving also lets the cache drain as the pass
    /// advances, rather than every body staying resident until the pass finishes and the caches
    /// are released.
    async fn take_cached(&mut self, path: &Path, rel: &str) -> Result<String> {
        match self.part.content_cache.remove(rel) {
            Some(c) => Ok(c),
            None => Ok(self.fs.read_to_string(path).await?),
        }
    }

    /// Register the subject (and session) a file belongs to, so `participants`/`sessions`
    /// list every entity the dataset actually contains rather than only the ones a
    /// `participants.tsv` happens to name.
    ///
    /// `sub`/`ses` are raw entity values (`01`, not `sub-01`); the `sub-`/`ses-` prefixes are
    /// added here so the one normalization lives in one place. Called with values from a BIDS
    /// filename, and — for a dataset whose filenames carry no entities at all — with the ones a
    /// term map projected: a `recon-all` tree's subject is in its *directory*, so gating this on
    /// filename entities left `participants` empty for every adapter dataset while `scans.sub`
    /// was populated, and any `participants` ⋈ `scans` join silently dropped them.
    ///
    /// Only hits the database the first time each entity is seen; every other file of a subject
    /// would otherwise re-issue an identical (guarded, no-op) insert.
    fn record_implicit_entities(
        &mut self,
        dataset_id: &str,
        sub: Option<&str>,
        ses: Option<&str>,
    ) -> Result<()> {
        // The parser has this for an empty label, as in `sub-_T1w.nii.gz`. It names nobody.
        let sub = sub.filter(|label| *label != "NOENTITY");
        let ses = ses.filter(|label| *label != "NOENTITY");
        let Some(sub) = sub else { return Ok(()) };
        let pid = format!("sub-{sub}");

        if self
            .seen_participants
            .insert((dataset_id.to_string(), pid.clone()))
        {
            let mut participant_data = serde_json::Map::new();
            participant_data.insert(
                "dataset_id".to_string(),
                Value::String(dataset_id.to_string()),
            );
            participant_data.insert("participant_id".to_string(), Value::String(pid.clone()));

            // Deferred, not written here. A duplicate (e.g. from participants.tsv) is still a
            // no-op — `flush_implicit_entities` writes with `INSERT OR IGNORE`, the batched
            // form of the `WHERE NOT EXISTS` guard this used to rely on.
            self.part
                .pending_participants
                .push(Value::Object(participant_data));
        }

        if let Some(ses) = ses {
            let sid = format!("ses-{ses}");
            if self
                .seen_sessions
                .insert((dataset_id.to_string(), pid.clone(), sid.clone()))
            {
                let mut session_data = serde_json::Map::new();
                session_data.insert(
                    "dataset_id".to_string(),
                    Value::String(dataset_id.to_string()),
                );
                session_data.insert("session_id".to_string(), Value::String(sid.clone()));
                session_data.insert("participant_id".to_string(), Value::String(pid.clone()));

                // Duplicate is a no-op via the same guard.
                self.part.pending_sessions.push(Value::Object(session_data));
            }
        }
        Ok(())
    }

    async fn process_file(&mut self, path: &Path, db: &BidsDb, dataset_id: &str) -> Result<()> {
        let file_name = path.file_name().unwrap().to_str().unwrap();

        // path from walk() is already relative to dataset root
        let rel_path = path.to_str().unwrap();

        if file_name.starts_with('.') {
            return Ok(());
        }

        // Standardized non-BIDS files (FreeSurfer, …) are recognized by a term map and
        // handled by the schema-driven ingestion path — they never fall through to BIDS
        // processing (a term map never claims a BIDS-named file). An ordinary BIDS ingest has no
        // term map to ask.
        if let Some((term_map, facts)) = self.project(rel_path) {
            self.ingest_projected(db, dataset_id, path, term_map, facts)
                .await?;
            return Ok(());
        }

        // Parse BIDS filename entities + suffix + extension via the shared bids-core parser.
        let parts = read_entities(file_name);
        let suffix = parts.suffix;
        let extension = parts.extension;
        let entities = parts.entities;

        self.record_implicit_entities(
            dataset_id,
            entities.get("sub").map(String::as_str),
            entities.get("ses").map(String::as_str),
        )?;

        // A BIDS-named file's datatype is its immediate parent directory; a term-mapped one
        // never reaches here (it returned above), so this is `None` for anything outside a
        // datatype directory. Feeds the primary-data test below.
        let datatype = bids_core::datatype::parent_datatype(rel_path, &self.datatypes);

        // JSON (sidecars + `dataset_description.json`) is handled directly: it is neither
        // read into a data table nor cataloged, but drives inheritance and associations.
        // Both still earn a registry row under their own path — which is the whole point of
        // the registry, since `sidecars` is keyed by the *data file* a sidecar describes and
        // so leaves the JSON itself unaddressable (docs/adr/0006).
        if file_name.ends_with(".json") {
            self.register(rel_path, None);
            if !is_description(rel_path) {
                self.process_json_file(path, dataset_id, rel_path, &entities)
                    .await?;
            }
            return Ok(());
        }

        // Primary data files — imaging plus non-NIfTI datafiles (EEG/MEG/iEEG/NIRS/
        // microscopy/…, including pseudo-files like `.ds`) — are tracked in `scans` so they
        // are queryable by concept. They are recognized *structurally* (they carry a datatype
        // and are not tabular/diffusion companions) and short-circuit here, before the
        // ingestion dispatch below: imaging files are cataloged by structure, not by ingestion
        // policy. This also spares them `Ingestion::classify`'s selector evaluation — now a
        // minor saving rather than load-bearing (selector ASTs are cached in
        // `bids_schema::expression`), but imaging files are the bulk of a dataset and match no
        // base ingestion rule, so running classify on them would be waste either way.
        //
        // A data file's registry row comes from `imaging_files` at the flush, so it is not
        // registered here.
        if is_primary_data(&extension, datatype) {
            self.part.imaging_files.push(ImagingFile {
                dataset_id: dataset_id.to_string(),
                file_path: rel_path.to_string(), // Use rel_path not file_name
                projected: None,                 // BIDS-named: its concepts are in the filename
            });
            return Ok(());
        }

        // Tabular + diffusion companions: the ingestion schema selects on the projected
        // concepts (extension/suffix) and returns the disposition + reader, replacing the
        // former hardcoded `.tsv`/`.bval`/`.bvec` gates. `read` runs the named reader
        // (`csv` = the batched tabular ingest, `diffusion` = the bval/bvec accumulator);
        // `catalog` records the file in `file_registry` with its contents
        // left on disk (chiefly compressed continuous recordings, read later with tools
        // like polars); `ignore` skips it.
        let disposition = self
            .companion_rule(rel_path, &suffix, &extension)
            .map(|r| (r.disposition, r.reader.clone()));
        // `ignore` is the one disposition that yields no registry row: its metaschema text is
        // "neither read nor register it", and a producer uses it to keep files out of the
        // catalog deliberately (FEAT hides `report.html`/`pyfix.log`). Everything else the
        // walk saw is in the dataset and so is in the manifest.
        if !matches!(disposition, Some((Disposition::Ignore, _))) {
            self.register(rel_path, None);
        }

        match disposition {
            // Only these two engines can act on a BIDS-named file. A `ContentReader` and the
            // `matrix` engine both find their table by routing the *projected* concepts, and
            // this path has none — it deliberately leaves `datatype` unbound so an adapter's
            // datatype-keyed rules cannot claim ordinary BIDS files.
            Some((Disposition::Read, reader)) => match reader.as_deref() {
                Some(DIFFUSION_READER) => {
                    self.process_diffusion_file(path, db, rel_path, file_name, dataset_id)
                        .await?;
                }
                Some(CSV_READER) => {
                    self.process_tabular_file(rel_path, file_name, dataset_id, &entities)
                        .await?;
                }
                other => {
                    eprintln!(
                        "Warning: ingestion `read` rule for {rel_path} names unknown reader {other:?}; skipping"
                    );
                }
            },
            Some((Disposition::Catalog, _)) => {
                // Left on disk, its registry row marked `on_disk` so queries surface it
                // (chiefly compressed continuous recordings `*_physio.tsv.gz`).
                self.part
                    .walk_status
                    .insert(rel_path.to_string(), TabularStatus::OnDisk);
            }
            Some((Disposition::Ignore, _)) => {}
            // A non-datafile, non-JSON file with no ingestion rule (READMEs, CHANGES, …):
            // nothing to *ingest*, but it is still a file the dataset contains, so it has a
            // registry row from the call above.
            None => {}
        }

        Ok(())
    }

    /// Record a walked file in the registry accumulator (docs/adr/0006).
    ///
    /// Data files are not registered here — they go through `imaging_files`, which
    /// `promote_orphan_sidecars` and the inheritance pass also read, and are folded into the
    /// registry at the flush by [`Self::registry_rows`].
    fn register(&mut self, rel_path: &str, projected: Option<Value>) {
        self.part.registry_extra.push(RegistryEntry {
            file_path: rel_path.to_string(),
            projected,
        });
    }

    /// Ingest a file recognized by a term map: project → build the routing context → let the
    /// ingestion schema decide read / catalog / ignore. `read` parses the body with the named
    /// content reader and bulk-inserts the rows (and registers the file); `catalog` registers
    /// the file in `scans` (contents unread, left on disk); `ignore` skips it. Every failure
    /// is non-fatal (logged, then skipped) so one bad file can't poison the ingest txn.
    ///
    /// `facts` is what the term map at position `term_map` said of the file.
    async fn ingest_projected(
        &mut self,
        db: &BidsDb,
        dataset_id: &str,
        path: &Path,
        term_map: usize,
        facts: FileFacts,
    ) -> Result<()> {
        // path from walk() is already relative to dataset root
        let rel_path = path.to_str().unwrap();

        // Register the subject/session the projection found, before the disposition is decided:
        // if a term map recognized a path and read a subject out of it, that subject is in the
        // tree whether or not this particular file earns a `scans` row.
        self.record_implicit_entities(dataset_id, facts.get("sub"), facts.get("ses"))?;

        // The ingestion selectors run over the projected concepts. `path` is dataset-relative
        // with a leading slash, matching the tabular selector convention.
        let leading = format!("/{rel_path}");
        let dataset_type = self.dataset_type.clone();
        // The selector context these two questions share. Built once and reused, because
        // evaluating selectors is the expensive part of both and a recon-all tree asks them of
        // thousands of files.
        let ctx = projected_context(&leading, &facts, dataset_type.as_deref());
        let (disposition, reader) = match self.schema.ingestion().classify(&ctx) {
            Some(rule) => (Some(rule.disposition), rule.reader.clone()),
            // Recognized by a term map but claimed by no ingestion rule — a `recon-all`
            // bookkeeping file, say. Nothing to read or catalog, but it is still a file
            // the dataset contains, so it earns a registry row like any other.
            None => (None, None),
        };
        // The table those same concepts route to, and its columns in declared order — the same
        // routing the batched tabular path does. It is what lets a reader be told which table it
        // is filling instead of restating a name the schema already holds. Resolved only for a
        // `read`, since it is a second sweep of the selectors and every other disposition would
        // pay for an answer nothing asks for. Cloned rather than borrowed: `self` is borrowed
        // mutably again before the rows are written.
        let routed = match disposition {
            Some(Disposition::Read) => self.schema.tabular().route(&ctx).cloned(),
            _ => None,
        };

        // A label is explained if some file in the catalog has it, which is every file but the
        // ignored ones.
        if disposition != Some(Disposition::Ignore)
            && let Some(label) = facts.get("desc")
            && !self.desc_labels[term_map].contains(label)
        {
            self.desc_labels[term_map].insert(label.to_string());
        }

        // A `.json` is neither read into a table nor left alone: it holds the metadata of the
        // image beside it. So it is registered as a BIDS sidecar is, with no status. Its rule can
        // still give it to a reader, or ignore it.
        if rel_path.ends_with(".json")
            && !matches!(
                disposition,
                Some(Disposition::Read) | Some(Disposition::Ignore)
            )
        {
            self.register(rel_path, projected_json(rel_path, &facts));
            match self.take_cached(path, rel_path).await {
                Ok(content) => {
                    if let Value::Object(metadata) = self.parse_sidecar(&content) {
                        let name = rel_path.trim_end_matches(".json").to_string();
                        self.part.projected_sidecars.insert(name, metadata);
                    }
                }
                Err(e) => eprintln!("Warning: cannot read {rel_path}: {e}"),
            }
            return Ok(());
        }

        // `read` and `catalog` both register the file in the standard `scans` registry,
        // carrying the projection so the registry row answers "what is this file?" the
        // way the term map said it would. Without it a cataloged projected file reaches
        // `scans` as a bare path and reads back with every concept NULL — including the
        // `datatype` its term map states outright.
        match disposition {
            Some(Disposition::Read | Disposition::Catalog) => {
                self.part.imaging_files.push(ImagingFile {
                    dataset_id: dataset_id.to_string(),
                    file_path: rel_path.to_string(),
                    projected: projected_json(rel_path, &facts),
                });
                // A cataloged file is deliberately left on disk, contents unread — record
                // that outcome the way the BIDS-path `catalog` arm does. It is also what
                // keeps a *cataloged* file distinguishable in the registry from one the
                // term map merely recognized (disposition `None`, NULL status).
                if disposition == Some(Disposition::Catalog) {
                    self.part
                        .walk_status
                        .insert(rel_path.to_string(), TabularStatus::OnDisk);
                }
            }
            // `ignore` is the deliberate opt-out and gets no row at all; a file no rule
            // claimed still belongs in the manifest.
            Some(Disposition::Ignore) => {}
            None => self.register(rel_path, projected_json(rel_path, &facts)),
        }

        let Some(disposition) = disposition else {
            return Ok(());
        };

        if disposition != Disposition::Read {
            return Ok(());
        }

        let Some(reader_name) = reader else {
            eprintln!("Warning: `read` rule for {rel_path} has no reader; skipping");
            return Ok(());
        };

        // `matrix` is an engine rather than a `ContentReader` — DuckDB opens the file itself —
        // so it is dispatched here, before the body is pulled into memory, exactly as the BIDS
        // path dispatches `csv` and `diffusion`.
        if reader_name == MATRIX_READER {
            let Some(spec) = routed.as_ref() else {
                eprintln!(
                    "Warning: `matrix` rule for {rel_path} routes to no table the schema declares; skipping"
                );
                return Ok(());
            };
            self.ingest_matrix(dataset_id, rel_path, spec, &facts)
                .await?;
            self.note_companion(&spec.table, rel_path, &facts);
            // Recorded before the read, which `flush_matrix` defers. A file it then cannot read
            // is downgraded to `failed` there.
            self.part
                .walk_status
                .insert(rel_path.to_string(), TabularStatus::Ingested);
            return Ok(());
        }

        // Nor is `diffusion`, whose two tables are not ones a rule of the schema routes to.
        if reader_name == DIFFUSION_READER {
            let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
            let read = self
                .process_diffusion_file(path, db, rel_path, file_name, dataset_id)
                .await;
            let status = match read {
                Ok(()) => {
                    self.note_companion(gradient_table(file_name), rel_path, &facts);
                    TabularStatus::Ingested
                }
                Err(e) => {
                    eprintln!("Warning: cannot read the gradients in {rel_path}: {e}");
                    TabularStatus::Failed
                }
            };
            self.part.walk_status.insert(rel_path.to_string(), status);
            return Ok(());
        }

        let content = match self.take_cached(path, rel_path).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Warning: cannot read {rel_path}: {e}");
                return Ok(());
            }
        };
        let mut siblings: HashMap<String, String> = HashMap::new();
        for sibling in self.part.siblings.remove(rel_path).unwrap_or_default() {
            match self.take_cached(Path::new(&sibling), &sibling).await {
                Ok(content) => {
                    siblings.insert(sibling, content);
                }
                Err(e) => eprintln!("Warning: cannot read {sibling} for {rel_path}: {e}"),
            }
        }
        let Some(rdr) = self.readers.get(&reader_name) else {
            eprintln!("Warning: reader `{reader_name}` is not registered; skipping {rel_path}");
            return Ok(());
        };
        let file = SourceFile {
            file_id: self.file_key(dataset_id, rel_path),
            path: rel_path,
            content: &content,
            facts: &facts,
            declared: routed.as_ref().map(|spec| DeclaredTable {
                table: &spec.table,
                columns: &spec.columns,
            }),
            siblings: &siblings,
        };
        match rdr.read(&file) {
            Ok(batches) => {
                // Accumulated, not written here. See `flush_reader_table`.
                let mut ready: Vec<String> = Vec::new();
                for batch in batches {
                    if !batch.undeclared.is_empty()
                        && self.schema.ingestion().undeclared(&batch.table) == Undeclared::Catalog
                    {
                        self.part
                            .reader_undeclared
                            .entry(batch.table.clone())
                            .or_default()
                            .extend(batch.undeclared);
                    }
                    let pending = self
                        .part
                        .pending_reader_rows
                        .entry(batch.table.clone())
                        .or_default();
                    pending.extend(batch.rows);
                    if pending.len() >= READER_ROW_WINDOW {
                        ready.push(batch.table);
                    }
                }
                for table in ready {
                    self.flush_reader_table(db, &table);
                }
                if let Some(spec) = &routed {
                    self.note_companion(&spec.table, rel_path, &facts);
                }
                self.part
                    .walk_status
                    .insert(rel_path.to_string(), TabularStatus::Ingested);
            }
            Err(e) => eprintln!("Warning: reader `{reader_name}` failed on {rel_path}: {e}"),
        }
        Ok(())
    }

    /// Note that the rows of a term-mapped file describe images, if the table they go to says so
    /// of its rows ([`Describes`](crate::schema::ingestion::Describes)).
    fn note_companion(&mut self, table: &str, rel_path: &str, facts: &FileFacts) {
        if let Some(describes) = self.schema.ingestion().describes(table) {
            self.part.companions.push(Companion {
                file_path: rel_path.to_string(),
                association: describes.association.clone(),
                entities: facts.entities.clone(),
            });
        }
    }

    /// The content of a `.json` sidecar, without the keys that the ingestion policy says
    /// `sidecars` never stores. Null if it does not parse.
    ///
    /// They are dropped here at the parse rather than at the insert. A key dropped now is never
    /// merged for the files that inherit it, never copied into a row, and never held in memory
    /// with the metadata of the other files. That is the whole point, since what motivates the
    /// policy is single keys of a few megabytes.
    fn parse_sidecar(&self, content: &str) -> Value {
        let mut json_value: Value = serde_json::from_str(content).unwrap_or(Value::Null);
        let ignore = self.schema.ingestion().ignore_keys("sidecars");
        if !ignore.is_empty()
            && let Some(obj) = json_value.as_object_mut()
        {
            obj.retain(|k, _| !ignore.iter().any(|i| i == k));
        }
        json_value
    }

    async fn process_json_file(
        &mut self,
        path: &Path,
        dataset_id: &str,
        rel_path: &str,
        entities: &HashMap<String, String>,
    ) -> Result<()> {
        let content = self.take_cached(path, rel_path).await?;
        let json_value = self.parse_sidecar(&content);

        // Extract the BIDS suffix from the filename via the shared bids-core parser.
        let file_name = path.file_name().unwrap().to_str().unwrap();
        let suffix = read_entities(file_name).suffix;

        // Check for IntendedFor field to create associations (borrows the parsed
        // value before it is moved into the sidecar store below).
        self.process_intended_for(dataset_id, rel_path, &json_value);

        // Other files can be linked to this one, as electrodes are to their `coordsystem.json`. It
        // is then a record of its own, whichever folder above them it lies in.
        if bids_schema::associations::can_be_target(self.schema.associations(), file_name) {
            self.part.imaging_files.push(ImagingFile {
                dataset_id: dataset_id.to_string(),
                file_path: rel_path.to_string(),
                projected: None,
            });
        }

        // Store sidecar info for later inheritance processing.
        self.part.sidecars.push(SidecarInfo {
            dataset_id: dataset_id.to_string(),
            file_path: rel_path.to_string(),
            entities: entities.clone(),
            suffix,
            content: json_value,
        });

        Ok(())
    }

    /// Record this dataset's cross-dataset link declarations for the query-time
    /// `dataset_relations` view (docs/adr/0003). Refreshes what the description of this run's
    /// root declares (`SourceDatasets`, `DatasetLinks`, `DatasetDOI`) so a re-index reflects the
    /// current `dataset_description.json`; user-provided `declared` links (`--source-dataset`,
    /// `bidslake link add`) are merged idempotently and never cleared here. Runs for every
    /// dataset, including adapter-ingested ones with no description (they still get their
    /// `self`/`root_uri` identity and any `--source-dataset`).
    fn record_links(&self, db: &BidsDb, dataset_id: &str) -> Result<()> {
        let root_uri = self.root_uri.as_str();
        db.clear_derived_links(dataset_id, root_uri)?;

        // What this dataset IS: its own id, and the root that this run walked.
        db.record_dataset_identity(
            dataset_id,
            "",
            &links::canonicalize(&format!("dataset:{dataset_id}")),
            "self",
        )?;
        db.record_dataset_identity(dataset_id, "", &links::canonicalize(root_uri), "root_uri")?;

        if let Some(desc) = &self.root_description_json {
            if let Some(doi) = desc.get("DatasetDOI").and_then(Value::as_str) {
                db.record_dataset_identity(
                    dataset_id,
                    root_uri,
                    &links::canonicalize(doi),
                    "DatasetDOI",
                )?;
            }
            // SourceDatasets: prefer each entry's DOI, else its URL.
            if let Some(sources) = desc.get("SourceDatasets").and_then(Value::as_array) {
                for src in sources {
                    if let Some(reference) = src
                        .get("DOI")
                        .and_then(Value::as_str)
                        .or_else(|| src.get("URL").and_then(Value::as_str))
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
            // DatasetLinks: a name → location map. This is the *naming* half of
            // `dataset_links` — "here, `fs` refers to that dataset" — and is resolved by the
            // `dataset_link_targets` view, never by `dataset_relations`: a reference is not a
            // derivation.
            //
            // Canonicalized against this run's root, because BIDS writes these values
            // relative to the dataset root far more often than as absolute URIs, and a
            // relative one has no meaning without it.
            if let Some(named) = desc.get("DatasetLinks").and_then(Value::as_object) {
                for (name, uri) in named {
                    if let Some(uri) = uri.as_str() {
                        db.record_dataset_link(
                            dataset_id,
                            root_uri,
                            "named",
                            name,
                            uri,
                            &links::canonicalize_relative_to(uri, root_uri),
                        )?;
                    }
                }
            }
        }

        for reference in &self.declared_sources {
            db.record_dataset_link(
                dataset_id,
                "",
                "declared",
                "",
                reference,
                &links::canonicalize(reference),
            )?;
        }
        Ok(())
    }

    async fn process_diffusion_file(
        &mut self,
        path: &Path,
        _db: &BidsDb,
        rel_path: &str,
        file_name: &str,
        dataset_id: &str,
    ) -> Result<()> {
        // Read the bval or bvec file (from the concurrent prefetch when available).
        let content = self.take_cached(path, rel_path).await?;

        // The row is keyed by *this* file, so there is nothing to derive from its name — no
        // stem surgery, no synthesized `.nii.gz`, and therefore no dependence on the image
        // being a sibling, being compressed, or existing at all. Which images these values
        // describe is resolved from the schema's `meta.associations`, which already handles
        // the inherited case, `.nii` as well as `.nii.gz`, and `epi` as well as `dwi`.
        let gradient = if gradient_table(file_name) == "bvals" {
            PendingGradient::Bvals(self.parse_bval(&content)?)
        } else {
            let (x, y, z) = self.parse_bvec(&content)?;
            PendingGradient::Bvecs(x, y, z)
        };
        self.part
            .pending_gradients
            .push((dataset_id.to_string(), rel_path.to_string(), gradient));

        Ok(())
    }

    fn parse_bval(&self, content: &str) -> Result<Vec<f64>> {
        content
            .split_whitespace()
            .map(|s| {
                s.parse::<f64>()
                    .map_err(|e| anyhow::anyhow!("Failed to parse bval: {}", e))
            })
            .collect()
    }

    fn parse_bvec(&self, content: &str) -> Result<(Vec<f64>, Vec<f64>, Vec<f64>)> {
        let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();

        if lines.len() != 3 {
            return Err(anyhow::anyhow!(
                "bvec file must have exactly 3 rows, found {}",
                lines.len()
            ));
        }

        let parse_row = |line: &str| -> Result<Vec<f64>> {
            line.split_whitespace()
                .map(|s| {
                    s.parse::<f64>()
                        .map_err(|e| anyhow::anyhow!("Failed to parse bvec: {}", e))
                })
                .collect()
        };

        let x = parse_row(lines[0])?;
        let y = parse_row(lines[1])?;
        let z = parse_row(lines[2])?;

        // Verify all rows have the same length
        if x.len() != y.len() || y.len() != z.len() {
            return Err(anyhow::anyhow!("bvec rows must have equal length"));
        }

        Ok((x, y, z))
    }

    /// Route one header-bearing tabular file to its table and ingest it with DuckDB
    /// `read_csv`. This is the ingestion schema's `csv` reader — reached only for `.tsv`
    /// files the dispatch classified as `read` (compressed `.tsv.gz` recordings are
    /// `catalog`ed upstream, before this point).
    ///
    /// The file's `(path, suffix, extension, datatype, dataset_type)` are matched against
    /// `rules.tabular_data`. Uncompressed headerless recordings (`*_motion`, …) are
    /// deferred to the recordings flush. Every tabular file records a `status` on its registry
    /// row so nothing is silently dropped.
    async fn process_tabular_file(
        &mut self,
        rel_path: &str,
        file_name: &str,
        dataset_id: &str,
        entities: &HashMap<String, String>,
    ) -> Result<()> {
        let (suffix, _) = split_suffix_ext(file_name);

        // Uncompressed headerless recordings — chiefly the motion time-series —
        // are still ingested. They have no header row; their column names come from
        // the merged sidecar `Columns` or the associated channels file, so they are
        // deferred until every sidecar of the part has been collected.
        let datatype_dir = self.datatype_dir_in_path(rel_path);
        let recordings = self.schema.recordings();
        if recordings.contains(&suffix, datatype_dir.as_deref()) {
            self.part.pending_recordings.push(PendingRecording {
                dataset_id: dataset_id.to_string(),
                rel_path: rel_path.to_string(),
                suffix,
                entities: entities.clone(),
            });
            self.part
                .walk_status
                .insert(rel_path.to_string(), TabularStatus::Ingested);
            return Ok(());
        }

        let Some(spec) = self.table_of(rel_path) else {
            // A validated dataset should not reach here (all its tabular files
            // are schema-described). Warn rather than fail so a newer BIDS
            // extension than the vendored schema doesn't abort ingest.
            eprintln!("Warning: no tabular_data rule for {rel_path}; skipping");
            self.part
                .walk_status
                .insert(rel_path.to_string(), TabularStatus::Skipped);
            return Ok(());
        };
        let (table, identity) = (spec.table.clone(), spec.identity.clone());

        // `scans.tsv` builds its `file_path` from its own `filename` column relative to the
        // directory it sits in; a session table stamps the subject it belongs to. Both vary per
        // file, so they travel with it into the batch's path map.
        let aux = match &identity {
            RowIdentity::PerFile => rel_path
                .rsplit_once('/')
                .map(|(dir, _)| dir)
                .unwrap_or("")
                .to_string(),
            RowIdentity::PerEntity {
                per_subject: true, ..
            } => {
                let Some(sub) = entities.get("sub").filter(|label| *label != "NOENTITY") else {
                    let status = if self.read_header(rel_path).await.is_some() {
                        eprintln!(
                            "Warning: {rel_path} names no subject, so its rows have no key in \
                             {table}; none are ingested"
                        );
                        TabularStatus::Failed
                    } else {
                        // It has no rows to lose.
                        TabularStatus::Ingested
                    };
                    self.part.walk_status.insert(rel_path.to_string(), status);
                    return Ok(());
                };
                format!("sub-{sub}")
            }
            _ => String::new(),
        };

        // Defer every tabular file, whatever its identity, so siblings whose headers name the same
        // columns are ingested in one batched `read_csv`. The header is read in Rust to group by
        // those names, for a keyed table at the end of the run. The batch declares them to
        // `read_csv` outright, so no file pays for a dialect sniff.
        //
        // Statement-per-file is what this replaces, and the cost it avoided grows with the width
        // of the target table, because each statement binds every column of it again.
        let _t = timing::scope(Phase::TabularReadCsv);
        let file = PendingTabular {
            table,
            rel_path: rel_path.to_string(),
            // An absolute local path or `s3://` URL; the backend has already resolved the
            // scheme.
            source: self.fs.read_csv_source(Path::new(rel_path)).await?,
            aux,
            columns: Vec::new(),
        };
        self.part
            .walk_status
            .insert(rel_path.to_string(), TabularStatus::Ingested);
        if identity != RowIdentity::PerRow {
            let stat = self.part.file_stats.get(rel_path).copied();
            self.keyed_tabular.push((file, stat));
            return Ok(());
        }

        // Header from the concurrent prefetch; fall back to a direct read
        // if it wasn't prefetched (shouldn't happen for a per-row `.tsv`).
        let header = match self.part.tabular_header.remove(rel_path) {
            Some(header) => header,
            None => self.read_header(rel_path).await,
        };
        match header {
            Some(Ok(columns)) => self
                .part
                .pending_tabular
                .push(PendingTabular { columns, ..file }),
            // It has no rows.
            None => {}
            Some(Err(e)) => {
                eprintln!("Warning: cannot read {rel_path}: {e:#}");
                self.part
                    .walk_status
                    .insert(rel_path.to_string(), TabularStatus::Failed);
            }
        }
        Ok(())
    }

    /// The table that the schema's column rules (`rules.tabular_data`) give the rows of a TSV with
    /// a header.
    fn table_of(&self, rel_path: &str) -> Option<&TableSpec> {
        let (suffix, extension) = split_suffix_ext(rel_path);
        // Datatype from the path, or — for a file above a datatype directory, like
        // a session-level channels.tsv — inferred from the datatype dirs beneath it.
        let datatype = self
            .datatype_dir_in_path(rel_path)
            .or_else(|| self.infer_datatype(rel_path, &suffix, &extension));
        self.schema.tabular().route(&FileContext {
            // BIDS selector paths are dataset-relative with a leading slash.
            path: &format!("/{rel_path}"),
            datatype: datatype.as_deref(),
            suffix: Some(&suffix),
            extension: Some(&extension),
            sidecar: &Value::Null,
            dataset_type: self.dataset_type.as_deref(),
        })
    }

    /// Ingest the files of the keyed tables, once every part is indexed. The rows of a `scans.tsv`
    /// find their `file_id` by joining the registry, and can be about files of any part.
    ///
    /// Their headers are read only now, because a run from S3 forgets the files it has fetched
    /// after each part, and `read_csv` would fetch these a second time.
    ///
    /// `scans` is the `scans.tsv` satellite, not a file registry (docs/adr/0006), so it is
    /// filled from that file's contents and nothing else — the way `sessions` is filled
    /// from `sessions.tsv`. A dataset without one simply has no rows here.
    async fn flush_keyed_tabular(&mut self, db: &BidsDb, dataset_id: &str) -> Result<()> {
        let keyed = std::mem::take(&mut self.keyed_tabular);
        let mut headers = {
            let _t = timing::scope(Phase::Prefetch);
            let files = keyed.iter().map(|(f, stat)| (f.rel_path.clone(), *stat));
            self.read_headers(files.collect()).await
        };
        let _process = timing::scope(Phase::Process);
        let _t = timing::scope(Phase::TabularReadCsv);
        let (mut with_header, mut failed) = (Vec::new(), Vec::new());
        for (file, _) in keyed {
            match headers.remove(&file.rel_path).flatten() {
                Some(Ok(columns)) => with_header.push(PendingTabular { columns, ..file }),
                // It has no rows.
                None => {}
                Some(Err(e)) => {
                    eprintln!("Warning: cannot read {}: {e:#}", file.rel_path);
                    failed.push(self.file_key(dataset_id, &file.rel_path));
                }
            }
        }
        db.record_file_statuses(&failed, TabularStatus::Failed)?;
        self.flush_tabular(db, dataset_id, &with_header)
    }

    /// Ingest every deferred tabular file (Lever 1b), grouped by
    /// `(table, column names)` so each group is one `read_csv([f1,…,fN])` INSERT
    /// instead of N. Grouping by the exact column list keeps `other_data` precise (no
    /// `union_by_name` NULL fillers); `row_idx` reproduces TSV line order for positional
    /// tables, and order-insensitive ones have none (see [`build_tabular_batch_select`]).
    ///
    /// The key is the header's names, not its bytes, so neither a file's line ending nor a
    /// BOM keeps it out of a group (see [`tsv_header_from_line`]).
    ///
    /// Malformed rows can't poison the ingest transaction: `read_csv` uses the
    /// non-erroring relaxations in `non_poisoning_read_flags!` (`ignore_errors` /
    /// `null_padding` / `strict_mode=false`), so a bad row is padded or dropped
    /// rather than aborting the statement — `bids-validator-rs`, not bidslake, is
    /// the authority on tabular malformation. Because a malformed file cannot fail the read,
    /// there is no dry-run and no per-file fallback.
    ///
    /// The trade-off that buys: a batch is one `INSERT`, so if DuckDB cannot plan it (the files
    /// lack the column that their table is keyed by, say), none of its files gets any rows. They
    /// are recorded with `status = "failed"` rather than `"ingested"` on their registry rows, so
    /// the loss is visible instead of looking like an empty-but-successful ingest. An error while
    /// the batch runs, such as an IO error, aborts the transaction and with it the run.
    fn flush_tabular(
        &mut self,
        db: &BidsDb,
        dataset_id: &str,
        pending: &[PendingTabular],
    ) -> Result<()> {
        if pending.is_empty() {
            return Ok(());
        }

        // Group by (table, column names). The batch declares the key's columns to one
        // `read_csv`, so every column resolves identically in every member. Borrowed from
        // `pending`, so a wide header is not copied once per file to key it.
        //
        // Two files can list one session: one under `derivatives/`, and after it the dataset's own,
        // which is to give it its row. Within one statement, chance would decide. So a subject's
        // second file goes into a later group than its first.
        let mut groups: BTreeMap<(usize, &str, &[String]), Vec<usize>> = BTreeMap::new();
        let mut files_of: HashMap<&str, usize> = HashMap::new();
        for (i, p) in pending.iter().enumerate() {
            let earlier = match p.table.as_str() {
                "sessions" => *files_of.entry(&p.aux).and_modify(|n| *n += 1).or_insert(0),
                _ => 0,
            };
            groups
                .entry((earlier, p.table.as_str(), p.columns.as_slice()))
                .or_default()
                .push(i);
        }

        timing::count(Counter::PendingTabular, pending.len() as u64);
        timing::count(Counter::TabularGroups, groups.len() as u64);
        timing::count_max(
            Counter::TabularGroupMax,
            groups.values().map(Vec::len).max().unwrap_or(0) as u64,
        );

        // Each group is ingested in windows rather than one statement, to bound the size of
        // the SQL text: every member's path is embedded more than once — in the `read_csv` list
        // and in the `__src` join map — so a group of tens of thousands of files would otherwise
        // be a statement tens of megabytes long.
        //
        // Safe to split because nothing in the body is group-wide: `row_idx` is partitioned
        // by `__src`, so it is already per file.
        //
        // The registry says already that the files are `ingested` (see `Collected::walk_status`).
        for (&(_, table, columns), idxs) in &groups {
            let Some(spec) = self.schema.tabular().table(table) else {
                continue;
            };
            // A name the header repeats in exactly the same spelling is read once (see
            // `ReadColumns`).
            let repeated = ReadColumns::new(columns).exact_repeats();
            if !repeated.is_empty() {
                let names = repeated.into_iter().map(str::to_string).collect();
                let (_, files) = self
                    .repeated_columns
                    .entry((table.to_string(), names))
                    .or_insert_with(|| (pending[idxs[0]].rel_path.clone(), 0));
                *files += idxs.len();
            }
            for window in idxs.chunks(BATCH_WINDOW_FILES) {
                let members: Vec<&PendingTabular> = window.iter().map(|&i| &pending[i]).collect();
                let files: Vec<(&str, &str, &str)> = members
                    .iter()
                    .map(|m| (m.source.as_str(), m.rel_path.as_str(), m.aux.as_str()))
                    .collect();

                // Write the batch directly — no dry-run. `read_csv`'s non-erroring relaxations
                // (see `non_poisoning_read_flags!`) mean a malformed row is padded or dropped
                // rather than aborting, so it cannot poison the ingest transaction, which is
                // what made the dry-run's second read of every file unnecessary.
                //
                // Row order matters for positional tabular files — notably derivative
                // `*timeseries.tsv` (e.g. fMRIPrep confounds), where row N aligns with
                // volume N of the associated 4D image — so their line order is preserved
                // and `row_idx` records the row number. The ordering policy lives in the
                // ingestion schema (`Ingestion::ordered`);
                // see https://github.com/bids-standard/bids-2-devel/issues/98.
                let preserve_order = self.schema.ingestion().ordered(&spec.table);
                let store_undeclared =
                    self.schema.ingestion().undeclared(&spec.table) == Undeclared::Store;
                let (select, undeclared) = build_tabular_batch_select(
                    spec,
                    dataset_id,
                    &self.root_uri,
                    &files,
                    columns,
                    preserve_order,
                    store_undeclared,
                );
                // An undeclared name is a property of the *table*, not of the file it was seen in,
                // and a wide derivative table repeats the same names in every one of its files —
                // so recording each name once yields the same catalog as recording it once per
                // file.
                let fresh: Vec<String> = if store_undeclared {
                    Vec::new()
                } else {
                    undeclared
                        .into_iter()
                        .filter(|n| {
                            self.recorded_undeclared
                                .insert((spec.table.clone(), n.clone()))
                        })
                        .collect()
                };
                if !fresh.is_empty()
                    && let Err(e) = db.record_undeclared_columns(&spec.table, &fresh)
                {
                    eprintln!(
                        "Warning: recording undeclared columns for {}: {e}",
                        spec.table
                    );
                }
                // Keyed tables take the TSV's row over the synthesized stub. Both
                // always exist by now — there is a stub for every subject and session
                // seen, and these tables come last — so the two do collide on the primary
                // key, and the verb is what decides the winner. `OR REPLACE` states that
                // precedence outright rather than leaving it to whichever row is written first.
                // It decides between two roots' copies of one `participants.tsv` or
                // `samples.tsv` too: the root indexed last wins. A per-row table has no key to
                // collide on, and a re-index has cleared its earlier rows already (see
                // `BidsDb::clear_files`).
                //
                // `OR REPLACE` leaves alone each column that the statement does not name. So the
                // second `SELECT`, which has no rows, names those of the table, and one that the
                // file lacks becomes NULL. The key is not among them: a file without it has to
                // fail to bind, because a NULL in a key would abort the run. Only `dataset_id` is,
                // which every row has, because a table can have nothing but its key.
                let sql = match self.schema.primary_key(table) {
                    [] => format!("INSERT INTO {table} BY NAME {select}"),
                    key => format!(
                        "INSERT OR REPLACE INTO {table} BY NAME {select} \
                         UNION ALL BY NAME SELECT * EXCLUDE ({}) FROM {table} WHERE false",
                        key.iter()
                            .filter(|c| c.as_str() != "dataset_id")
                            .map(|c| quote_ident(c))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                };
                // None of the batch's rows are written. Its files are recorded as `failed`, so
                // that the registry tells them from those that were read and have no rows.
                if let Err(e) = db.conn.execute(&sql, []) {
                    eprintln!(
                        "Warning: batched tabular insert into {} failed: {e}",
                        spec.table
                    );
                    // One statement for the window, not one per member: the predicate scans
                    // `file_registry` rather than using its primary key, so a per-file update
                    // makes this pass cost `files × registry_rows`.
                    let ids: Vec<Uuid> = members
                        .iter()
                        .map(|m| self.file_key(dataset_id, &m.rel_path))
                        .collect();
                    db.record_file_statuses(&ids, TabularStatus::Failed)?;
                }
            }
        }
        Ok(())
    }

    /// Append one table's accumulated adapter-reader rows.
    ///
    /// Accumulated over many files because DuckDB plans a statement again on every execution: the
    /// catalog changes inside the ingest's open transaction, which invalidates any cached plan.
    /// When each file still had a `DELETE` and an insert of its own, profiling a 43,500-file
    /// FreeSurfer tree put 64% of the run inside those two calls, and only ~7% of *that* in the
    /// actual insert; the rest was the binder and the optimizer.
    ///
    /// Errors are logged, not propagated — matching what the per-file writes did, so a table
    /// an overlay names but the schema does not declare still leaves its file recorded
    /// `ingested` rather than aborting the dataset. The same goes for a value that DuckDB refuses,
    /// which costs every file in the batch its rows.
    fn flush_reader_table(&mut self, db: &BidsDb, table: &str) {
        let Some(pending) = self.part.pending_reader_rows.get_mut(table) else {
            return;
        };
        let rows = std::mem::take(pending);
        if let Err(e) = db.append_rows(&self.schema, table, &rows) {
            eprintln!("Warning: insert into {table} failed: {e}");
        }
    }

    /// Ingest the deferred matrix files, with one batch of statements per table window instead of
    /// one per file.
    ///
    /// Grouped by table alone: a matrix file's SQL varies with its target table's column
    /// mapping and ordering policy, and with two per-file values — its `file_id` and its
    /// materialized concepts. The first is shared by every file in a group, and the last two
    /// move into the batch's `VALUES` join map, exactly as `flush_tabular` carries a file's
    /// identity through `__src`.
    ///
    /// A window whose batched read fails falls back to the per-file path rather than dropping
    /// every file in it: `read_csv` over a list opens all of them, so one unreadable file would
    /// otherwise cost its neighbours their rows.
    ///
    /// A file the fallback cannot ingest, and every file of a window whose batched insert fails,
    /// is recorded `failed`, so its missing rows show in the registry instead of passing for an
    /// empty file that was read.
    async fn flush_matrix(&mut self, db: &BidsDb) -> Result<()> {
        if self.part.pending_matrix.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.part.pending_matrix);

        let mut groups: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, p) in pending.iter().enumerate() {
            groups.entry(p.table.as_str()).or_default().push(i);
        }

        // Failure is the only outcome written here. The walk already marked every deferred
        // matrix file `ingested`, and its registry row carries that status. The failures are
        // written in one statement after the loop, for the reason `record_file_statuses`
        // documents: the update scans `file_registry`, so one per file would cost
        // `files × registry_rows`.
        let mut failed: Vec<Uuid> = Vec::new();

        for (table, idxs) in groups {
            let Some(spec) = self.schema.tabular().table(table) else {
                continue;
            };
            let preserve_order = self.schema.ingestion().ordered(table);
            let concepts = self.schema.ingestion().materialized_concepts(table);

            for window in idxs.chunks(BATCH_WINDOW_FILES) {
                let members: Vec<&PendingMatrix> = window.iter().map(|&i| &pending[i]).collect();
                let files: Vec<String> = members
                    .iter()
                    .map(|m| self.csv_file(&m.rel_path, &m.source))
                    .collect();
                let read_csv = matrix_read_csv(&files);
                // One preflight for the window rather than one per file. It reads every file to
                // its end, a second, parallel read of the window, so it catches an unreadable file
                // wherever it sits. It reads the bare call, not the ordered shape the insert
                // builds on it, which would cost as much as the insert does (see
                // `preflight_whole_read`).
                if self.preflight_whole_read(&read_csv).is_err() {
                    for m in &members {
                        if self.ingest_matrix_file(db, m, spec).await? == TabularStatus::Failed {
                            failed.push(m.file_key);
                        }
                    }
                    continue;
                }

                let read_from = matrix_read_from(&read_csv, preserve_order);
                let sql = matrix_batch_sql(spec, &members, concepts, preserve_order, &read_from);
                // No rows landed, so every member is `failed`, as `flush_tabular` records a
                // failed batch. That status reaches the catalog only after an error the
                // transaction survives, such as a binder error (see
                // `TRANSACTION_INVALIDATION_POLICY`). An error that poisons the transaction fails
                // the whole run at its next statement anyway.
                if let Err(e) = db.conn.execute(&sql, []) {
                    eprintln!(
                        "Warning: batched matrix insert into {table} failed ({} files): {e}",
                        members.len()
                    );
                    failed.extend(members.iter().map(|m| m.file_key));
                }
            }
        }
        db.record_file_statuses(&failed, TabularStatus::Failed)?;
        Ok(())
    }

    /// Write the deferred stub `participants` and `sessions` rows.
    ///
    /// A row read from `participants.tsv` beats the stub of that subject. The two verbs see to
    /// that: a stub is inserted only if there is no row, and the keyed tables are ingested with
    /// `INSERT OR REPLACE`.
    fn flush_implicit_entities(&mut self, db: &BidsDb) -> Result<()> {
        let participants = std::mem::take(&mut self.part.pending_participants);
        db.insert_many_if_absent(&self.schema, "participants", &participants)?;
        let sessions = std::mem::take(&mut self.part.pending_sessions);
        db.insert_many_if_absent(&self.schema, "sessions", &sessions)?;
        Ok(())
    }

    /// Flush every table's remaining accumulated reader rows, and record the columns that the
    /// readers left out of them. Run after the per-file pass, beside the other deferred
    /// writes.
    fn flush_reader_rows(&mut self, db: &BidsDb) -> Result<()> {
        let tables: Vec<String> = self.part.pending_reader_rows.keys().cloned().collect();
        for table in tables {
            self.flush_reader_table(db, &table);
        }
        self.part.pending_reader_rows.clear();
        for (table, names) in std::mem::take(&mut self.part.reader_undeclared) {
            let fresh: Vec<String> = names
                .into_iter()
                .filter(|n| self.recorded_undeclared.insert((table.clone(), n.clone())))
                .collect();
            db.record_undeclared_columns(&table, &fresh)?;
        }
        Ok(())
    }

    /// The BIDS datatype for a file, taken from *any* datatype directory in its
    /// path. This deliberately differs from [`bids_core::datatype::parent_datatype`]
    /// (which matches only the immediate parent dir): the any-component match here
    /// mirrors the `datatype` DuckDB virtual column's `/({alt})/` regex (see
    /// `schema::dynamic`), so both classify nested/derivative layouts the same way.
    fn datatype_dir_in_path(&self, rel_path: &str) -> Option<String> {
        rel_path
            .split('/')
            .find(|c| self.datatypes.contains(*c))
            .map(|s| s.to_string())
    }

    /// Infer the datatype of a tabular file that has no datatype directory of its
    /// own (a session-/subject-level `channels.tsv`/`electrodes.tsv` that applies
    /// to the runs below it). The candidates are the datatypes appearing in directories
    /// *below* the file, and the schema's rules decide between them
    /// ([`Tabular::infer_datatype`](crate::schema::tabular::Tabular::infer_datatype)).
    fn infer_datatype(&self, rel_path: &str, suffix: &str, extension: &str) -> Option<String> {
        let below = self.datatypes_below.get(Path::new(rel_path).parent()?)?;
        let candidates: Vec<&str> = below.iter().map(String::as_str).collect();

        let path_with_slash = format!("/{rel_path}");
        let sidecar = Value::Null;
        let file = FileContext {
            path: &path_with_slash,
            datatype: None,
            suffix: Some(suffix),
            extension: Some(extension),
            sidecar: &sidecar,
            dataset_type: self.dataset_type.as_deref(),
        };
        let datatype = self.schema.tabular().infer_datatype(&file, &candidates)?;
        Some(datatype.to_string())
    }

    /// Ingest the part's deferred headerless recordings. Run in the flush phase, after its
    /// sidecars are collected (physio/stim column names come from the merged
    /// sidecar `Columns`) and its channels are ingested (motion column names come
    /// from the associated `_channels.tsv`).
    async fn flush_recordings(&self, db: &BidsDb) -> Result<()> {
        if self.part.pending_recordings.is_empty() {
            return Ok(());
        }
        // Built once for the whole flush: every recording asks the same index which
        // sidecars apply to it.
        let index = self.sidecar_index();
        // The registry has all of them as `ingested`. Those that are not are collected and
        // recorded at the end, for the reason `record_file_statuses` documents: the update scans
        // `file_registry`, so issuing one per recording costs `recordings × registry_rows`.
        let (mut skipped, mut failed) = (Vec::new(), Vec::new());
        for rec in &self.part.pending_recordings {
            let file_key = self.file_key(&rec.dataset_id, &rec.rel_path);
            match self.ingest_recording(db, rec, &index).await {
                Ok(TabularStatus::Skipped) => skipped.push(file_key),
                Ok(_) => {}
                Err(e) => {
                    eprintln!(
                        "Warning: failed to ingest recording {}: {}",
                        rec.rel_path, e
                    );
                    failed.push(file_key);
                }
            }
        }
        db.record_file_statuses(&skipped, TabularStatus::Skipped)?;
        db.record_file_statuses(&failed, TabularStatus::Failed)
    }

    /// The file `rel_path`, as an entry of the list that `read_csv` is given. `source` is its path or
    /// URL. One in S3 goes with its size, if that is known, which saves a request.
    fn csv_file(&self, rel_path: &str, source: &str) -> String {
        match self.part.file_stats.get(rel_path) {
            Some(&stat) if self.s3_httpfs.is_some() => crate::s3::with_stat(source, stat),
            _ => sql_file(source),
        }
    }

    /// Ingest one headerless recording. It is skipped if its column names could not be resolved,
    /// and an error if there are not as many of them as it has columns.
    async fn ingest_recording(
        &self,
        db: &BidsDb,
        rec: &PendingRecording,
        index: &SidecarIndex<'_>,
    ) -> Result<TabularStatus> {
        // Suffix → target table, from the schema-derived recording set.
        let Some(recording_spec) = self.schema.recordings().get(rec.suffix.as_str()) else {
            return Ok(TabularStatus::Skipped);
        };
        let table = recording_spec.table.as_str();
        // Typed columns if the schema declares any for this table (`physio`,
        // `physio_events`), empty otherwise — which is what makes `stim`/`motion` bare.
        let columns: Vec<ColumnSpec> = self.recording_columns(table);

        // Column names, in file order: from the associated channels file (motion) or
        // the merged sidecar `Columns` (physio/stim/physioevents).
        let (colnames, named_by) = match recording_spec.names {
            ColumnNames::Channels => (self.channel_columns(db, rec)?, "its channels.tsv"),
            ColumnNames::Sidecar => (self.sidecar_columns(rec, index), "`Columns` in its sidecar"),
        };
        if colnames.is_empty() {
            return Ok(TabularStatus::Skipped); // headerless file with no column names → skip
        }

        let source = self.fs.read_csv_source(Path::new(&rec.rel_path)).await?;

        let spec = TableSpec {
            table: table.to_string(),
            columns,
            identity: RowIdentity::PerRow,
            file_based: true,
            rule_ids: Vec::new(),
        };

        // Headerless read: supply the column names explicitly, all as VARCHAR (the
        // SELECT TRY_CASTs the schema-typed ones). `auto_detect=false` skips the
        // dialect sniffer — it trusts our explicit spec, and (crucially) an empty
        // or truncated file then yields zero rows instead of a sniff error that
        // would poison the whole ingest transaction.
        //
        // Each column is declared under the name `ReadColumns` gives it, because DuckDB refuses
        // an empty name there or two that differ only in case; `build_tabular_insert_sql`
        // derives the same names from `colnames` to refer to them.
        let cols = ReadColumns::new(&colnames);
        let repeated = cols.exact_repeats();
        if !repeated.is_empty() {
            eprintln!(
                "Warning: the column names given for {} repeat {repeated:?}; only the first \
                 column of each name is ingested",
                rec.rel_path
            );
        }
        // `non_poisoning_read_flags!` holds the options every TSV read shares. The batched read
        // of header-bearing files states the same `auto_detect=false` and `columns`, with
        // `header=true`.
        let read_opts = format!(
            "header=false, auto_detect=false, {}, columns={{{}}}",
            non_poisoning_read_flags!(),
            cols.struct_fields()
        );

        // The insert would not complain about a wrong number of names: DuckDB fills the columns
        // that are missing with NULL, and drops those that have no name.
        let file = self.csv_file(&rec.rel_path, &source);
        if let Some(line) = self.first_csv_line(&file, "line <> ''")? {
            let (names, columns) = (colnames.len(), line.split('\t').count());
            // Some programs end each line in a tab. A column that only begins without a value looks
            // the same in the first line.
            let has_value = format!("split_part(line, '\t', {columns}) <> ''");
            let fits = columns == names
                || (columns == names + 1 && self.first_csv_line(&file, &has_value)?.is_none());
            anyhow::ensure!(
                fits,
                "it has {columns} column(s), but {names} name(s) could be read from {named_by}"
            );
        }

        // Recordings are positional (row N is sample N), so preserve line order.
        let preserve_order = self.schema.ingestion().ordered(&spec.table);
        let store_undeclared = self.schema.ingestion().undeclared(&spec.table) == Undeclared::Store;
        let (sql, undeclared) = build_tabular_insert_sql(
            &spec,
            &file,
            self.file_key(&rec.dataset_id, &rec.rel_path),
            &colnames,
            &read_opts,
            preserve_order,
            store_undeclared,
        );
        if !store_undeclared {
            db.record_undeclared_columns(&spec.table, &undeclared)?;
        }
        db.conn.execute(&sql, [])?;
        Ok(TabularStatus::Ingested)
    }

    /// Ingest one headerless, whitespace-delimited matrix — the ingestion schema's `matrix`
    /// engine (`disposition: read`, `reader: "matrix"`).
    ///
    /// Nothing about the format is written down in Rust. The file's projected concepts route it
    /// through `rules.tabular_data` to a table ([`Tabular::route`](crate::schema::tabular::Tabular::route)), and
    /// that table's columns *in declared order* are the positional mapping: column *i* of the
    /// table is field *i* of the line. Fixing that order is what `initial_columns` is for, so a
    /// producer adds a headerless format with JSON alone.
    ///
    /// DuckDB does all the parsing. The read takes each line whole (see
    /// `non_poisoning_read_flags_lines!`), because these files separate their columns by *runs*
    /// of whitespace and `delim` is a fixed string — FSL writes `.par` with two spaces,
    /// FreeSurfer writes `.ctab` column-aligned, and one `delim` describes neither. So the split
    /// is `str_split_regex(…, '\s+')` in SQL and the typing is `TRY_CAST` to each column's
    /// declared type.
    ///
    /// **No line is dropped for being malformed.** A short line's missing fields index past the
    /// end of the list, and a garbage field fails its cast; both yield NULL rather than an
    /// error, so the row keeps its ordinal. That matters more than it looks: on a motion table
    /// `row_idx` *is* the volume ordinal, and dropping a line would silently shift every later
    /// volume against the image it describes. A NULL row is visible; a shifted trace is not.
    ///
    /// The rows may describe an image, as those of `feat_motion` do. The table's policy says so
    /// with a `describes`, and the images are then found by
    /// [`Self::resolve_projected_associations`].
    async fn ingest_matrix(
        &mut self,
        dataset_id: &str,
        rel_path: &str,
        spec: &TableSpec,
        facts: &FileFacts,
    ) -> Result<()> {
        // The engine writes `file_id` and `row_idx` and nothing else structural, which is the
        // per-row shape. A rule pointing it at a keyed table would silently write neither key.
        if spec.identity != RowIdentity::PerRow {
            eprintln!(
                "Warning: `matrix` rule for {rel_path} routes to {}, which is not a per-row table; skipping",
                spec.table
            );
            return Ok(());
        }
        // With no declared columns there is no positional mapping to apply, and the insert
        // would write rows of nothing but a key.
        if spec.columns.is_empty() {
            eprintln!(
                "Warning: `matrix` rule for {rel_path} routes to {}, which declares no columns; skipping",
                spec.table
            );
            return Ok(());
        }

        let source = self.fs.read_csv_source(Path::new(rel_path)).await?;
        // Deferred, not written here. See `flush_matrix`.
        self.part.pending_matrix.push(PendingMatrix {
            table: spec.table.clone(),
            rel_path: rel_path.to_string(),
            source,
            file_key: self.file_key(dataset_id, rel_path),
            concepts: self
                .schema
                .ingestion()
                .materialized_concepts(&spec.table)
                .iter()
                .map(|c| facts.get(c).map(str::to_string))
                .collect(),
        });
        Ok(())
    }

    /// The per-file matrix ingest, kept as the fallback for a window whose batched read
    /// DuckDB cannot open — one bad file would otherwise take its whole window's files with it,
    /// where the per-file path skips only the offender.
    ///
    /// Returns the file's outcome for the caller to record, which batches the status writes:
    /// `Failed` when DuckDB cannot read the file or its insert fails, each with a warning that
    /// names it, and `Ingested` otherwise.
    async fn ingest_matrix_file(
        &self,
        db: &BidsDb,
        pending: &PendingMatrix,
        spec: &TableSpec,
    ) -> Result<TabularStatus> {
        let rel_path = &pending.rel_path;
        let file_key = sql_uuid_lit(pending.file_key);

        // An order-preserving read of one file stays sequential: `row_number()` is assigned in
        // physical read order, and a sequential read makes that line order. The batched path
        // reads in parallel and numbers afterwards to overlap its files' opens; a single file
        // has nothing to overlap.
        let preserve_order = self.schema.ingestion().ordered(&spec.table);
        let read_opts = format!(
            "header=false, auto_detect=false, columns={{'line': 'VARCHAR'}}, {}{}",
            non_poisoning_read_flags_lines!(),
            if preserve_order {
                ", parallel=false"
            } else {
                ""
            }
        );
        let file = self.csv_file(rel_path, &pending.source);
        let read_from = format!("read_csv([{file}], {read_opts})");
        // Pre-flight on the throwaway connection, as the recording path does: a file DuckDB
        // cannot open would otherwise poison the whole ingest transaction.
        if let Err(e) = self.preflight_whole_read(&read_from) {
            eprintln!("Warning: cannot read matrix {rel_path}: {e}");
            return Ok(TabularStatus::Failed);
        }

        let mut selects: Vec<String> = vec![format!("{file_key} AS file_id")];
        if preserve_order {
            selects.push("(row_number() OVER () - 1)::BIGINT AS row_idx".to_string());
        }
        // Field *i* is column *i*; DuckDB lists are 1-based.
        for (i, c) in spec.columns.iter().enumerate() {
            selects.extend(cell_selects(c, &format!("raw.f[{}]", i + 1)));
        }
        // Materialized concepts as literals from the projection: a non-BIDS path encodes nothing
        // in its name, so a table that declares `concepts` has them written here rather than
        // derived from a path. Entities only, matching what `seed_row` puts on a reader's rows.
        for (concept, value) in self
            .schema
            .ingestion()
            .materialized_concepts(&spec.table)
            .iter()
            .zip(&pending.concepts)
        {
            let lit = value.as_deref().map_or_else(|| "NULL".to_string(), sql_lit);
            selects.push(format!("{lit} AS {}", quote_ident(concept)));
        }

        // Blank lines are filtered *before* the row number, so a trailing newline contributes no
        // phantom row; `comment='#'` has already dropped comment lines inside the reader.
        let sql = format!(
            "INSERT INTO {} BY NAME SELECT {} \
             FROM (SELECT str_split_regex(trim(line), '\\s+') AS f \
                   FROM {read_from} WHERE trim(line) <> '') AS raw",
            spec.table,
            selects.join(", "),
        );
        if let Err(e) = db.conn.execute(&sql, []) {
            eprintln!("Warning: failed to ingest matrix {rel_path}: {e}");
            return Ok(TabularStatus::Failed);
        }
        Ok(TabularStatus::Ingested)
    }

    /// The schema-declared columns of a recording table (`physio`, `physio_events`),
    /// or empty when the schema declares none — which is what makes `stim` and
    /// `motion` bare, every value landing untyped in `other_data`.
    fn recording_columns(&self, table: &str) -> Vec<ColumnSpec> {
        self.schema
            .tabular()
            .tables()
            .iter()
            .find(|t| t.table == table)
            .map(|t| t.columns.clone())
            .unwrap_or_default()
    }

    /// Column names for a physio/stim/physioevents recording, from the merged sidecar's
    /// `Columns` array (BIDS requires it for these files). Merged from the sidecars
    /// collected in memory — no disk re-read.
    fn sidecar_columns(&self, rec: &PendingRecording, index: &SidecarIndex) -> Vec<String> {
        let merged = index.merged(
            &rec.dataset_id,
            &rec.rel_path,
            &rec.suffix,
            &rec.entities,
            &mut Vec::new(),
        );
        merged
            .get("Columns")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Column names for a recording whose associated `_channels.tsv` names them
    /// (per `meta.associations.channels`) — `motion` in base BIDS.
    ///
    /// Which table holds those rows is routed through the schema rather than named:
    /// a `_channels.tsv` in this file's datatype is the same file that rule already
    /// ingested, so `motion` reads `motion_channels` without either name appearing
    /// here.
    fn channel_columns(&self, db: &BidsDb, rec: &PendingRecording) -> Result<Vec<String>> {
        let Some(base) = rec.rel_path.strip_suffix(&format!("_{}.tsv", rec.suffix)) else {
            return Ok(Vec::new());
        };
        let channels_path = format!("{base}_channels.tsv");
        let path_with_slash = format!("/{channels_path}");
        let datatype = self.datatype_dir_in_path(&rec.rel_path);
        let sidecar = Value::Null;
        let Some(spec) = self.schema.tabular().route(&FileContext {
            path: &path_with_slash,
            datatype: datatype.as_deref(),
            suffix: Some("channels"),
            extension: Some(".tsv"),
            sidecar: &sidecar,
            dataset_type: self.dataset_type.as_deref(),
        }) else {
            return Ok(Vec::new());
        };
        let channels_table = spec.table.clone();
        // Keyed by the channels file's own `file_id`, not its path: the per-row tables carry
        // only `file_id` now (docs/adr/0006). `row_idx` is what makes this correct — a
        // `_channels.tsv`'s line order maps onto the columns of the recording beside it.
        let sql = format!(
            "SELECT name FROM {channels_table} WHERE file_id = {} ORDER BY row_idx",
            sql_uuid_lit(self.file_key(&rec.dataset_id, &channels_path))
        );
        let mut stmt = db.conn.prepare(&sql)?;
        let names = stmt
            .query_map([], |r| r.get::<_, Option<String>>(0))?
            .filter_map(|r| r.ok().flatten())
            .collect();
        Ok(names)
    }

    /// Load the dataset-root `.bidsignore` and compile it with full gitignore
    /// semantics.
    ///
    /// BIDS specifies that `.bidsignore` follows gitignore rules, so we use the
    /// `ignore` crate rather than a bare glob set. This is what makes directory
    /// patterns (`logs/`, `figures/`), anchoring (`/derivatives`), and negation
    /// (`!keep.tsv`) behave correctly — a plain `GlobSet` silently mishandled all
    /// three. Only the root `.bidsignore` is consulted, per spec (nested datasets'
    /// ignore files are not applied when walking a parent).
    async fn load_bidsignore(&mut self) -> Result<()> {
        let bidsignore_path = Path::new(".bidsignore");

        let content = match self.fs.read_to_string(bidsignore_path).await {
            Ok(c) => c,
            Err(_) => return Ok(()), // no .bidsignore → nothing ignored
        };

        self.ignore_set = build_bidsignore(&content)?;
        Ok(())
    }

    /// Process IntendedFor field in sidecar to create file associations. Takes
    /// the already-parsed sidecar value so the JSON isn't re-parsed here.
    ///
    /// A target can be anywhere in the dataset, or not in it: such a reference is kept, as a path
    /// with a NULL id, rather than dropped.
    fn process_intended_for(&mut self, dataset_id: &str, source_file: &str, sidecar: &Value) {
        let targets = match sidecar.get("IntendedFor") {
            Some(Value::Array(targets)) => targets.as_slice(),
            Some(target) => std::slice::from_ref(target),
            None => return,
        };
        // Association type = the source file's BIDS datatype (fmap → "fieldmap"), derived from
        // the schema rather than guessed from path substrings.
        let assoc_type = match bids_core::datatype::parent_datatype(source_file, &self.datatypes) {
            Some("fmap") => "fieldmap",
            Some(dt) => dt,
            None => "intended_for",
        };
        // One that names another dataset is skipped (unresolved).
        let links: Vec<FileAssociation> = targets
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|target| Self::normalize_path(target, source_file))
            .map(|target| FileAssociation {
                source_file_id: self.file_key(dataset_id, source_file),
                target_file_id: self
                    .is_registered(&target)
                    .then(|| self.file_key(dataset_id, &target)),
                target_file_path: target,
                assoc_type: assoc_type.to_string(),
            })
            .collect();
        self.part.intended_for.extend(links);
    }

    /// Normalize an IntendedFor target into a full dataset-relative path so it matches
    /// `scans.file_path`, or `None` when it cannot be resolved to one *within this dataset*.
    ///
    /// BIDS allows:
    /// - a **BIDS URI** `bids:<name>:<path>` — an empty `<name>` (`bids::…`) means "this
    ///   dataset"; a non-empty `<name>` points into *another* dataset, which we cannot resolve
    ///   yet (no `DatasetLinks` resolution — see docs/adr/0003), so we skip it rather than
    ///   fabricate a wrong path (the old code produced `sub-01/bids:deriv:sub-01/…`);
    /// - a **dataset-relative** path, e.g. `sub-01/ses-mri/func/..._bold.nii.gz` (optionally
    ///   with a leading `/`);
    /// - a **subject-relative** (legacy) path, e.g. `ses-mri/func/..._bold.nii.gz`, relative to
    ///   the declaring file's subject directory.
    fn normalize_path(target: &str, source_file: &str) -> Option<String> {
        let target = match target.strip_prefix("bids:") {
            Some(rest) => match rest.split_once(':') {
                Some(("", path)) => path, // bids::<path> — this dataset
                Some((name, _)) => {
                    eprintln!(
                        "Note: IntendedFor target names dataset {name:?}; cross-dataset BIDS \
                         URIs are not resolved yet — skipping."
                    );
                    return None;
                }
                None => return None, // malformed: `bids:` with no `<name>:`
            },
            None => target,
        };
        let target = target.trim_start_matches('/');

        // Already dataset-relative.
        if target.starts_with("sub-") {
            return Some(target.to_string());
        }

        // Subject-relative: prepend the source file's subject directory.
        if let Some(sub) = source_file.split('/').next()
            && sub.starts_with("sub-")
        {
            return Some(format!("{}/{}", sub, target));
        }

        Some(target.to_string())
    }

    /// Schema-driven structural associations of the part: for each data file in the
    /// tree, resolve the schema's `meta.associations` (via the shared `bids_schema` resolver)
    /// into `(source data file → discovered associated file)` rows — events↔bold, bval/bvec↔dwi,
    /// channels/electrodes/coordsystem↔electrophysiology, physio, …
    ///
    /// The tree is made from the [registered paths](Self::registered_paths) of the part and of
    /// the folders above it, not read from the backend. The resolver only matches paths, so this
    /// works on every backend. A file that an `ignore` rule keeps out of the registry is not in
    /// the tree, so a structural association's `target_file_id` is never NULL.
    ///
    /// The files above the part are in the tree to be found. None of them can be the source of an
    /// association: only a file in a datatype folder can, and such a file is never above a part.
    fn resolve_structural_associations(&self, dataset_id: &str) -> Vec<FileAssociation> {
        let in_datatype_folder =
            |path: &str| bids_core::datatype::parent_datatype(path, &self.datatypes).is_some();
        let paths = self.registered_paths();
        // As in a dataset that needs an adapter, and then the tree would be built for nothing.
        if !paths.iter().any(|path| in_datatype_folder(path)) {
            return Vec::new();
        }
        let tree = FileTree::from_paths("", paths);
        let meta_assoc = self.schema.associations();
        // The entity, datatype and modality lookups depend only on the schema, so derive them
        // once here rather than re-walking the schema JSON for every file in the tree.
        let index = bids_schema::context::SchemaIndex::new(self.schema.raw());
        // Likewise built once: every file's association search parses the same tree's filenames
        // and walks the same directories.
        let assoc_index = bids_core::inheritance::AssociationIndex::new(&tree);

        let mut out = Vec::new();
        for file in tree.walk_files() {
            let file_ctx = bids_schema::context::FileContext::derive(file, &index);
            // Only data files (inside a datatype directory) can be association sources; skipping
            // the rest avoids evaluating selectors on `dataset_description.json`, READMEs, etc.
            // Filtering here rather than before the derive keeps one entry point: the derive is
            // string work, and the selectors — the expensive part — are still skipped.
            if file_ctx.datatype.is_none() {
                continue;
            }
            let ctx_value = file_ctx.to_selector_value();
            for h in bids_schema::associations::resolve_associations(
                meta_assoc,
                file,
                &assoc_index,
                &ctx_value,
            ) {
                let target = h.target_file.path.trim_start_matches('/');
                out.push(FileAssociation {
                    source_file_id: self.file_key(dataset_id, file.path.trim_start_matches('/')),
                    target_file_id: Some(self.file_key(dataset_id, target)),
                    target_file_path: target.to_string(),
                    assoc_type: h.name,
                });
            }
        }
        out
    }

    /// The same for the files that a term map named: for each one whose rows describe images, the
    /// images they describe.
    ///
    /// The rule is BIDS's, read off the projected concepts instead of the names. An image has to
    /// be one that can have the association (its `selectors`), and it has to have every label of
    /// the other file but the ones the association leaves free (its `target.entities`). Only the
    /// search differs. BIDS looks from an image up through the folders above it, where a file
    /// applies to everything below. A producer's layout puts what belongs to one run in the folder
    /// of that run, and often deeper than the images (`EVs/`). So this looks from the other file
    /// up, and stops at the first folder that has an image for it.
    ///
    /// Each folder is gone through once for each association, however many files are below it. A
    /// subject has hundreds of timing files, and asking every image about each of them would make
    /// the cost grow with the square of the dataset.
    fn resolve_projected_associations(&self, dataset_id: &str) -> Vec<FileAssociation> {
        let mut out = Vec::new();
        if self.part.companions.is_empty() {
            return out;
        }
        let meta_assoc = self.schema.associations();
        let index = bids_schema::context::SchemaIndex::new(self.schema.raw());

        fn folders(file_path: &str) -> impl Iterator<Item = &Path> {
            Path::new(file_path).ancestors().skip(1)
        }
        let mut images: HashMap<&Path, Vec<(&str, FileFacts)>> = self
            .part
            .companions
            .iter()
            .flat_map(|companion| folders(&companion.file_path))
            .map(|folder| (folder, Vec::new()))
            .collect();
        for file in self.above.projected.iter().chain(&self.part.imaging_files) {
            let Some(projected) = &file.projected else {
                continue;
            };
            let folder = folders(&file.file_path).next();
            if let Some(images) = folder.and_then(|folder| images.get_mut(folder))
                && is_image(&file.file_path)
            {
                let facts = projected_facts(&file.file_path, projected);
                // As for BIDS's own files: what has no datatype is not a data file.
                if facts.datatype.is_some() {
                    images.push((&file.file_path, facts));
                }
            }
        }

        let mut candidates: HashMap<(&Path, &str), Vec<&(&str, FileFacts)>> = HashMap::new();
        for companion in &self.part.companions {
            let association = companion.association.as_str();
            let free = bids_schema::associations::free_entities(meta_assoc, association);
            for folder in folders(&companion.file_path) {
                let candidates = candidates.entry((folder, association)).or_insert_with(|| {
                    let can_have = |(path, facts): &&(&str, FileFacts)| {
                        let context =
                            bids_schema::context::FileContext::projected(path, facts, &index);
                        bids_schema::associations::can_have(
                            meta_assoc,
                            association,
                            &context.to_selector_value(),
                        )
                    };
                    images[folder].iter().filter(can_have).collect()
                });
                let found = out.len();
                out.extend(
                    candidates
                        .iter()
                        .filter(|(_, image)| {
                            companion.entities.iter().all(|(entity, label)| {
                                free.contains(&entity.as_str())
                                    || image.get(entity) == Some(label.as_str())
                            })
                        })
                        .map(|(image, _)| FileAssociation {
                            source_file_id: self.file_key(dataset_id, image),
                            target_file_id: Some(self.file_key(dataset_id, &companion.file_path)),
                            target_file_path: companion.file_path.clone(),
                            assoc_type: association.to_string(),
                        }),
                );
                if out.len() > found {
                    break;
                }
            }
        }
        out
    }
}

/// Whether a file from another layout is an image: NIfTI or GIFTI, by the end of its name, which
/// takes in the CIFTI and surface variants (`.dtseries.nii`, `.func.gii`).
///
/// A term map puts text, tables and reports in the same datatype as the images they were made from.
/// BIDS tells the two apart by where a file is allowed to be, and says nothing about these. What
/// has rows that describe an image needs the difference, because the `selectors` of an association
/// may exclude no more than `.json`, as the one of `events` does.
fn is_image(file_path: &str) -> bool {
    [".nii", ".nii.gz", ".gii"]
        .iter()
        .any(|extension| file_path.ends_with(extension))
}

/// The metadata of a file that a term map named, with what the map said of it: the content of the
/// `.json` that has its name, in its folder. `by_name` holds each by its path without the
/// extension. `None` for a file without one, and for a companion file, whose `.json` is about the
/// image they both go with.
///
/// BIDS inheritance is not for these. It compares the entities and the suffix in the names of two
/// files, and a name from another layout has neither: `…_rfMRI_REST1_AP` and
/// `…_SpinEchoFieldMap1_AP` both read as no entities and the suffix `AP`, so each of the two would
/// get the metadata of both.
fn own_metadata(
    file_path: &str,
    projected: &Value,
    by_name: &HashMap<&str, &serde_json::Map<String, Value>>,
) -> Option<(serde_json::Map<String, Value>, FileFacts)> {
    let extension = projected
        .get("extension")
        .and_then(Value::as_str)
        .or_else(|| filename_extension(file_path))
        .unwrap_or_default();
    if COMPANION_EXTENSIONS.contains(&extension) {
        return None;
    }
    let metadata = by_name.get(file_path.strip_suffix(extension)?)?;
    Some(((*metadata).clone(), projected_facts(file_path, projected)))
}

/// The table that a gradient file's values go to. BIDS has b-values and b-vectors differ in their
/// extension. A layout that a term map describes may keep the names FSL gives them, `bvals` and
/// `bvecs`.
fn gradient_table(file_name: &str) -> &'static str {
    if file_name.ends_with(".bval") || file_name == "bvals" {
        "bvals"
    } else {
        "bvecs"
    }
}

/// Files per part of a dataset, unless [`BidsParser::with_part_files`] says otherwise.
///
/// What a part needs depends on its metadata. fMRIPrep writes some 100 KB of JSON for every ten
/// files, and this many of those take a gigabyte. Each part has statements of its own, so smaller
/// ones take time: a run was 4 to 13% slower with 2,000 files. With 10,000 it was 2 to 4% faster,
/// but took up to 60% more memory.
const PART_FILES: usize = 5_000;

/// Whether the file at `rel_path` is a `dataset_description.json`.
fn is_description(rel_path: &str) -> bool {
    Path::new(rel_path).ends_with(DESCRIPTION_FILE)
}

/// Files per batched-tabular window (see the loop in [`BidsParser::flush_tabular`]).
///
/// Not calibrated: the window exists to bound the length of the generated SQL, and any value
/// that keeps a statement to a few megabytes serves. Note the tradeoff runs both ways, so
/// smaller is not safer — the batch also declares the file's full column list once per window,
/// which for a table hundreds of columns wide is itself a large share of the statement.
///
/// Sizing it by the *cells* a window asks DuckDB to hold rather than by file count was tried
/// (2026-08) on the theory that a 1,841-column confounds table should batch fewer files than a
/// twelve-column events table. It does not pay: min-of-3 peak RSS on a generated wide-confounds
/// tree went **up**, 883 MB to 971 MB, because more windows means more concurrent `read_csv`
/// statements and their buffers. Narrowing the window all the way to one file per statement
/// does cut peak RSS (to ~807 MB), but that is just unbatching the read, which is the 5×
/// ingest win this path exists for.
const BATCH_WINDOW_FILES: usize = 512;

/// The BIDS `(suffix, extension)` of the file at `path`, via the shared bids-core parser. The
/// suffix is the trailing token (or the stem for `participants.tsv` / `samples.tsv`).
///
/// The parser gets the file's name alone. It takes the first dot for the start of the extension,
/// and a folder can have one too (`fmriprep-23.1.0/`).
fn split_suffix_ext(path: &str) -> (String, String) {
    let parts = read_entities(path.rsplit('/').next().unwrap_or(path));
    (parts.suffix, parts.extension)
}

/// Whether a DuckDB type needs a `TRY_CAST` when read from an all-varchar TSV
/// (so a `n/a` or otherwise unparseable cell becomes NULL rather than erroring).
///
/// `UUID` is deliberately absent, and `file_id_is_never_try_cast` pins it. A `TRY_CAST` is
/// exactly the wrong verb for a key: it turns a malformed id into a silent NULL, which is the
/// failure mode the whole of ADR 0006 exists to keep loud. Nothing writes an id through this
/// path today — the id arrives as a literal, not a TSV cell — but a schema declaring a `UUID`
/// column later would inherit whatever this says.
fn needs_try_cast(sql_type: &str) -> bool {
    matches!(
        sql_type,
        "DOUBLE"
            | "BIGINT"
            | "FLOAT"
            | "REAL"
            | "INTEGER"
            | "UBIGINT"
            | "BOOLEAN"
            | "TIMESTAMP"
            | "DATE"
            | "TIME"
    )
}

/// The SQL for a cell of text as a value of its column's type.
///
/// A date loses the time zone that BIDS lets it have, because the cast would refuse it. After a time
/// the cast ignores one. The values of a sidecar come out the same (see [`formats::read`]), so it
/// does not matter which file a value is in.
fn typed_cell(text: &str, sql_type: &str) -> String {
    if !needs_try_cast(sql_type) {
        return text.to_string();
    }
    if sql_type == "DATE" {
        let zone = sql_lit(formats::AFTER_A_DATE);
        return format!("TRY_CAST(regexp_replace({text}, {zone}, '') AS DATE)");
    }
    format!("TRY_CAST({text} AS {sql_type})")
}

/// The select that stores the time zone in a cell of column `c`, if the table has a column for it
/// (see [`formats::timezone_column`]).
///
/// Where the value is NULL, so is its time zone: `UNKNOWN` ends like a date that has one.
fn timezone_select(c: &ColumnSpec, text: &str) -> Option<String> {
    let column = formats::timezone_column(&c.name, &c.sql_type)?;
    let pattern = sql_lit(formats::timezone(&c.sql_type)?);
    Some(format!(
        "CASE WHEN {} IS NOT NULL THEN NULLIF(regexp_extract({text}, {pattern}, 1), '') END AS {}",
        typed_cell(text, &c.sql_type),
        quote_ident(&column)
    ))
}

/// The selects that store a cell of column `c`: its value, and the time zone after it.
fn cell_selects(c: &ColumnSpec, text: &str) -> impl Iterator<Item = String> {
    let value = typed_cell(text, &c.sql_type);
    let value = format!("{value} AS {}", quote_ident(&c.name));
    std::iter::once(value).chain(timezone_select(c, text))
}

/// One tabular read's columns: the file's own names, in file order, each paired with the name
/// `read_csv` reads that column under.
///
/// The two differ only where DuckDB will not take the file's own name. A read declares its
/// columns as a struct (`columns={'onset': 'VARCHAR', …}`), and DuckDB rejects an empty key
/// there, or two keys that differ only in case: its identifiers are case-insensitive, so the
/// struct sees a duplicate named argument. bids-examples ds002 has `feedback` and `Feedback` in
/// 68 of its 102 events headers, and ds009 has `NumTRs` and `numTRs` in every scans header.
/// That binder error used to cost the whole batch its rows, with its files recorded `failed`.
/// So such a column is read under an alias, and the SQL reaches every column through
/// [`Self::alias_of`] or [`Self::stored`].
///
/// The alias stays inside the read. Every name the catalog keeps is the file's own: a declared
/// column still matches its header name exactly, and an undeclared column's `other_data` key and
/// `tabular_undeclared_columns` name are case-sensitive strings. So `feedback` and `Feedback` are
/// stored side by side, as two sidecar keys that differ only in case already are
/// (`tests/test_other_data_case.rs`).
///
/// A name the header repeats *exactly* would leave its copies nothing to tell them apart by once
/// stored, so only its first column is read; [`Self::exact_repeats`] names the others, for the
/// caller to warn about.
struct ReadColumns<'a> {
    /// The file's own names.
    names: &'a [String],
    /// `aliases[i]` is the name column `i` is read under: `names[i]`, unless that is empty or
    /// repeats an earlier name in some case.
    aliases: Vec<String>,
    /// Each distinct name's first column.
    first: HashMap<&'a str, usize>,
}

impl<'a> ReadColumns<'a> {
    /// Deterministic in `names`, so a read's declared columns and the SQL that refers to them can
    /// each derive it from the same header.
    fn new(names: &'a [String]) -> Self {
        // ASCII folding, because it is DuckDB's: `columns={'É': …, 'é': …}` binds two columns,
        // where `'K'` and `'k'` are a duplicate.
        fn fold(s: &str) -> String {
            s.to_ascii_lowercase()
        }
        // Every name in the header, so that an alias never takes a later column's own name.
        let in_header: HashSet<String> = names.iter().map(|n| fold(n)).collect();
        let mut taken: HashSet<String> = HashSet::new();
        let aliases = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                if !name.is_empty() && taken.insert(fold(name)) {
                    return name.clone();
                }
                let mut alias = format!("{name}__{i}");
                while in_header.contains(&fold(&alias)) || !taken.insert(fold(&alias)) {
                    alias.push('_');
                }
                alias
            })
            .collect();
        let mut first = HashMap::new();
        for (i, name) in names.iter().enumerate() {
            first.entry(name.as_str()).or_insert(i);
        }
        Self {
            names,
            aliases,
            first,
        }
    }

    /// The name the first column called exactly `name` is read under, if the file has one.
    fn alias_of(&self, name: &str) -> Option<&str> {
        self.first.get(name).map(|&i| self.aliases[i].as_str())
    }

    /// `(name, alias)` for the first column of each distinct non-empty name, in file order: the
    /// columns that can be stored under their own name.
    fn stored(&self) -> impl Iterator<Item = (&'a str, &str)> {
        self.names
            .iter()
            .enumerate()
            .filter(|&(i, name)| !name.is_empty() && self.first[name.as_str()] == i)
            .map(|(i, name)| (name.as_str(), self.aliases[i].as_str()))
    }

    /// Each non-empty name the header holds more than once in exactly the same spelling, in the
    /// order of its first repeat. Only its first column is read.
    fn exact_repeats(&self) -> Vec<&'a str> {
        let mut out: Vec<&'a str> = Vec::new();
        for (i, name) in self.names.iter().enumerate() {
            if !name.is_empty() && self.first[name.as_str()] != i && !out.contains(&name.as_str()) {
                out.push(name.as_str());
            }
        }
        out
    }

    /// The fields of `read_csv`'s `columns={…}` struct: every column, all `VARCHAR`.
    fn struct_fields(&self) -> String {
        self.aliases
            .iter()
            .map(|a| format!("{}: 'VARCHAR'", sql_lit(a)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Build the `INSERT … SELECT … FROM read_csv(…)` that ingests **one** tabular file into its
/// table. DuckDB does the parsing (gzip, `n/a`→NULL, typing); we shape the SELECT so that:
/// - structural columns are filled from the file's location (`dataset_id` constant,
///   `file_path` the file's own path, `row_idx` an ordinal);
/// - each schema-declared column present in the file is `TRY_CAST` to its type;
/// - every other column is folded into `other_data` as JSON.
///
/// This is the **headerless continuous-recording** path, and its only caller is
/// [`BidsParser::ingest_recording`] — every header-bearing file is deferred and written by
/// [`build_tabular_batch_select`] instead, so nothing keyed (`participants`, `scans`, …)
/// reaches here. Hence the plain `RowIdentity::PerRow` shape: a recording is one row per
/// sample, keyed by nothing.
///
/// `colnames` is the file's column names, from the sidecar `Columns` or the associated
/// channels table (a headerless file has no header to read them from). Columns the schema
/// declares but the file lacks are simply omitted — `INSERT … BY NAME` leaves them NULL.
/// `file` is what [`BidsParser::csv_file`] makes of it, and `read_opts` is the `read_csv` argument
/// list after it. It must declare each column under the name [`ReadColumns`] gives it, which this
/// derives from `colnames` too.
// A SQL builder with many distinct inputs; grouping them into a struct would add
// indirection without clarity, and `preserve_order` mirrors `build_tabular_batch_select`.
#[allow(clippy::too_many_arguments)]
fn build_tabular_insert_sql(
    spec: &TableSpec,
    file: &str,
    file_id: Uuid,
    colnames: &[String],
    read_opts: &str,
    preserve_order: bool,
    store_undeclared: bool,
) -> (String, Vec<String>) {
    debug_assert!(
        matches!(spec.identity, RowIdentity::PerRow),
        "only the headerless-recording path reaches here, and a recording is per-row; \
         a keyed table must go through build_tabular_batch_select"
    );
    let cols = ReadColumns::new(colnames);
    let mut selects: Vec<String> = Vec::new();

    selects.push(format!("{} AS file_id", sql_uuid_lit(file_id)));
    // `row_number() OVER ()` numbers rows in physical read order; under the `parallel=false`
    // read forced below, that is file line order — which for a recording is sample order, so it
    // is load-bearing rather than cosmetic. Gated on the same flag as the column's existence in
    // the DDL: a table whose order is not load-bearing has no `row_idx` to write to.
    if preserve_order {
        selects.push("(row_number() OVER () - 1)::BIGINT AS row_idx".to_string());
    }

    // Schema-declared data columns present in the file, TRY_CAST to their type.
    let mut known: HashSet<&str> = HashSet::new();
    for c in &spec.columns {
        known.insert(c.name.as_str());
        let Some(alias) = cols.alias_of(&c.name) else {
            continue; // omitted → BY NAME leaves it NULL
        };
        selects.extend(cell_selects(c, &quote_ident(alias)));
    }

    // Everything else → other_data JSON (in file order), keyed by the file's own names. An
    // empty name is not stored: it names nothing. Under `undeclared: catalog` the table has no
    // `other_data` column, so these are not projected — the file on disk is the record of
    // them — but they are still computed, so the caller can record their names.
    let stored: Vec<(&str, &str)> = cols.stored().filter(|(c, _)| !known.contains(c)).collect();
    if store_undeclared && !stored.is_empty() {
        let pairs: Vec<String> = stored
            .iter()
            .map(|&(c, alias)| format!("{}, {}", sql_lit(c), quote_ident(alias)))
            .collect();
        selects.push(format!("json_object({}) AS other_data", pairs.join(", ")));
    }
    let extras: Vec<&str> = stored.iter().map(|&(c, _)| c).collect();

    // Order matters here: a recording is positional, so the read must be sequential for the
    // `row_number()` above to reproduce file line order — a parallel read would scramble
    // `row_idx` and with it the sample order. See bids-standard/bids-2-devel#98.
    let sequential = if preserve_order {
        ", parallel=false"
    } else {
        ""
    };
    let sql = format!(
        "INSERT INTO {} BY NAME SELECT {} FROM read_csv([{file}], {read_opts}{sequential})",
        spec.table,
        selects.join(", "),
    );
    (sql, extras.into_iter().map(str::to_string).collect())
}

/// The `row_idx` select of an ordered batch, in [`build_tabular_batch_select`] and
/// [`matrix_batch_sql`]: each file's rows numbered from 0 in `__grn` order.
///
/// `__grn` is a global `row_number()` over the batch's materialized read, which keeps each
/// file's lines in line order but may interleave the files. Numbering within each file by
/// `__grn` is line order however they interleave. Rebasing `__grn` to each file's first instead
/// (`__grn - MIN(__grn)`) would need every file's rows contiguous, which only a sequential read
/// guarantees; and a partition with no `ORDER BY` may number its rows in any order.
const ORDERED_ROW_IDX: &str =
    "(row_number() OVER (PARTITION BY raw.__src ORDER BY raw.__grn) - 1)::BIGINT AS row_idx";

/// Build the batched `SELECT` for a group of per-row tabular files that share a
/// table and column names (Lever 1b) — one `read_csv([f1,…,fN])` in place of N. The
/// caller prefixes it with `INSERT INTO … BY NAME` for the real write. `files` is
/// (read_csv source — canonical local path or `s3://` URL, dataset-relative path).
///
/// Shape mirrors [`build_tabular_insert_sql`]'s `PerRow` arm, generalized to many
/// files:
/// - `file_path` comes from `read_csv`'s emitted `filename` column, joined back to
///   the dataset-relative path through a `VALUES` map (the abs path is unique per
///   file, so the join is 1:1 and never changes row multiplicity);
/// - `row_idx`: when `preserve_order`, each file's rows numbered from 0 in line
///   order ([`ORDERED_ROW_IDX`]), the same per-file line index the single-file path
///   produces. The batch is read in parallel into a `MATERIALIZED` CTE and numbered
///   from there, so DuckDB still reads its files concurrently (a network-FS win).
///   When not (order-insensitive tables — see the ingestion schema `ordered`
///   policy), the table has no `row_idx` and the rows stream straight from
///   `read_csv`.
/// - data columns `TRY_CAST` to their declared type; every remaining header column
///   folds into `other_data`. Because the group shares one list of column names,
///   `other_data` carries exactly each file's real columns — no `union_by_name` NULL
///   fillers.
///
/// `files` is `(read_csv source, dataset-relative path, aux)`, where `aux` is the
/// per-file value the identity needs — see [`PendingTabular::aux`].
///
/// The source column is named `__src` rather than taking `filename=true`'s default,
/// because `scans.tsv` has a column called `filename` of its own. Naming it out of the
/// way is what lets a per-file table batch at all; the collision previously sent those
/// files down a statement-per-file path.
fn build_tabular_batch_select(
    spec: &TableSpec,
    dataset_id: &str,
    root_uri: &str,
    files: &[(&str, &str, &str)],
    columns: &[String],
    preserve_order: bool,
    store_undeclared: bool,
) -> (String, Vec<String>) {
    // Only a per-row table has a `row_idx` for an order to be recorded in, so only a per-row
    // table can want an order-preserving read. That matters rather than being tidy: preserving
    // order costs holding the whole read in a materialized CTE *and* two window passes over it,
    // and `Ingestion::ordered` defaults to true — so without this the keyed tables would pay
    // both to compute a `__grn` their arms never select.
    let preserve_order = preserve_order && matches!(spec.identity, RowIdentity::PerRow);

    // The file's columns under the names the read gives them (see [`ReadColumns`]), and how the
    // select reaches one.
    let cols = ReadColumns::new(columns);
    let raw = |alias: &str| format!("raw.{}", quote_ident(alias));

    let mut selects: Vec<String> = Vec::new();
    // Which of the file's own columns the identity consumes structurally rather than
    // storing as data.
    let mut structural: HashSet<&str> = HashSet::new();
    // The file's own columns this select reads, by the names the read gives them. Collected so
    // the order-preserving subquery below can project just these — see the comment there.
    let mut referenced: Vec<&str> = Vec::new();
    // The condition each part of an entity's key puts on a row.
    let mut has_key: Vec<String> = Vec::new();

    // The value of a declared column. In an entity table an id is always spelled with its BIDS
    // prefix, even where the file leaves it out, so that the row lands on the one the walk or
    // another root wrote for that entity, and `derived_from` matches the `sample_id` it names. A
    // blank id is missing, as `n/a` is. The per-row tables keep the file's own text.
    let is_entity_table = matches!(spec.identity, RowIdentity::PerEntity { .. });
    let value = |c: &ColumnSpec, alias: &str| {
        let col = raw(alias);
        match &c.id_prefix {
            Some(prefix) if is_entity_table => {
                let prefix = sql_lit(prefix);
                format!(
                    "CASE WHEN starts_with({col}, {prefix}) THEN {col} \
                     ELSE {prefix} || NULLIF({col}, '') END"
                )
            }
            _ => typed_cell(&col, &c.sql_type),
        }
    };

    match &spec.identity {
        // One row per data file, named by the table's own `filename` column, relative
        // to the directory the `scans.tsv` sits in — which is `m.aux`.
        RowIdentity::PerFile => {
            structural.insert("filename");
            if let Some(alias) = cols.alias_of("filename") {
                referenced.push(alias);
                // Unlike every other arm, the key cannot come from the map: a `scans.tsv`
                // lists *other* files, one per row, so the row's own `filename` decides which
                // registry entry it is about. Resolved by joining the registry on the path
                // the row constructs (relative to the TSV's own directory, `m.aux`).
                //
                // An inner join, so a `scans.tsv` naming a file the walk never saw
                // contributes no row — which is what the foreign key would enforce anyway,
                // and better than a row pointing at nothing.
                selects.push("fr.file_id AS file_id".to_string());
            }
        }
        RowIdentity::PerEntity { key, per_subject } => {
            // Entity tables are dataset-keyed, not file-keyed: a participant is a property of
            // the dataset, and lives on whether or not any one file mentions them.
            selects.push(format!("{} AS dataset_id", sql_lit(dataset_id)));
            // The subject the file belongs to, from its filename.
            if *per_subject {
                selects.push("m.aux AS participant_id".to_string());
            }
            for c in key {
                structural.insert(&c.name);
                // Without the column the insert has no key to write. It fails to bind, and the
                // file is recorded `failed`.
                if let Some(alias) = cols.alias_of(&c.name) {
                    referenced.push(alias);
                    let id = value(c, alias);
                    has_key.push(format!("{id} IS NOT NULL"));
                    selects.push(format!("{id} AS {}", quote_ident(&c.name)));
                }
            }
        }
        RowIdentity::PerRow => {
            selects.push("m.fid AS file_id".to_string());
            // The one per-row table that says which dataset a row is about, because an adapter's
            // rows in it have no file to say it for them.
            if spec.table == DESCRIPTIONS_TABLE {
                selects.push(format!("{} AS dataset_id", sql_lit(dataset_id)));
            }
            // `row_idx` only when the table has the column, which is only when its order is
            // load-bearing — the same condition, so the two cannot disagree. The read below
            // keeps each file's lines in line order, so numbering a file's rows by `__grn`
            // gives its per-file line index.
            if preserve_order {
                selects.push(ORDERED_ROW_IDX.to_string());
            }
        }
    }

    // Schema-declared data columns present in the file, TRY_CAST to their type. A
    // column the identity already consumed above is skipped: emitting it again would
    // give the SELECT two outputs of the same name, which `INSERT ... BY NAME` sees as
    // a column the table does not have.
    let mut known: HashSet<&str> = HashSet::new();
    for c in &spec.columns {
        if structural.contains(c.name.as_str()) {
            continue;
        }
        known.insert(c.name.as_str());
        let Some(alias) = cols.alias_of(&c.name) else {
            continue; // omitted → BY NAME leaves it NULL
        };
        referenced.push(alias);
        selects.push(format!("{} AS {}", value(c, alias), quote_ident(&c.name)));
        selects.extend(timezone_select(c, &raw(alias)));
    }

    // Everything else → other_data JSON, keyed by the file's own names. Identical column set
    // across the group, so these are exactly each file's real extras. Empty names are not
    // stored, as in `build_tabular_insert_sql`. Computed even when they will not be
    // projected, because the caller records the names in
    // `tabular_undeclared_columns` — deriving both from this one list is what keeps
    // "what we dropped" and "what we recorded dropping" in agreement.
    let stored: Vec<(&str, &str)> = cols
        .stored()
        .filter(|(c, _)| !known.contains(c) && !structural.contains(c))
        .collect();
    if store_undeclared && !stored.is_empty() {
        let pairs: Vec<String> = stored
            .iter()
            .map(|&(c, alias)| format!("{}, {}", sql_lit(c), raw(alias)))
            .collect();
        selects.push(format!("json_object({}) AS other_data", pairs.join(", ")));
        referenced.extend(stored.iter().map(|&(_, alias)| alias));
    }
    let extras: Vec<&str> = stored.iter().map(|&(c, _)| c).collect();

    // Hand DuckDB the schema instead of letting it sniff one. The column names are already
    // known here — they are what the group was formed by, and every member's header has
    // them — so the sniffer would only be re-deriving what we can state. The sniff is paid per
    // *file*, not per group, and its cost scales with the header's width, so on a wide
    // derivative table it dominates the read: measured 2026-08 on a 387-file fMRIPrep
    // confounds tree (1,852 columns, ~451 rows, ~4.1 GB), 0.67 s per file sniffing against
    // 0.03 s with the columns declared.
    //
    // Every physical column must be listed, each under a name DuckDB accepts, which
    // `ReadColumns` supplies, an empty name (a trailing tab) included. Such a header was once
    // left to the sniffer, which names an empty column after its index (`column2`) and renames
    // a real column of that name (`column2_1`), as it renames a repeat (`Feedback_1`): the real
    // `column2` was then read from the empty one. It also guessed a dialect per file, taking a
    // `'` for a quote or a `#` line for a comment, where every other header is read in the one
    // dialect stated here.
    // `parallel=false` is for the line breaks inside quotes that Python and spreadsheets write. In
    // a read of few files, DuckDB would otherwise divide each one among threads, and refuse the
    // whole read because of one such file (see `non_poisoning_read_flags!`).
    let read_opts = format!(
        "header=true, auto_detect=false, parallel=false, columns={{{}}}, {}",
        cols.struct_fields(),
        non_poisoning_read_flags!()
    );

    let locals = files
        .iter()
        .map(|(l, _, _)| sql_file(l))
        .collect::<Vec<_>>()
        .join(", ");
    // `fid` is each source file's registry key, computed in Rust and carried into the SQL as
    // a literal: `file_id` is a SHA-256 (see [`file_id`]) and DuckDB cannot reproduce it.
    let map_values = files
        .iter()
        .map(|(l, r, aux)| {
            format!(
                // The `::UUID` on the id matters here beyond documentation: without it
                // the `VALUES` column infers `VARCHAR`, and a `VARCHAR` compares to a
                // `UUID` under equality only.
                "({}, {}, {}, {})",
                sql_lit(l),
                sql_lit(r),
                sql_lit(aux),
                sql_uuid_lit(file_id(dataset_id, root_uri, r))
            )
        })
        .collect::<Vec<_>>()
        .join(", ");

    // Both reads overlap the batch's files, one per worker thread, instead of paying each file's
    // open latency in turn. The ordered read
    // lands in a `MATERIALIZED` CTE and is numbered from there, because a `row_number()`
    // window directly over `read_csv` serializes the scan beneath it to one file at a time,
    // with or without `parallel=false`. The CTE keeps each file's lines in line order, which is
    // all `ORDERED_ROW_IDX` needs (psadil/bidslake#39).
    let from = if preserve_order {
        // Project inside the CTE rather than `SELECT *`. The CTE holds its entire input, and
        // `*` makes that every column of every row where the outer select reads a handful. On
        // a table hundreds of columns wide that is the difference between holding what the
        // insert needs and holding the whole file. The unordered branch needs no such care:
        // with no subquery, DuckDB pushes the outer projection into `read_csv`.
        let mut projected: Vec<String> = vec!["__src".to_string()];
        projected.extend(referenced.iter().map(|c| quote_ident(c)));
        projected.dedup();
        let projected = projected.join(", ");
        format!(
            "(WITH __read AS MATERIALIZED \
             (SELECT {projected} FROM read_csv([{locals}], {read_opts}, filename='__src')) \
             SELECT {projected}, row_number() OVER () AS __grn FROM __read) AS raw"
        )
    } else {
        format!("read_csv([{locals}], {read_opts}, filename='__src') AS raw")
    };

    // A `scans.tsv` names a different file on every row, so its key is resolved against the
    // registry by the path the row builds rather than carried in the map. Every other identity
    // is about the source file itself, whose key `m.fid` already holds.
    let registry_join = if spec.identity == RowIdentity::PerFile {
        // A `scans.tsv` with no `filename` column still names one here, and fails to bind, as
        // it always has.
        let filename = raw(cols.alias_of("filename").unwrap_or("filename"));
        format!(
            " JOIN file_registry fr ON fr.dataset_id = {ds} AND fr.root_uri = {root} \
             AND fr.file_path = CASE WHEN m.aux = '' THEN {filename} \
             ELSE m.aux || '/' || {filename} END",
            ds = sql_lit(dataset_id),
            root = sql_lit(root_uri),
        )
    } else {
        String::new()
    };

    // A row that lacks part of its key names no entity, so it is dropped like any other
    // malformed row. Inserting it would violate the primary key, which aborts the whole ingest.
    let keyed_only = if has_key.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", has_key.join(" AND "))
    };

    let sql = format!(
        "SELECT {selects} FROM {from} \
         JOIN (VALUES {map_values}) AS m(abs, rel, aux, fid) ON raw.__src = m.abs{registry_join}\
         {keyed_only}",
        selects = selects.join(", "),
    );
    (sql, extras.into_iter().map(str::to_string).collect())
}

/// The `read_csv(...)` call for a batched matrix read: every member file in one read, with the
/// source path emitted as `__src` so the join map can attach each row's identity.
///
/// The window's preflight reads this call bare, and [`matrix_read_from`] shapes it for the
/// insert, so the check reads exactly the files and options the insert does.
///
/// `files` are what [`BidsParser::csv_file`] makes of them.
fn matrix_read_csv(files: &[String]) -> String {
    format!(
        "read_csv([{files}], header=false, auto_detect=false, columns={{'line': 'VARCHAR'}}, \
         {}, filename='__src')",
        non_poisoning_read_flags_lines!(),
        files = files.join(", "),
    )
}

/// The `FROM` clause for a batched matrix read, over a [`matrix_read_csv`] call.
///
/// Blank lines are filtered before `__grn` numbers the survivors, so a trailing newline
/// contributes no phantom row — the same ordering the per-file path relies on.
///
/// An ordered read is the batched tabular path's construction (see
/// [`build_tabular_batch_select`]): a parallel read into a `MATERIALIZED` CTE, numbered from
/// there, so the files are read concurrently and each keeps its lines in line order for
/// [`ORDERED_ROW_IDX`].
fn matrix_read_from(read_csv: &str, preserve_order: bool) -> String {
    if preserve_order {
        format!(
            "(WITH __read AS MATERIALIZED \
              (SELECT line, __src FROM {read_csv}) \
              SELECT str_split_regex(trim(line), '\\s+') AS f, __src, \
              row_number() OVER () AS __grn FROM __read \
              WHERE trim(line) <> '') AS raw"
        )
    } else {
        format!(
            "(SELECT str_split_regex(trim(line), '\\s+') AS f, __src \
              FROM {read_csv} \
              WHERE trim(line) <> '') AS raw"
        )
    }
}

/// The batched `INSERT` for one window of matrix files.
///
/// Mirrors the per-file statement it replaces column for column; the only difference is that
/// `file_id` and the materialized concepts come from a joined `VALUES` map rather than being
/// literals, because they are the two things that vary per file.
fn matrix_batch_sql(
    spec: &TableSpec,
    members: &[&PendingMatrix],
    concepts: &[String],
    preserve_order: bool,
    read_from: &str,
) -> String {
    let mut selects: Vec<String> = vec!["m.fid AS file_id".to_string()];
    if preserve_order {
        // Each file's first row becomes index 0.
        selects.push(ORDERED_ROW_IDX.to_string());
    }
    // Field *i* is column *i*; DuckDB lists are 1-based.
    for (i, c) in spec.columns.iter().enumerate() {
        selects.extend(cell_selects(c, &format!("raw.f[{}]", i + 1)));
    }
    for (i, concept) in concepts.iter().enumerate() {
        selects.push(format!("m.c{i} AS {}", quote_ident(concept)));
    }

    let map_values = members
        .iter()
        .map(|m| {
            let mut cells = vec![sql_lit(&m.source), sql_uuid_lit(m.file_key)];
            cells.extend(
                m.concepts
                    .iter()
                    .map(|v| v.as_deref().map_or_else(|| "NULL".to_string(), sql_lit)),
            );
            format!("({})", cells.join(", "))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut map_cols = vec!["abs".to_string(), "fid".to_string()];
    map_cols.extend((0..concepts.len()).map(|i| format!("c{i}")));

    format!(
        "INSERT INTO {} BY NAME SELECT {} FROM {read_from} \
         JOIN (VALUES {map_values}) AS m({}) ON raw.__src = m.abs",
        spec.table,
        selects.join(", "),
        map_cols.join(", "),
    )
}

/// Parse a TSV file's header, read in Rust (via [`BidsFileSystem::read_first_line`]), into the
/// file's own column names.
///
/// Read here rather than asked of DuckDB because the header is what files are *grouped by*,
/// so it is needed before any `read_csv` runs — and once known it is declared to `read_csv`
/// outright, which is what lets the batch skip the dialect sniffer entirely.
///
/// The names are the line without a leading UTF-8 BOM, split on the fixed tab. Batches key on
/// them (see [`BidsParser::flush_tabular`]), the read declares them (see [`ReadColumns`]), and the
/// schema's columns are matched against them.
///
/// So two files whose headers name the same columns share a batch even when one ends its
/// lines in CRLF and the other in LF, or only one starts with a BOM. A declared read takes
/// them together, in either order: it ends each file's rows at that file's own line endings,
/// and skips each file's header line, BOM and all. Batches were once keyed on the raw line,
/// `\r` and BOM kept, because a batch read in the dialect DuckDB sniffed from its first file
/// could not take CRLF and LF files together: grouping `xeeg_hed_score`'s failed the whole
/// dataset's ingest. `xeeg_mixed_line_endings_batch_correctly` in `tests/tabular_row_order.rs`
/// guards that case, and those files now share a batch.
///
/// `None` if the header is empty.
fn tsv_header_from_line(line: &str) -> Option<Vec<String>> {
    let line = line.strip_prefix('\u{feff}').unwrap_or(line);
    if line.is_empty() {
        return None;
    }
    Some(line.split('\t').map(str::to_string).collect())
}

/// The extensions of a data file's *companions* — the sidecar, tabular and gradient files
/// that sit beside it. Claimed before the datatype is consulted, so a `.json` or `.tsv`
/// beside a `.nii.gz` is never a second data file (the companion rule, docs/adr/0006).
///
/// `pub` so the integration tests and their `count_data_files` helper build SQL
/// `extension NOT IN (…)` predicates from this same list: ingest control flow and test
/// queries share one spelling of the rule rather than a test guarding two copies (the
/// hand-copied-list drift a deleted corpus test once existed to catch — see the note in
/// the test module).
pub const COMPANION_EXTENSIONS: &[&str] = &[".json", ".tsv", ".tsv.gz", ".bval", ".bvec"];

/// The stable identity of one file in the catalog: the first **128 bits** of
/// `SHA-256(dataset_id \x1f root_uri \x1f file_path)`, stored as a `UUID`.
///
/// This is a **stored** primary key that every satellite table foreign-keys to, so it must be
/// reproducible from the three identity columns alone — across runs, machines, ingest orders and
/// bidslake versions. Hence SHA-256, which is fixed by specification, rather than DuckDB's
/// `hash()` (an implementation detail with no cross-version guarantee) or Rust's `DefaultHasher`
/// (explicitly not stable across releases). An id that shifted would make every re-index insert
/// duplicates instead of matching.
///
/// `\x1f` (ASCII unit separator) delimits the parts because it cannot occur in a path or URI, so
/// no combination of the three can be confused for another.
///
/// `UUID` and not `HUGEINT`, though both are 128 bits, because the two cross the Arrow bridge
/// differently and only one of them survives it. DuckDB hands `HUGEINT` to Python as
/// `Decimal128(38, 0)`, whose maximum is `10^38 - 1` against `HUGEINT`'s `2^127 - 1` — a range
/// two ids in five fall outside of, which is what sent the key to `UBIGINT` before. `UUID`
/// exports as Arrow `Utf8` and arrives as a `str`, while remaining `PhysicalType::INT128`
/// inside the engine, so it keeps the integer join width, hashing and compression an id column
/// wants. ADR 0006 works that through.
///
/// [`uuid::Builder::from_custom_bytes`] is RFC 9562 version 8 — the version reserved for
/// vendor-specific ids — so it stamps the 6 version and variant bits and leaves the other 122
/// alone. Those 6 bits are the whole cost of the id being a *well-formed* UUID rather than a
/// raw digest prefix: `uuid.UUID(...).version` then reads `8` instead of whichever nibble the
/// hash happened to land on, which for a truncated SHA-256 is arbitrary and sometimes a
/// confidently wrong `4` or `6`. 122 bits leaves the birthday bound at `n² / 2^123`
/// — about `9 × 10⁻²²` at `10⁸` files.
pub fn file_id(dataset_id: &str, root_uri: &str, file_path: &str) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(dataset_id.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(root_uri.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(file_path.as_bytes());
    let digest = hasher.finalize();
    let bytes: [u8; 16] = digest[..16].try_into().expect("sha256 yields 32 bytes");
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// Whether a walked file is a primary data file — an image, a recording, a surface.
///
/// `datatype` is the file's datatype however it was arrived at — the immediate parent directory
/// for a BIDS-named file, or the projection for a term-mapped one. Taking it as an argument is
/// what lets one function serve both paths: a FreeSurfer `mri/wmparc.mgz` sits under no datatype
/// directory, but its term map states `datatype: anat`, and it is a data file either way.
///
/// The companion test comes first: a [`COMPANION_EXTENSIONS`] file describes the data file it
/// sits beside, so a `.json` beside a `.nii.gz` is a sidecar rather than a second data file,
/// whatever directory it is in.
///
/// Note: for multi-file recordings (e.g. BrainVision `.vhdr`+`.vmrk`+`.eeg`) each component is a
/// separate data file and gets its own row; filter by extension for the primary header.
fn is_primary_data(extension: &str, datatype: Option<&str>) -> bool {
    !COMPANION_EXTENSIONS.contains(&extension) && datatype.is_some()
}

/// Compile `.bidsignore` file content into a [`Gitignore`] matcher.
///
/// Patterns are relative to the dataset root; `walk()` yields root-relative paths,
/// so an empty builder root keeps both sides in the same frame. Comments and blank
/// lines are skipped; an individually malformed pattern is warned about and
/// skipped rather than failing the whole load.
///
/// Public so the tabular-coverage test can reproduce exactly which files ingest
/// would ignore.
pub fn build_bidsignore(content: &str) -> Result<Gitignore> {
    let mut builder = GitignoreBuilder::new("");
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Err(e) = builder.add_line(None, trimmed) {
            eprintln!("Warning: invalid .bidsignore pattern '{}': {}", trimmed, e);
        }
    }
    Ok(builder.build()?)
}

#[cfg(test)]
mod tests {
    use super::{
        Above, BidsParser, Collected, RegistryEntry, build_bidsignore, file_id, is_primary_data,
    };
    use crate::schema::Schema;
    use proptest::prelude::*;
    use rstest::rstest;
    use std::path::Path;
    use uuid::Uuid;

    /// `read_opts` for the single-file builder, which writes them into its statement as given:
    /// the recording read's, less the `columns` its caller derives from the file. The tests that
    /// pass them look at the select around them.
    const RECORDING_READ_OPTS: &str = concat!(
        "header=false, auto_detect=false, ",
        non_poisoning_read_flags!()
    );

    #[test]
    fn normalize_path_skips_cross_dataset_bids_uri() {
        // A named BIDS URI points into ANOTHER dataset — skip, don't fabricate a path.
        // (The old code produced `sub-02/bids:deriv:sub-01/x.nii.gz`.)
        assert_eq!(
            BidsParser::normalize_path("bids:deriv:sub-01/x.nii.gz", "sub-02/fmap/y.json"),
            None
        );
        // Malformed (`bids:` with no second colon) is also skipped.
        assert_eq!(
            BidsParser::normalize_path("bids:sub-01", "sub-02/fmap/y.json"),
            None
        );
    }

    #[test]
    fn normalize_path_resolves_this_dataset_and_relative_forms() {
        // `bids::<path>` — this dataset.
        assert_eq!(
            BidsParser::normalize_path("bids::sub-01/func/x.nii.gz", "sub-01/fmap/y.json"),
            Some("sub-01/func/x.nii.gz".to_string())
        );
        // Already dataset-relative.
        assert_eq!(
            BidsParser::normalize_path("sub-01/func/x.nii.gz", "sub-01/fmap/y.json"),
            Some("sub-01/func/x.nii.gz".to_string())
        );
        // Subject-relative (legacy): prepend the source file's `sub-XX/`.
        assert_eq!(
            BidsParser::normalize_path("ses-1/func/x.nii.gz", "sub-03/fmap/y.json"),
            Some("sub-03/ses-1/func/x.nii.gz".to_string())
        );
    }

    #[test]
    fn a_part_goes_through_no_reports_of_earlier_ones() {
        let schema = Schema::load(None).unwrap();
        let files = [
            "README",
            "sub-01_task-rest_bold.html",
            "task-rest_events.tsv",
        ];
        let indexed = Collected {
            registry_extra: files
                .map(|path| RegistryEntry {
                    file_path: path.to_string(),
                    projected: None,
                })
                .into(),
            ..Collected::default()
        };
        let mut above = Above::default();

        let next = Path::new("sub-01/func/sub-01_task-rest_bold.nii.gz");
        above.enter(next, indexed, schema.associations());

        assert_eq!(above.registered, ["task-rest_events.tsv"]);
    }

    fn ignored(content: &str, path: &str) -> bool {
        build_bidsignore(content)
            .unwrap()
            .matched_path_or_any_parents(Path::new(path), false)
            .is_ignore()
    }

    /// A directory pattern must exclude everything beneath it — the case the old
    /// bare-GlobSet handling silently got wrong.
    #[test]
    fn directory_pattern_excludes_contents() {
        assert!(ignored("logs/\n", "logs/run-01.log"));
        assert!(ignored("logs/\n", "sub-01/logs/x.txt"));
        assert!(ignored("figures/\n", "derivatives/figures/a.svg"));
        assert!(!ignored("logs/\n", "sub-01/func/sub-01_bold.nii.gz"));
    }

    /// `*` glob still works, and matches across directories for a bare pattern.
    #[test]
    fn glob_patterns_match() {
        assert!(ignored(
            "*_mixing.tsv\n",
            "sub-16/func/sub-16_desc-x_mixing.tsv"
        ));
        assert!(ignored("*.html\n", "sub-01/report.html"));
        assert!(!ignored("*_mixing.tsv\n", "sub-16/func/sub-16_bold.nii.gz"));
    }

    /// A leading slash anchors a pattern to the dataset root.
    #[test]
    fn anchored_pattern_matches_only_at_root() {
        assert!(ignored("/derivatives\n", "derivatives/sub-01/x.nii.gz"));
        // Anchored at root, so a nested `derivatives` is NOT matched.
        assert!(!ignored("/derivatives\n", "sub-01/derivatives/x.nii.gz"));
    }

    /// Negation re-includes a file excluded by an earlier pattern.
    #[test]
    fn negation_reincludes() {
        let content = "*.tsv\n!keep.tsv\n";
        assert!(ignored(content, "sub-01/drop.tsv"));
        assert!(!ignored(content, "sub-01/keep.tsv"));
    }

    /// Every writer must record file line order in `row_idx` when order matters — the gap
    /// positional `*timeseries.tsv` and recordings would otherwise hit (see
    /// bids-standard/bids-2-devel#98) — but the batched writers must not buy it by reading
    /// their files one at a time. They read in parallel into a `MATERIALIZED` CTE and number
    /// each file's rows from there (psadil/bidslake#39). The single-file recording writer
    /// keeps its sequential read: one file has nothing to overlap.
    #[test]
    fn order_sensitive_per_row_reads_keep_line_order() {
        use super::{
            ORDERED_ROW_IDX, PendingMatrix, build_tabular_batch_select, build_tabular_insert_sql,
            matrix_batch_sql, matrix_read_csv, matrix_read_from,
        };
        use crate::schema::dynamic::sql_lit;
        use crate::schema::tabular::{ColumnSpec, RowIdentity, TableSpec};

        let spec = |table: &str, identity| TableSpec {
            table: table.to_string(),
            columns: Vec::new(),
            identity,
            file_based: true,
            rule_ids: Vec::new(),
        };

        // An ordered batch: a scan of several files at once into a materialized CTE, each file's
        // rows numbered by the global row number taken over that CTE. Not the global number
        // rebased to each file's first, which needs the files contiguous.
        let assert_ordered = |sql: &str| {
            assert!(sql.contains("WITH __read AS MATERIALIZED"), "{sql}");
            assert!(
                sql.contains("row_number() OVER () AS __grn FROM __read"),
                "{sql}"
            );
            assert!(sql.contains(ORDERED_ROW_IDX), "{sql}");
        };

        // The single-file (headerless recording) writer, which keeps its sequential read.
        let single = |spec: &TableSpec, preserve| {
            build_tabular_insert_sql(
                spec,
                "'/t/f.tsv'",
                file_id("ds", "file:///r", "x.tsv"),
                &[],
                RECORDING_READ_OPTS,
                preserve,
                true,
            )
            .0
        };
        let ordered = single(&spec("physio", RowIdentity::PerRow), true);
        assert!(ordered.contains("parallel=false"), "{ordered}");
        assert!(ordered.contains("AS row_idx"), "{ordered}");
        let unordered = single(&spec("physio", RowIdentity::PerRow), false);
        assert!(!unordered.contains("parallel=false"), "{unordered}");

        // The batched writer, which is what every header-bearing file goes through — including
        // the keyed tables, whose identities used to have their own arms in the single-file
        // builder.
        let batched = |spec: &TableSpec, preserve| {
            build_tabular_batch_select(
                spec,
                "ds",
                "file:///r",
                &[("/t/f.tsv", "sub-01/func/f.tsv", "")],
                &[],
                preserve,
                true,
            )
            .0
        };
        let ordered = batched(&spec("fmriprep_confounds", RowIdentity::PerRow), true);
        assert_ordered(&ordered);

        // Order-insensitive per-row (e.g. events) → streamed from `read_csv`, unnumbered.
        let unordered = batched(&spec("events", RowIdentity::PerRow), false);
        assert!(!unordered.contains("MATERIALIZED"), "{unordered}");
        assert!(!unordered.contains("row_idx"), "{unordered}");

        // Keyed tables carry no row_idx → never numbered, even with preserve_order.
        let entity = RowIdentity::PerEntity {
            key: Vec::new(),
            per_subject: false,
        };
        let pk = batched(&spec("participants", entity), true);
        assert!(!pk.contains("MATERIALIZED"), "{pk}");
        assert!(!pk.contains("row_idx"), "{pk}");

        // The batched matrix writer: the same construction, over whole lines.
        let mut motion = spec("feat_motion", RowIdentity::PerRow);
        motion.columns = vec![ColumnSpec {
            key: "rot_x".to_string(),
            name: "rot_x".to_string(),
            sql_type: "DOUBLE".to_string(),
            id_prefix: None,
        }];
        let par = "run-1.feat/mc/prefiltered_func_data_mcf.par";
        let pending = PendingMatrix {
            table: "feat_motion".to_string(),
            rel_path: par.to_string(),
            source: format!("/t/{par}"),
            file_key: file_id("ds", "file:///r", par),
            concepts: Vec::new(),
        };
        let matrix = |preserve| {
            let read_csv = matrix_read_csv(&[sql_lit(&pending.source)]);
            let read_from = matrix_read_from(&read_csv, preserve);
            matrix_batch_sql(&motion, &[&pending], &[], preserve, &read_from)
        };
        assert_ordered(&matrix(true));
        let unordered = matrix(false);
        assert!(!unordered.contains("parallel=false"), "{unordered}");
        assert!(!unordered.contains("MATERIALIZED"), "{unordered}");
        assert!(!unordered.contains("row_idx"), "{unordered}");
    }

    /// `read_csv` is told the size of a file in S3, which saves a request. It needs none for a
    /// local one.
    #[test]
    fn read_csv_is_told_what_s3_said_of_a_file() -> anyhow::Result<()> {
        use crate::{
            fs::{FileStat, LocalFileSystem},
            s3,
            schema::Schema,
        };
        use std::{collections::HashMap, path::PathBuf};

        let stat = FileStat {
            size_bytes: 12,
            mtime_ns: 1_700_000_000_000_000_000,
        };
        let s3 = s3::S3Httpfs {
            root: "s3://b/ds/".to_string(),
            region: "us-east-1".to_string(),
            signing: s3::SigningMode::Anonymous,
        };
        let csv_file = |s3_httpfs, rel_path| -> anyhow::Result<String> {
            let fs = Box::new(LocalFileSystem::new(PathBuf::from("/ds")));
            let mut parser = BidsParser::new(fs, None, Schema::load(None)?, s3_httpfs, true, true);
            parser.part.file_stats = HashMap::from([("a.par".to_string(), stat)]);
            Ok(parser.csv_file(rel_path, "s3://b/ds/a.par"))
        };
        assert_eq!(
            csv_file(Some(s3.clone()), "a.par")?,
            s3::with_stat("s3://b/ds/a.par", stat)
        );
        let name_only = "{'filename': 's3://b/ds/a.par'}";
        assert_eq!(csv_file(Some(s3), "gone.par")?, name_only);
        assert_eq!(csv_file(None, "a.par")?, name_only);
        Ok(())
    }

    /// The `matrix` preflight reads to the last file of a full window. An unreadable file there
    /// is the case a check that stops at the first row missed on every run measured, at up to 64
    /// threads (see `BidsParser::preflight_whole_read`). The batched insert would then fail on it
    /// and abort the whole ingest. Checked on the probe alone, because ingesting a full window
    /// that falls back to per-file writes is too slow for a test.
    #[cfg(unix)]
    #[test]
    fn the_matrix_preflight_reaches_the_last_file_of_a_window() -> anyhow::Result<()> {
        use super::{BATCH_WINDOW_FILES, PendingMatrix, matrix_read_csv};
        use crate::{fs::LocalFileSystem, schema::Schema, schema::dynamic::sql_file};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let window = (0..BATCH_WINDOW_FILES)
            .map(|i| {
                let rel_path = format!("p{i:03}.par");
                let source = dir.path().join(&rel_path);
                std::fs::write(&source, "0  0  0  0  0  0  \n1  1  1  1  1  1  \n")?;
                Ok(PendingMatrix {
                    table: "feat_motion".to_string(),
                    source: source.to_string_lossy().into_owned(),
                    file_key: file_id("ds", "file:///r", &rel_path),
                    rel_path,
                    concepts: Vec::new(),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let last = Path::new(&window[BATCH_WINDOW_FILES - 1].source);
        std::fs::set_permissions(last, std::fs::Permissions::from_mode(0o000))?;
        if std::fs::File::open(last).is_ok() {
            // Permissions do not bind this user (root), so the file is not unreadable after all.
            return Ok(());
        }
        let parser = BidsParser::new(
            Box::new(LocalFileSystem::new(dir.path().to_path_buf())),
            None,
            Schema::load(None)?,
            None,
            true,
            true,
        );
        let files: Vec<String> = window.iter().map(|m| sql_file(&m.source)).collect();

        let err = parser
            .preflight_whole_read(&matrix_read_csv(&files))
            .expect_err("the window's last file is unreadable");

        let name = format!("p{:03}.par", BATCH_WINDOW_FILES - 1);
        assert!(err.to_string().contains(&name), "{err}");
        Ok(())
    }

    /// A malformed id has to fail the run (docs/adr/0006), which a `TRY_CAST` would prevent.
    #[test]
    fn file_id_is_never_try_cast() {
        assert_eq!(super::typed_cell("raw.file_id", "UUID"), "raw.file_id");
    }

    /// `store_undeclared` gates the `other_data` projection in *both* builders. The
    /// declared columns must survive either way — this is a column policy, not a
    /// read/skip policy: the file is still parsed, just not hoarded.
    #[test]
    fn store_undeclared_gates_other_data_in_both_builders() {
        use super::{build_tabular_batch_select, build_tabular_insert_sql};
        use crate::schema::tabular::{ColumnSpec, RowIdentity, TableSpec};

        let spec = TableSpec {
            table: "confounds".to_string(),
            columns: vec![ColumnSpec {
                key: "trans_x__confounds".to_string(),
                name: "trans_x".to_string(),
                sql_type: "DOUBLE".to_string(),
                id_prefix: None,
            }],
            identity: RowIdentity::PerRow,
            file_based: true,
            rule_ids: Vec::new(),
        };
        let header: Vec<String> = ["trans_x", "a_comp_cor_00"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        for store in [true, false] {
            let (single, dropped_single) = build_tabular_insert_sql(
                &spec,
                "'/t/f.tsv'",
                file_id("ds", "file:///r", "x.tsv"),
                &header,
                RECORDING_READ_OPTS,
                true,
                store,
            );
            let (batched, dropped_batched) = build_tabular_batch_select(
                &spec,
                "ds",
                "file:///r",
                &[("/t/f.tsv", "sub-01/func/f.tsv", "")],
                &header,
                true,
                store,
            );
            // The undeclared names are reported either way — that is what the caller
            // records in `tabular_undeclared_columns` when it is not storing them.
            for names in [&dropped_single, &dropped_batched] {
                assert_eq!(names, &["a_comp_cor_00".to_string()]);
            }
            for (which, sql) in [("single-file", &single), ("batched", &batched)] {
                assert_eq!(
                    sql.contains("other_data"),
                    store,
                    "{which} builder with store_undeclared={store}: {sql}"
                );
                // Checked against the projection rather than the whole statement: the
                // batched builder now declares the file's full schema to `read_csv`
                // (which is what lets it skip the sniffer), so an undeclared column is
                // *named* either way. What the policy governs is whether its value is
                // carried into `other_data`.
                assert_eq!(
                    sql.contains("json_object("),
                    store,
                    "{which}: the undeclared column is only projected when stored"
                );
                if store {
                    let payload = &sql[sql.find("json_object(").unwrap()..];
                    assert!(
                        payload.contains("a_comp_cor_00"),
                        "{which}: a stored undeclared column belongs in the overflow"
                    );
                }
                assert!(
                    sql.contains("trans_x"),
                    "{which}: declared columns are unaffected by the policy"
                );
            }
        }
    }

    fn header(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    /// A column keeps its own name unless DuckDB would refuse it as a `columns={…}` key: an
    /// empty name, or one an earlier column already holds in some case.
    #[rstest]
    #[case::plain(&["onset", "duration"], &["onset", "duration"])]
    #[case::case_repeat(&["onset", "feedback", "Feedback"], &["onset", "feedback", "Feedback__2"])]
    #[case::exact_repeat(&["foo", "foo"], &["foo", "foo__1"])]
    #[case::empty(&["onset", "", ""], &["onset", "__1", "__2"])]
    // An alias never takes a name a later column holds in any case.
    #[case::alias_avoids_the_header(&["a", "A", "a__1"], &["a", "A__1_", "a__1"])]
    // DuckDB folds ASCII only, so `É` and `é` are two names to it as well.
    #[case::non_ascii(&["É", "é"], &["É", "é"])]
    fn read_columns_aliases_only_what_duckdb_refuses(
        #[case] names: &[&str],
        #[case] aliases: &[&str],
    ) {
        let names = header(names);
        let cols = super::ReadColumns::new(&names);
        assert_eq!(cols.aliases, aliases);
        let folded: std::collections::HashSet<String> = cols
            .aliases
            .iter()
            .map(|a| a.to_ascii_lowercase())
            .collect();
        assert_eq!(
            folded.len(),
            names.len(),
            "aliases unique as DuckDB compares them"
        );
    }

    /// The names a header stores: each distinct non-empty spelling once, at its first column.
    /// Only an exact repeat is dropped, and it is reported.
    #[test]
    fn read_columns_stores_every_spelling_once() {
        let names = header(&["onset", "feedback", "", "Feedback", "feedback"]);
        let cols = super::ReadColumns::new(&names);

        let stored: Vec<(&str, &str)> = cols.stored().collect();
        assert_eq!(
            stored,
            vec![
                ("onset", "onset"),
                ("feedback", "feedback"),
                ("Feedback", "Feedback__3")
            ]
        );
        assert_eq!(
            cols.alias_of("feedback"),
            Some("feedback"),
            "its first column"
        );
        assert_eq!(cols.alias_of("Feedback"), Some("Feedback__3"));
        assert_eq!(
            cols.alias_of("FEEDBACK"),
            None,
            "matched exactly, as before"
        );
        assert_eq!(cols.exact_repeats(), vec!["feedback"]);
    }

    /// A header's column names are its batch key (`BidsParser::flush_tabular`), so a header
    /// parses to the same names whether or not it starts with a BOM: one declared `read_csv` reads
    /// such files alike.
    #[rstest]
    #[case::plain("onset\tnote", &["onset", "note"])]
    #[case::bom("\u{feff}onset\tnote", &["onset", "note"])]
    #[case::trailing_tab("onset\t", &["onset", ""])]
    fn a_header_names_its_columns(#[case] line: &str, #[case] names: &[&str]) {
        assert_eq!(super::tsv_header_from_line(line), Some(header(names)));
    }

    // `is_datafile_agrees_with_find_datatype` lived here, pinning this crate's own copy of the
    // datatype-directory rule against bids-schema's. There is one implementation now
    // (`bids_core::datatype`), and its cases went with it.

    // `kind_of_agrees_with_is_datafile` lived here too, walking the corpus to compare the
    // then-`kind_of` classifier against the `is_datafile` it replaced. The only detectable
    // divergence was between two hand-copied companion-extension lists — which is why today's
    // `is_primary_data` reads [`COMPANION_EXTENSIONS`], the one spelling of that list, shared
    // with the integration tests' SQL predicates. The rstest below is the comparison, written
    // out. (`kind_of` and the six-value `file_registry.kind` column it fed were removed; the
    // primary-data bit is the part of that classification the walk still needs.)

    /// `file_id` is a *stored* primary key that every satellite foreign-keys to, so it must
    /// be reproducible from the three identity columns and nothing else. Pin the exact value:
    /// a change to the hash, the separator, or the byte order would make every re-index
    /// insert duplicates rather than match, and no other test would notice.
    #[test]
    fn file_id_is_stable_and_separator_safe() {
        use super::file_id;
        // Cross-checked against an independent implementation:
        //   b = bytearray(sha256(b"ds001\x1ffile:///data/ds001\x1fsub-01/anat/sub-01_T1w.nii.gz")
        //                 .digest()[:16])
        //   b[6] = (b[6] & 0x0F) | 0x80   # RFC 9562 version 8
        //   b[8] = (b[8] & 0x3F) | 0x80   # RFC 9562 variant
        //   uuid.UUID(bytes=bytes(b))
        let id = file_id(
            "ds001",
            "file:///data/ds001",
            "sub-01/anat/sub-01_T1w.nii.gz",
        );
        assert_eq!(id.to_string(), "38e45ea0-e42a-80bd-a500-eb3dbf6342a7");

        // A well-formed RFC 9562 v8, not a bare digest prefix. Python's `uuid.UUID` reads
        // these nibbles and will report *some* version for any 16 bytes; stamping them is
        // what makes the answer 8 rather than whichever the hash happened to produce.
        assert_eq!(id.get_version_num(), 8);
        assert_eq!(id.get_variant(), uuid::Variant::RFC4122);

        // Same three parts, same id — whatever else is in the catalog.
        assert_eq!(
            file_id("ds", "file:///r", "a/b.nii.gz"),
            file_id("ds", "file:///r", "a/b.nii.gz")
        );

        // The unit separator is what stops the parts running together: without it,
        // ("ab", "c", …) and ("a", "bc", …) would hash identically.
        assert_ne!(file_id("ab", "c", "p"), file_id("a", "bc", "p"));
        assert_ne!(file_id("a", "bc", "p"), file_id("a", "b", "cp"));

        // Each part is load-bearing — a dataset's two roots holding the same relative path
        // is the case the whole registry exists to keep apart.
        assert_ne!(
            file_id("ds", "file:///r1", "desc-aseg_dseg.tsv"),
            file_id("ds", "file:///r2", "desc-aseg_dseg.tsv")
        );
    }

    proptest! {
        /// No two distinct identity triples in a catalog-sized corpus share an id.
        ///
        /// `file_id` is a primary key. A first index would fail on a collision, and a re-index
        /// would merge the two files into one row without a word. This test is what would fail
        /// first if the hash, the truncation to 128 bits, the version/variant stamp, or the
        /// `\x1f` join ever changed.
        ///
        /// The alphabets include `/`, `:`, `.`, `_` and `-` because the claim being tested is
        /// that the unit separator "cannot occur in a path or URI" — an alphabet of bare
        /// letters would never put that to the question. A `BTreeSet` supplies the distinctness
        /// by construction, so no case is spent rejecting a duplicate.
        ///
        /// This does not disprove the birthday bound in the doc above; 200 triples is far below
        /// where 122 bits gets interesting. It asserts the function is injective on the shapes a
        /// real catalog holds, which is the property the primary key actually rests on.
        #[test]
        fn no_two_identity_triples_in_a_corpus_share_an_id(
            triples in prop::collection::btree_set(
                ("[a-z0-9-]{1,6}", "(file|s3)://[a-z0-9/._-]{1,10}", "[a-z0-9/._-]{1,14}"),
                1..200,
            )
        ) {
            let ids: std::collections::BTreeSet<Uuid> = triples
                .iter()
                .map(|(dataset, root, path)| file_id(dataset, root, path))
                .collect();

            prop_assert_eq!(ids.len(), triples.len());
        }
    }

    /// The case a datatype-directory rule cannot express, and the reason `is_primary_data`
    /// takes `datatype` as an argument rather than deriving it: a FreeSurfer tree has no
    /// datatype *directories*, so a term-mapped path is a data file only by virtue of what
    /// the projection says it is.
    #[test]
    fn a_projected_datatype_makes_a_data_file() {
        // What `data/term-maps/freesurfer.json` projects for `sub-01/mri/wmparc.mgz`.
        assert!(is_primary_data(".mgz", Some("anat")));
        // Without the projection the same path is not a data file — `mri` is not a BIDS
        // datatype directory.
        assert!(!is_primary_data(".mgz", None));
    }

    /// The companion rule, written out: a companion extension is never a data file even
    /// beside a datatype, and a datatype makes a data file of anything else — including a
    /// dot-less adapter file (FEAT's `melodic_mix`), whose extension reaches the test as `""`.
    #[rstest]
    #[case::image(".nii.gz", Some("anat"), true)]
    #[case::recording_header(".vhdr", Some("eeg"), true)]
    #[case::extensionless_adapter_data("", Some("anat"), true)]
    // A companion wins over the datatype it sits beside.
    #[case::sidecar_beside_an_image(".json", Some("anat"), false)]
    #[case::events(".tsv", Some("func"), false)]
    #[case::physio(".tsv.gz", Some("func"), false)]
    #[case::bval(".bval", Some("dwi"), false)]
    #[case::bvec(".bvec", Some("dwi"), false)]
    // No datatype, no data file: root-level tabular/JSON files and documentation.
    #[case::participants(".tsv", None, false)]
    #[case::dataset_description(".json", None, false)]
    #[case::readme("", None, false)]
    fn is_primary_data_encodes_the_companion_rule(
        #[case] ext: &str,
        #[case] datatype: Option<&str>,
        #[case] want: bool,
    ) {
        assert_eq!(
            is_primary_data(ext, datatype),
            want,
            "on {ext:?}/{datatype:?}"
        );
    }
}
