//! The ingestion pipeline: BIDS dataset → DuckDB rows.
//!
//! [`BidsParser::parse`] runs the whole ingest against a [`BidsFileSystem`]
//! (local or S3), driven by a [`Schema`]. The steps:
//!
//! 1. **Walk & categorize.** List every file and bucket it: `dataset_description.json`,
//!    `participants.tsv`, `sessions.tsv`, and everything else.
//! 2. **Resolve the dataset id** from the root `dataset_description.json` (nested
//!    ones under `derivatives/` are sorted shallowest-first so the root wins).
//! 3. **Process in passes** — dataset_description, then participants, then
//!    sessions, then all other files — via `process_file`. Filename
//!    entities are parsed here (`sub-01` → `sub`), participants/sessions are
//!    implicitly created (deduped in-memory via `seen_participants`/
//!    `seen_sessions`), and TSV/JSON/bval-bvec files are dispatched to handlers.
//! 4. **Flush deferred work**: file associations (`IntendedFor` plus the schema's
//!    structural ones), parsed `.bval`/`.bvec` values, and the `scans` table (a row per
//!    data file a `*_scans.tsv` describes).
//! 5. **Apply BIDS inheritance** to build `sidecars`: for each imaging file, the
//!    applicable dataset-/subject-level JSON sidecars are merged (more-specific wins).
//!    Candidates are found through a `SidecarIndex` keyed by
//!    `(dataset_id, suffix, directory)`, so a file consults only the sidecars on its own
//!    ancestor path rather than every sidecar the dataset holds.
//!
//! A file that a term map names, because its layout is not BIDS, takes the same steps with the
//! concepts that the map projected onto it in place of the ones BIDS would read from its name. Two
//! of them pair files by name, and do that differently for these: each image has the metadata of
//! the `.json` with its own name and no other, and a file that describes images is linked to the
//! ones in its folder, or above it, that have its labels.
//!
//! Two things about how rows reach the database. Tabular files are deferred and ingested in
//! header-grouped batches — one `read_csv` over many files — while `scans` and `sidecars` go
//! through the DuckDB `Appender` (see [`BidsDb::append_rows`]). And the entire parse runs
//! inside a single transaction (opened by the caller in `main`), so it commits atomically.

use crate::db::{BidsDb, BvalFile, BvecFile, FileAssociation, RemovedRows, TabularStatus, Upsert};
use crate::fs::BidsFileSystem;
use crate::links;
use crate::readers::{
    self, CSV_READER, ContentReader, DIFFUSION_READER, DeclaredTable, MATRIX_READER, SourceFile,
};
use crate::s3::S3Httpfs;
use crate::schema::dynamic::{quote_ident, sql_lit, sql_uuid_lit};
use crate::schema::ingestion::{Disposition, Undeclared};
use crate::schema::recording::ColumnNames;
use crate::schema::tabular::{ColumnSpec, FileContext, RowIdentity, TableSpec};
use crate::schema::{DESCRIPTIONS_TABLE, Schema, Tenure};
use crate::timing::{self, Counter, Phase};
use anyhow::{Context, Result};
use bids_core::entities::read_entities;
use bids_core::filetree::FileTree;
use bids_schema::term_map::{FileFacts, TermMap, filename_extension};
use duckdb::Connection;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use uuid::Uuid;

/// The `read_csv` options every TSV read shares: the tab, BIDS's `n/a`, and the relaxations that
/// make a read non-poisoning. Both TSV reads use them: the batched read of every header-bearing
/// file ([`build_tabular_batch_select`]) and the headerless recording read
/// ([`BidsParser::ingest_recording`]). Each also states `auto_detect=false` and declares every
/// column, as `VARCHAR`, so no TSV is read in a dialect DuckDB's sniffer guessed. A macro (not a
/// `const`) so the literal can be spliced into a `format!`.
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
/// This is a deliberate division of labour. Because these never error, bidslake ingests every
/// good row and **relies on `bids-validator-rs` — not itself — to be the authority on tabular
/// malformation**: a genuinely malformed row is padded/dropped rather than refusing the dataset.
/// It's a catalog, not a validator. A file's rows in its data table reflect exactly what landed,
/// so a file that lost rows is still observable; DuckDB's reject-table can surface the specifics
/// if a hard accounting is ever needed. Not erroring is also what lets the batched flush skip its
/// validator dry-run, so each file is read once rather than twice.
macro_rules! non_poisoning_read_flags {
    () => {
        "delim='\\t', nullstr='n/a', strict_mode=false, null_padding=true, ignore_errors=true"
    };
}

/// The same relaxations again, for the whole-line read the `matrix` engine does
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
         nullstr='n/a', strict_mode=false, null_padding=true, ignore_errors=true"
    };
}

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
/// the in-memory accumulators the walk fills.
///
/// One parser, one root, one use. [`Self::parse`] leaves every accumulator populated, so
/// calling it twice would re-write what the first call collected; a dataset that spans several
/// ingest roots (ADR 0005) is several runs against the same database, each with its own parser
/// and its own `root_uri`.
///
/// Most of the fields are deferred work rather than settings. Associations, gradient payloads,
/// sidecars, headerless recordings and routed tabular files are all held until the walk is
/// finished, because each needs something only a finished walk knows: which paths the dataset
/// actually ships, what every sidecar said, which files share a header and can be read in one
/// `read_csv`. The consequence is that peak memory scales with the dataset rather than with a
/// bounded window — the prefetched file bodies are the bulk of it, and are dropped the moment
/// the serial passes end.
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
    pending_associations: Vec<PendingAssociation>,
    /// Parsed gradient files, keyed by the gradient file's **own** dataset-relative path.
    pending_gradients: Vec<(String, String, PendingGradient)>,
    schema: Schema,
    imaging_files: Vec<ImagingFile>,
    /// Every walked file that is **not** a primary data file, for the file registry
    /// (docs/adr/0006): sidecars, tabular files, gradients, READMEs — everything an `ignore`
    /// rule did not claim.
    ///
    /// Separate from `imaging_files` rather than one mixed list because
    /// `promote_orphan_sidecars` builds its `by_dir` index with positions aligned to
    /// `imaging_files`; a mixed list would put sidecars and READMEs into the orphan check.
    /// The two are merged at the flush, where a path in both (a promoted metadata-only
    /// record) resolves to its data-file row.
    registry_extra: Vec<RegistryEntry>,
    /// Size and mtime per dataset-relative path, from one `stat_many` after the walk.
    ///
    /// Empty when the run was given `--no-stat`, and missing an entry for a file the
    /// backend could not stat. Both cases leave the registry columns NULL, which is what
    /// `verify` reads as "presence is all this catalog can tell you".
    file_stats: HashMap<String, crate::fs::FileStat>,
    /// Whether to run that pass at all (`--no-stat` turns it off).
    stat_files: bool,
    /// The tenure this run asserts for its root (docs/adr/0007). Defaults to
    /// [`Tenure::Attached`]; `--managed` is what raises it.
    tenure: Tenure,
    /// Statuses decided during the **walk**, keyed by dataset-relative path.
    ///
    /// The registry is written after the walk, so a `record_file_status` UPDATE issued while
    /// walking would match no row and be silently lost. These are folded into the rows
    /// instead; statuses decided later (a batch insert's `ingested`/`failed`) do use the
    /// UPDATE, by which time the row exists.
    walk_status: HashMap<String, TabularStatus>,
    /// Whether a `dataset_description.json` was found and inserted. When it wasn't — the
    /// normal case for a dataset ingested through a layout adapter, which by definition
    /// has none — a minimal row is synthesized at the end of the walk so the dataset still
    /// records its `root_uri`.
    has_dataset_description: bool,
    sidecars: Vec<SidecarInfo>,
    /// What each `.json` that a term map claimed says, by its path without the extension. Kept
    /// apart from `sidecars`, because it is the metadata of one image and nothing inherits it (see
    /// [`own_metadata`]).
    projected_sidecars: HashMap<String, serde_json::Map<String, Value>>,
    /// Term-mapped files whose rows describe images, which are looked for once the walk has seen
    /// them all (see [`Self::resolve_projected_associations`]).
    companions: Vec<Companion>,
    /// `dataset_description.json`'s `DatasetType` (`raw`/`derivative`), needed to
    /// evaluate the `derivatives.*` tabular selectors (e.g. `dseg` lookups).
    dataset_type: Option<String>,
    /// The BIDS datatype directory names, cached from the schema for classifying
    /// each file's datatype from its path.
    datatypes: HashSet<String>,
    /// Every datatype directory in the dataset, as `(dir_path, datatype)` — e.g.
    /// (`sub-01/ses-meg/meg`, `meg`). Used to infer the datatype of a tabular file
    /// that sits *above* a datatype directory (a session- or subject-level
    /// `channels.tsv` that applies to the `meg/` runs below it) so it can still be
    /// routed.
    datatype_dirs: HashSet<(String, String)>,
    /// Headerless recordings, ingested in the flush once all sidecars are known.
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
    /// The `TableSpec` each deferred matrix file routed to, one per table rather than one per
    /// file — they are identical for every file sharing a table.
    matrix_specs: HashMap<String, TableSpec>,
    /// Stub `participants` rows for subjects seen only as a path component, deferred so the
    /// whole set is one statement. See [`BidsParser::flush_implicit_entities`].
    pending_participants: Vec<Value>,
    /// Stub `sessions` rows, deferred for the same reason.
    pending_sessions: Vec<Value>,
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
    /// Prefetched file bodies read in Rust (rel path → content): JSON sidecars,
    /// `.bval`/`.bvec`, and adapter `read`-disposition files. Filled concurrently
    /// before the serial passes so each read isn't a separate round-trip on a
    /// network filesystem. (TSV bodies are read by DuckDB, not here — only their
    /// headers are prefetched, into `tabular_header`.)
    content_cache: HashMap<String, String>,
    /// Prefetched TSV headers (rel path → the header's column names), same rationale.
    tabular_header: HashMap<String, Option<Vec<String>>>,
    /// The other files that an adapter's reader wants with the one it reads, by the latter's path:
    /// those of its [`siblings`](ContentReader::siblings) that the walk found. Their bodies are
    /// prefetched like any other.
    siblings: HashMap<String, Vec<String>>,
    /// Term maps (FreeSurfer, …) that recognize standardized non-BIDS files. Empty for an
    /// ordinary BIDS ingest, so `process_file` pays only one `is_empty()` check per file.
    term_maps: Vec<TermMap>,
    /// For each of `term_maps`, the `desc` labels of the files that it named and that are in the
    /// catalog. See [`Self::explained_labels`].
    desc_labels: Vec<BTreeSet<String>>,
    /// Content readers keyed by name (`fs_stats`, …); parse a recognized file's body into
    /// rows. Selected by the ingestion schema's `reader`.
    readers: HashMap<String, Box<dyn ContentReader>>,
    /// The root `dataset_description.json` (captured on its first, shallowest processing),
    /// read at finalize by [`Self::record_links`] for `SourceDatasets`/`DatasetLinks`/`DatasetDOI`.
    /// Nested descriptions under `derivatives/` describe *other* datasets and are ignored.
    root_description_json: Option<Value>,
    /// `--source-dataset` references declared on the CLI; recorded as `declared` links.
    declared_sources: Vec<String>,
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

/// A cross-reference collected during the walk, still in path form.
///
/// Distinct from [`FileAssociation`], the row that reaches the database, because a target is
/// resolved to a `file_id` only at finalize — that is the first point at which the whole set of
/// walked paths is known, and an `IntendedFor` may name a file the dataset does not ship.
struct PendingAssociation {
    source_file: String,
    target_file: String,
    assoc_type: String,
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
    sidecars: &'a [SidecarInfo],
    by_dir: HashMap<(&'a str, &'a str, &'a Path), Vec<usize>>,
}

impl<'a> SidecarIndex<'a> {
    fn new(sidecars: &'a [SidecarInfo]) -> Self {
        let mut by_dir: HashMap<(&'a str, &'a str, &'a Path), Vec<usize>> = HashMap::new();
        for (i, s) in sidecars.iter().enumerate() {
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
            // nearest-wins would silently depend on walk order. Sorting on the path makes the
            // winner a property of the dataset instead, which is also what lets the walk be
            // parallelized without changing which value a merge produces.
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
/// `_channels.tsv`), which is only known once every sidecar has been collected.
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
    /// Ready-to-use `read_csv` source, joined back through the emitted `__src` column.
    source: String,
    /// This file's registry key, carried into the batch's join map.
    file_key: Uuid,
    /// Materialized concept values for this file, in `materialized_concepts` order. A non-BIDS
    /// path encodes nothing in its name, so these come from the projection rather than the path.
    concepts: Vec<Option<String>>,
}

/// How many accumulated adapter-reader rows force an early flush of one table.
///
/// A bound on memory, not on correctness: the rows are only ever appended, so flushing early is
/// equivalent to flushing at the end. Sized so a wide FreeSurfer tree holds tens of MB, not the
/// whole dataset.
const READER_ROW_WINDOW: usize = 20_000;

/// A header-bearing tabular file deferred so it can be ingested in a **batch** with its
/// siblings (Lever 1b). Files of one table whose headers name the same columns go into one
/// `read_csv([f1,…,fN])` INSERT rather than N, which amortizes the fixed per-file `read_csv`
/// setup — open, plan, state-machine build and teardown — over the whole group.
///
/// **Every** routed tabular file is deferred, whatever its [`RowIdentity`]. `sessions` and
/// `scans` need a per-file value the batch cannot derive from the rows themselves, so it
/// travels with the file in [`Self::aux`]; and because batching moves the keyed tables' reads
/// to after the walk has synthesized its stub rows, they insert with `INSERT OR REPLACE` so
/// the file's own row wins (see [`BidsParser::flush_tabular`]).
struct PendingTabular {
    spec: TableSpec,
    /// Dataset-relative path (→ `file_path`).
    rel_path: String,
    /// Ready-to-use `read_csv` source (canonical local path or `s3://` URL), passed to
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
    /// one `read_csv`, and `other_data` stays exact (no `union_by_name` NULL fillers).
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
            pending_associations: Vec::new(),
            pending_gradients: Vec::new(),
            schema,
            imaging_files: Vec::new(),
            registry_extra: Vec::new(),
            file_stats: HashMap::new(),
            walk_status: HashMap::new(),
            has_dataset_description: false,
            sidecars: Vec::new(),
            projected_sidecars: HashMap::new(),
            companions: Vec::new(),
            dataset_type: None,
            datatypes,
            datatype_dirs: HashSet::new(),
            pending_recordings: Vec::new(),
            pending_tabular: Vec::new(),
            pending_reader_rows: HashMap::new(),
            reader_undeclared: BTreeMap::new(),
            pending_matrix: Vec::new(),
            matrix_specs: HashMap::new(),
            pending_participants: Vec::new(),
            pending_sessions: Vec::new(),
            validator: Connection::open_in_memory().expect("open in-memory validator connection"),
            seen_participants: HashSet::new(),
            seen_sessions: HashSet::new(),
            content_cache: HashMap::new(),
            tabular_header: HashMap::new(),
            siblings: HashMap::new(),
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
        }
        Ok(())
    }

    /// Whether DuckDB can read this `read_csv(...)` call — tested on the throwaway
    /// [`Self::validator`] connection so a parse error can't poison the main ingest
    /// transaction. A readable-but-empty file returns `true` (it just yields no
    /// rows); an unreadable one (bad gzip, malformed) returns `false`.
    ///
    /// `LIMIT 1` lets a streaming read stop at its first row, so this vouches for one file's
    /// opening, not for every file in a list: see [`Self::preflight_whole_read`].
    fn read_csv_ok(&self, read_csv_from: &str) -> bool {
        let sql = format!("SELECT 1 FROM {read_csv_from} LIMIT 1");
        self.validator
            .prepare(&sql)
            .is_ok_and(|mut stmt| stmt.query([]).is_ok())
    }

    /// Read every row of this `read_csv(...)` call on the throwaway [`Self::validator`]
    /// connection, and return DuckDB's error if it cannot. This is the `matrix` engine's
    /// preflight, for its batched windows and its per-file fallback alike; the error is what
    /// the fallback's warning reports.
    ///
    /// `count(*)` has to consume every row, so every file in the read is opened and read to its
    /// end. [`Self::read_csv_ok`]'s `LIMIT 1` can stop at the first row, and a multi-file read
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
        if let Some(st) = self.file_stats.get(file_path) {
            row.insert(
                "size_bytes".to_string(),
                Value::Number(st.size_bytes.into()),
            );
            row.insert("mtime_ns".to_string(), Value::Number(st.mtime_ns.into()));
        }
        // A status decided during the walk, before this row existed to UPDATE.
        if let Some(status) = self.walk_status.get(file_path) {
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

    /// Every dataset-relative path the walk registered, for resolving a reference to a
    /// `file_id`. A reference to a path not in here names a file this dataset does not ship.
    fn registered_paths(&self) -> HashSet<&str> {
        self.registry_extra
            .iter()
            .map(|e| e.file_path.as_str())
            .chain(self.imaging_files.iter().map(|f| f.file_path.as_str()))
            .collect()
    }

    /// Every walked file, as registry rows: the non-data files the walk collected, then the
    /// data files.
    ///
    /// A path in both lists is a **promoted** metadata-only record — a sidecar whose data file
    /// the dataset does not ship (MRIQC), which `promote_orphan_sidecars` turns into a data
    /// file after the walk already registered it. The data-file copy wins. Filtered rather
    /// than left to the upsert to resolve, because both rows share a `file_id` and which one
    /// landed last would otherwise depend on ordering.
    fn registry_rows(&self, dataset_id: &str) -> Vec<Value> {
        let data_paths: HashSet<&str> = self
            .imaging_files
            .iter()
            .map(|f| f.file_path.as_str())
            .collect();
        let mut rows = Vec::with_capacity(self.registry_extra.len() + self.imaging_files.len());
        rows.extend(
            self.registry_extra
                .iter()
                .filter(|e| !data_paths.contains(e.file_path.as_str()))
                .map(|e| self.registry_row(dataset_id, &e.file_path, e.projected.as_ref())),
        );
        rows.extend(
            self.imaging_files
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

    /// Run the whole ingest into `db`: walk and route, write the registry and the tables that
    /// point at it, then apply BIDS inheritance.
    ///
    /// `db` must already carry this run's [`Schema`] (via [`BidsDb::create_tables`]), and the
    /// caller owns the transaction — `main` wraps this call in one, which is what makes a
    /// failed run leave no half-written catalog behind. Nothing here commits.
    ///
    /// Per-file trouble is a warning on stderr, never an error: an unparseable
    /// `dataset_description.json`, a TSV that `read_csv` cannot open, a content reader that
    /// fails, a file that disappeared between the walk and the read. Where the catalog can say
    /// so it does — a failed tabular batch, or a `matrix` file DuckDB cannot read, leaves
    /// `status = 'failed'` on those rows — and the run carries on. What *does* return `Err` is
    /// the small set of writes every other table depends on: the file registry, the file
    /// associations, the gradient payloads, plus a dataset id that cannot be resolved
    /// unambiguously (see [`Self::new`]).
    ///
    /// The ordering is load-bearing rather than incidental. The root is registered as soon as
    /// the id is settled, before any per-file pass, so a refused id costs no writes; a re-index
    /// clears what earlier runs wrote for the files it found before it writes a row of its own,
    /// because the clear could not tell the two apart; the registry is written before anything
    /// that foreign-keys into it, which is what lets the batched tabular flush resolve `file_id`s
    /// by joining it; and inheritance runs last, because a merged sidecar row cannot be built
    /// until every sidecar in the dataset has been seen.
    pub async fn parse(&mut self, db: &BidsDb) -> Result<()> {
        // Whether the caller named the dataset. Captured before the walk resolves an
        // inferred one, because `resolve_root` treats the two differently: an asserted id
        // is the user's claim that this root belongs to that dataset, an inferred one is
        // only a `Name` — which pipelines reuse across every study they process.
        let id_was_asserted = self.dataset_id.is_some();

        // Configure httpfs on the read-preflight connection (if this is an S3
        // ingest) before any `read_csv` sniff runs. No-op for local datasets.
        self.configure_s3_httpfs()?;

        // Opt-in phase accounting (`BIDSLAKE_TIMING`); see `crate::timing`.
        let walk_phase = timing::scope(Phase::Walk);

        // Load .bidsignore patterns before parsing (unless `--no-bidsignore`, which
        // leaves `ignore_set` empty so nothing is filtered on the parser side either).
        if self.apply_bidsignore {
            self.load_bidsignore().await?;
        }

        // Collect all file paths first
        let mut dataset_description: Vec<std::path::PathBuf> = Vec::new();
        let mut participants_tsv: Vec<std::path::PathBuf> = Vec::new();
        let mut sessions_tsv: Vec<std::path::PathBuf> = Vec::new();
        let mut other_files: Vec<std::path::PathBuf> = Vec::new();

        // Pseudo-file extensions (`.ds/`, `.ome.zarr/`, …) from the schema, so opaque BIDS
        // directories are emitted as single files (and become association sources).
        let pseudo_exts = bids_schema::pseudo_file_extensions(self.schema.raw());
        let files: Vec<std::path::PathBuf> =
            self.fs.walk(&pseudo_exts, self.apply_bidsignore).await?;
        timing::count(Counter::Files, files.len() as u64);
        // `Counter::Dirs` is charged by the walk itself, which sees each directory once
        // anyway. It used to be taken here by re-walking the finished tree — a second full
        // traversal, and one that ran whether or not timing was on, because the argument to
        // `timing::count` is evaluated either way.

        // The stat pass is its own top-level phase, so the walk scope closes around the
        // traversal and reopens for the categorize loop below. Charging both to
        // `Phase::Walk` — which a nested second scope did — made the reported walk cost
        // `walk + 2 × stat`, and the two want different fixes: the walk is bounded by
        // serialized `readdir`s, the stat pass by how many are in flight.
        drop(walk_phase);

        // One concurrent pass over everything the walk found. Free on S3 (the listing
        // already carried both) and ~2 µs per file locally; on a parallel filesystem it is
        // a metadata-server round trip each, which is why `stat_many` overlaps them rather
        // than paying them in turn. `--no-stat` skips it, leaving both columns NULL.
        if self.stat_files {
            let _t = timing::scope(Phase::Stat);
            timing::count(Counter::Stats, files.len() as u64);
            let stats = self.fs.stat_many(&files).await?;
            self.file_stats = files
                .iter()
                .zip(stats)
                .filter_map(|(p, st)| st.map(|st| (p.to_string_lossy().into_owned(), st)))
                .collect();
        }

        let walk_phase = timing::scope(Phase::Walk);

        for path in files {
            let file_name = path.file_name().unwrap().to_str().unwrap();

            // Skip dotfiles
            if file_name.starts_with('.') {
                continue;
            }

            // Skip files matching .bidsignore patterns. `matched_path_or_any_parents`
            // applies gitignore semantics — crucially it also tests parent dirs, so a
            // directory pattern like `logs/` excludes everything beneath it.
            if self
                .ignore_set
                .matched_path_or_any_parents(&path, false)
                .is_ignore()
            {
                continue;
            }

            // Record datatype directories so a tabular file sitting above one (a
            // session- or subject-level channels.tsv) can still be routed. For a
            // path like `sub-01/ses-meg/meg/…`, note the datatype dir
            // (`sub-01/ses-meg/meg`, `meg`).
            let comps: Vec<&str> = path.iter().filter_map(|c| c.to_str()).collect();
            for (i, comp) in comps.iter().enumerate() {
                if self.datatypes.contains(*comp) {
                    self.datatype_dirs
                        .insert((comps[..=i].join("/"), comp.to_string()));
                }
            }

            // Categorize files
            if file_name == "dataset_description.json" {
                dataset_description.push(path);
            } else if file_name == "participants.tsv" {
                participants_tsv.push(path);
            } else if file_name == "sessions.tsv" {
                sessions_tsv.push(path);
            } else {
                other_files.push(path);
            }
        }

        drop(walk_phase);

        // Concurrently prefetch the file contents the serial passes will read —
        // JSON sidecars (full) and TSV headers (first 64 KiB). On a network
        // filesystem these are per-file round-trips; reading them with bounded
        // concurrency overlaps the latency instead of paying it one file at a time.
        // Warm local disk sees a negligible change.
        {
            let _t = timing::scope(Phase::Prefetch);
            self.prefetch_contents(&dataset_description, &other_files)
                .await;
        }

        // Starts after the prefetch, so `process` is the serial passes alone.
        let process_phase = timing::scope(Phase::Process);

        // Datasets can carry nested dataset_description.json files (e.g. under
        // derivatives/). Sort shallowest-first so the dataset root wins when we
        // resolve the dataset_id and insert the description.
        //
        // Depth alone does not order them: `derivatives/fmriprep/` and `derivatives/mriqc/`
        // sit at the same depth, and the first *parseable* one supplies the inferred
        // `dataset_id`. Left to arrival order that is a walk-order dependency in the one place
        // it is most visible — which dataset the catalog thinks it ingested — so the path
        // breaks the tie.
        dataset_description.sort_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then_with(|| a.cmp(b))
        });

        // Pass 0: read the descriptions to resolve the dataset_id, and to capture the
        // ROOT one — `resolve_root` compares it against what the catalog already holds,
        // and `record_links` reads its provenance fields at finalize. Captured here rather
        // than during the walk because `resolve_root` runs before it. The bodies are
        // already prefetched, and `read_cached` leaves them in place for the second pass.
        for path in &dataset_description {
            if self.dataset_id.is_some() && self.root_description_json.is_some() {
                break;
            }
            let content = self.read_cached(path, &path.to_string_lossy()).await?;
            let desc = match serde_json::from_str::<Value>(&content) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!(
                        "Warning: skipping unparseable dataset_description.json at {}: {}",
                        path.display(),
                        e
                    );
                    continue;
                }
            };
            // Shallowest-first, so the first parseable one is the dataset's own; a nested
            // description under `derivatives/` describes a different dataset.
            if self.root_description_json.is_none() {
                self.root_description_json = Some(desc.clone());
            }
            if self.dataset_id.is_none()
                && let Some(name) = desc.get("Name").and_then(|v| v.as_str())
            {
                println!("Using dataset name from dataset_description.json: {}", name);
                self.dataset_id = Some(name.to_string());
            }
        }

        // If still no dataset_id, use root name or default
        if self.dataset_id.is_none() {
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
            self.dataset_id = Some(dir_name);
        }

        let dataset_id = self.dataset_id.as_ref().unwrap().clone();

        // The id is settled, so this root can be bound to it — additively, since a dataset
        // may have many roots. Deliberately here rather than before the walk: an inferred
        // id does not exist until now, and it is the inferred case that needs deciding.
        let (root_uri, indexed_before) = self.resolve_root(db, &dataset_id, id_was_asserted)?;
        self.root_uri = root_uri;

        // A first index of a root has no earlier rows to clear, and does not pay for looking.
        let cleared = if indexed_before {
            let _t = timing::scope(Phase::ClearOldRows);
            let found: Vec<Uuid> = [
                &dataset_description,
                &participants_tsv,
                &sessions_tsv,
                &other_files,
            ]
            .into_iter()
            .flatten()
            .map(|path| self.file_key(&dataset_id, &path.to_string_lossy()))
            .collect();
            Some(db.clear_files(&self.schema, &found)?)
        } else {
            None
        };

        // Process dataset_description.json again to insert it
        for path in dataset_description {
            self.process_file(&path, db, &dataset_id).await?;
        }

        // Pass 1: Process participants.tsv files
        for path in participants_tsv {
            self.process_file(&path, db, &dataset_id).await?;
        }

        // Pass 2: Process sessions.tsv files
        for path in sessions_tsv {
            self.process_file(&path, db, &dataset_id).await?;
        }

        // Pass 3: Process all other files
        for path in other_files {
            self.process_file(&path, db, &dataset_id).await?;
        }

        // The prefetch caches are dead once the passes are done: every reader of
        // `content_cache`/`tabular_header` is inside the passes above. Most of those readers
        // take their entry rather than copying it (see `take_cached`), so the bodies drain as
        // the passes advance; this drops whatever is left — chiefly the `dataset_description`
        // entries, which are read twice and so cannot be taken.
        //
        // Releasing here matters at scale rather than being tidiness: a derivative dataset's
        // per-run column dictionaries are hundreds of kilobytes each, so tens of thousands of
        // them is gigabytes, and they would otherwise stay resident through inheritance, which
        // is itself the peak (it builds one merged row per data file before appending any).
        self.content_cache = HashMap::new();
        self.tabular_header = HashMap::new();

        // A metadata-only derivative (MRIQC's IQM sidecars, …) ships no data file for its
        // records, so promote those sidecars to data files before anything is written. Runs
        // here, at the end of the walk, because orphanhood is decided against the complete
        // data-file set, and the registry write below folds `imaging_files` in — the
        // promoted file's row must be settled first.
        self.promote_orphan_sidecars();

        // The registry, before any table that points at it (docs/adr/0006) — including the
        // batched tabular flush below, whose `scans.tsv` rows resolve their `file_id` by
        // joining it. Every accumulator it reads is complete once the walk is done.
        //
        // Written through the staged upsert rather than the Appender: the registry has a
        // primary key and no generated columns, so a re-index replaces a row rather than
        // colliding with itself. It uses `INSERT OR REPLACE`, because the tables below point
        // at these rows and DuckDB would reject the `DELETE` of a delete-then-insert (see
        // `Upsert`).
        //
        // Fatal, not a warning. Every table below points at the registry, so a run that
        // failed to write it has produced no catalog at all — and swallowing the error
        // let that run go on to print "Conversion complete!" and exit 0. Returning here
        // drops the ingest transaction instead, leaving the catalog as it was.
        let registry_rows = self.registry_rows(&dataset_id);
        db.upsert_rows(
            &self.schema,
            "file_registry",
            Upsert::InsertOrReplace,
            &registry_rows,
        )
        .with_context(|| {
            format!(
                "writing {} file registry rows for {dataset_id}",
                registry_rows.len()
            )
        })?;

        // What the labels of the files just registered mean, where an adapter says so. A catalog
        // without a term map has none of this, and no `projected` column to look labels up in.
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

        // Before the tabular flush, which overwrites these stubs with the richer rows a
        // `participants.tsv`/`_sessions.tsv` supplies.
        self.flush_implicit_entities(db)?;

        // Lever 1b: ingest the deferred per-row tabular files in header-grouped
        // batches now that all of them are collected.
        {
            let _t = timing::scope(Phase::TabularReadCsv);
            self.flush_tabular(db).await?;
        }
        // The adapter readers' rows, deferred for the same reason and flushed here so both
        // deferred write paths land before the registry statuses are read back.
        self.flush_reader_rows(db)?;
        self.flush_matrix(db).await?;

        drop(process_phase);
        let finalize_phase = timing::scope(Phase::Finalize);

        // Every ingested dataset gets a `dataset_description` row, even one that has no
        // `dataset_description.json` — the normal case for a dataset ingested through a
        // layout adapter (FreeSurfer `recon-all`, …), which by definition has none. The row
        // holds nothing but the id, and that is the point: `lake.datasets()` reads this
        // table, and the wide `files` view LEFT JOINs it, so without a row an adapter
        // dataset would be absent from both. (Resolution does not depend on it — the roots
        // are in `dataset_roots`, registered before the walk.)
        //
        // Guarded, and after the walk: a bare row must never replace a real description.
        if !self.has_dataset_description {
            let mut row = serde_json::Map::new();
            row.insert(
                "dataset_id".to_string(),
                Value::String(dataset_id.to_string()),
            );
            db.insert(&self.schema, "dataset_description", &Value::Object(row))
                .with_context(|| {
                    format!("inserting synthesized dataset_description for {dataset_id}")
                })?;
        }

        // Cross-dataset links: record what this dataset declares it came from and what it
        // *is*, for the query-time `dataset_relations` view (docs/adr/0003).
        self.record_links(db, &dataset_id)?;

        // File associations: the `IntendedFor` rows collected during the walk, plus the schema's
        // structural associations (events↔bold, bval/bvec↔dwi, channels↔eeg, …) resolved via the
        // shared `bids_schema` resolver, plus the same for the files that a term map named.
        // Deduped on the `file_associations` primary key (cheaper than a DB `ON CONFLICT`; the
        // table is tiny), then inserted.
        let mut associations = std::mem::take(&mut self.pending_associations);
        {
            let _t = timing::scope(Phase::Associations);
            associations.extend(self.resolve_structural_associations());
            associations.extend(self.resolve_projected_associations());
        }
        timing::count(Counter::Associations, associations.len() as u64);

        // Resolving a target to an id needs the whole set of walked paths, which is why this
        // happens here rather than where the association was collected: an `IntendedFor` may
        // name a file the dataset does not ship, and that reference is kept (as a path with a
        // NULL id) rather than dropped.
        let registered = self.registered_paths();
        // Dedup on borrowed keys — cloning the key per candidate allocated far more than the
        // table itself holds.
        let mut seen: HashSet<(&str, &str, &str)> = HashSet::new();
        let deduped: Vec<FileAssociation> = associations
            .iter()
            .filter(|a| {
                seen.insert((
                    a.source_file.as_str(),
                    a.target_file.as_str(),
                    a.assoc_type.as_str(),
                ))
            })
            .map(|a| FileAssociation {
                source_file_id: self.file_key(&dataset_id, &a.source_file),
                target_file_id: registered
                    .contains(a.target_file.as_str())
                    .then(|| self.file_key(&dataset_id, &a.target_file)),
                target_file_path: a.target_file.clone(),
                assoc_type: a.assoc_type.clone(),
            })
            .collect();
        // That dedup is against this run's own candidates, and the staged upsert *depends* on
        // it without being able to check it: a duplicate within one batch is dropped silently
        // rather than refused (see `BidsDb::upsert_staged`). It holds because the key deduped
        // above — `(source_file, target_file, assoc_type)` — is the primary key
        // `(source_file_id, target_file_path, association_type)` under a different name:
        // `dataset_id` is fixed here, so `file_key` maps source paths to ids one-for-one.
        //
        // A row that this dataset has from an earlier run is not in the way: a re-index has
        // cleared the links of every file it found (see `BidsDb::clear_files`).
        //
        // One statement for the whole dataset, so a failure here loses every association
        // it has — with nothing in the catalog to say so. Fatal, like the registry.
        {
            let _t = timing::scope(Phase::Writes);
            db.upsert_file_associations(&deduped)
                .with_context(|| format!("writing {} file associations", deduped.len()))?;
        }

        // Gradient payloads, keyed by the gradient file itself. No lookup and no pairing:
        // the path is a registered file by construction, so nothing can be skipped for
        // naming an image that does not exist, and a `.bval` shipped without its `.bvec`
        // (or either half inherited from a different level) is stored rather than dropped.
        // Which images they describe is `file_associations`' answer, and the `diffusion`
        // view's (docs/adr/0003).
        //
        // Split by bvals-vs-bvecs and written in two batches rather than a call per file: each
        // call is one staged upsert: per file that would be a temp table per file, which costs
        // more than the row-at-a-time path it replaces.
        //
        // `(file_id, row_idx)` must be unique across a batch, and the staged upsert cannot
        // check it (see `BidsDb::upsert_staged`). It holds because `pending_gradients` takes
        // one entry per walked gradient file and the walk yields a path once, so no two
        // entries share a `file_key`.
        let mut bvals: Vec<BvalFile<'_>> = Vec::new();
        let mut bvecs: Vec<BvecFile<'_>> = Vec::new();
        for (dataset, path, gradient) in &self.pending_gradients {
            let file_id = self.file_key(dataset, path);
            match gradient {
                PendingGradient::Bvals(b) => bvals.push((file_id, b)),
                PendingGradient::Bvecs(x, y, z) => bvecs.push((file_id, x, y, z)),
            }
        }
        {
            let _t = timing::scope(Phase::Writes);
            // Fatal, unlike the tabular flush's per-file tolerance: a failed tabular file is
            // still recorded, with `status = "failed"`, so the catalog says the rows are
            // missing. Gradients have no such bookkeeping — a swallowed error here is a file
            // whose values are simply absent, indistinguishable from one that never had any.
            //
            // Batching costs the file name in that error, the same trade the associations
            // above already make: one statement for the whole dataset means a failure loses
            // all of them at once, so there is nothing narrower to name.
            db.upsert_bvals(&bvals)
                .with_context(|| format!("writing b-values for {} gradient files", bvals.len()))?;
            db.upsert_bvecs(&bvecs)
                .with_context(|| format!("writing b-vectors for {} gradient files", bvecs.len()))?;
        }

        // An empty catalog is almost always a `.bidsignore` that hid the very files the
        // caller wanted. MRIQC, for instance, lists its own `*_T1w.json`/`*_bold.json`
        // IQMs there (they are deliberately not valid BIDS on their own), so a plain
        // index silently yields nothing. Say so, rather than reporting success over an
        // empty database.
        if self.imaging_files.is_empty()
            && self.apply_bidsignore
            && self.ignore_set.num_ignores() > 0
        {
            eprintln!(
                "Note: no data files were indexed, and this dataset's .bidsignore is in \
                 force. Pipelines hide their non-standard outputs there (MRIQC hides the \
                 very JSON sidecars holding its metrics); re-run with --no-bidsignore to \
                 index them."
            );
        }

        // `scans` is the `scans.tsv` satellite, not a file registry (docs/adr/0006), so it is
        // filled from that file's contents and nothing else — the way `sessions` is filled from
        // `sessions.tsv`. A dataset without one simply has no rows here.
        //
        // It used to be seeded with a row per discovered data file, so that sidecars and
        // associations had a referent to point at. That reason is gone: they point at
        // `file_registry`, which holds every file whether or not a `scans.tsv` mentions it. The
        // seeding survived the split only as habit, and it made `scans` claim to describe
        // acquisitions it knew nothing about — 80 all-NULL rows on `ds001`, which ships no
        // `scans.tsv` at all.

        drop(finalize_phase);
        let inherit_phase = timing::scope(Phase::Inherit);

        println!(
            "Applying BIDS inheritance for {} imaging files...",
            self.imaging_files.len()
        );
        // Inheritance merges the JSON sidecars already collected in memory during
        // the walk (`process_json_file`) — it never re-reads them from disk. This
        // matches the tree-based reference resolver exactly (verified row-for-row
        // across the whole `bids-examples` corpus) and is the single path for every
        // backend, so a shared sidecar is read once regardless of how many imaging
        // files inherit it.
        self.apply_inheritance_collected(db)?;

        drop(inherit_phase);
        let flush_phase = timing::scope(Phase::Flush);

        // Ingest the deferred headerless recordings now that every sidecar and
        // channels file is available (their columns come from those).
        self.flush_recordings(db).await?;

        drop(flush_phase);

        let mut removed: Vec<RemovedRows> = Vec::new();
        if let Some(cleared) = cleared {
            let _t = timing::scope(Phase::Finalize);
            removed = db.rows_not_replaced(cleared)?;
        }
        removed.extend(unused_descriptions);
        self.report_removed_rows(&removed);

        Ok(())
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
    /// columns). `None` when `merged` is empty. Collected and bulk-inserted via the
    /// Appender (`sidecars` is very wide and carries the generated columns, so a
    /// per-row INSERT is especially slow).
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
        // The structural key, added only if the metadata does not already claim the name.
        // That is the same precedence as before: it was inserted first and a sidecar key of
        // the same name overwrote it, so the sidecar's value still wins. Note the key is the
        // *data file*'s — a sidecars row is metadata about the file described, not about the
        // `.json` it was read from, which has a registry row of its own.
        sidecar_entry
            .entry("file_id".to_string())
            .or_insert_with(|| Value::String(self.file_key(dataset_id, file_path).to_string()));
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
    fn promote_orphan_sidecars(&mut self) {
        // Structural candidates first: a template — no subject, or outside a datatype
        // directory — can never be promoted, so an ordinary dataset usually stops here.
        let candidates: Vec<usize> = self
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
                let dir = Path::new(&self.imaging_files[i].file_path)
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
                .filter(|&i| !describes_a_data_file(&self.sidecars[i], &by_dir, &facts))
                .map(|i| ImagingFile {
                    dataset_id: self.sidecars[i].dataset_id.clone(),
                    file_path: self.sidecars[i].file_path.clone(),
                    projected: None,
                })
                .collect()
        };

        if !promoted.is_empty() {
            println!(
                "Promoting {} metadata-only record(s): sidecars whose data file this dataset does not ship.",
                promoted.len()
            );
            self.imaging_files.extend(promoted);
        }
    }

    /// BIDS inheritance for the `sidecars` table, merging the JSON sidecars already
    /// collected in memory during the walk — no disk re-read. Sidecars are keyed by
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
        timing::count(Counter::ImagingFiles, self.imaging_files.len() as u64);
        timing::count(
            Counter::Sidecars,
            (self.sidecars.len() + self.projected_sidecars.len()) as u64,
        );
        let index = SidecarIndex::new(&self.sidecars);
        // By name, for the files that a term map named. Most ingests have none.
        let by_name: HashMap<&str, &serde_json::Map<String, Value>> =
            if self.imaging_files.iter().any(|f| f.projected.is_some()) {
                self.sidecars_by_name()
            } else {
                HashMap::new()
            };
        let mut rows: Vec<Value> = Vec::new();
        // Reused across files rather than reallocated per file.
        let mut scratch: Vec<usize> = Vec::new();
        // Split from the append below: the two are different kinds of work — merging
        // and shaping happen in Rust, appending happens inside DuckDB — and which of
        // them dominates decides where a fix goes.
        let merge_phase = timing::scope(Phase::InheritMerge);
        for img_file in &self.imaging_files {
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

            if let Some(row) = self.build_sidecar_row(
                &img_file.dataset_id,
                &img_file.file_path,
                facts.as_ref(),
                metadata,
            ) {
                rows.push(row);
            }
        }
        drop(merge_phase);
        let _append_phase = timing::scope(Phase::InheritAppend);
        // Upserted, not appended, so that the write does not depend on a re-index having cleared
        // these rows (see `BidsDb::clear_files`). A file's metadata can change without its path
        // changing, so a row already present has to be replaced rather than skipped.
        //
        // Delete-then-insert, the only table that uses it: at about 450 columns `sidecars` is
        // wide enough for `INSERT OR REPLACE` to dominate the write, and no foreign key points
        // at it (see `Upsert::DeleteThenInsert`).
        db.upsert_rows(&self.schema, "sidecars", Upsert::DeleteThenInsert, &rows)
            .with_context(|| format!("writing {} sidecars rows", rows.len()))
    }

    /// Every sidecar of the dataset by its path without the extension, whichever way it was named.
    fn sidecars_by_name(&self) -> HashMap<&str, &serde_json::Map<String, Value>> {
        let bids_named = self
            .sidecars
            .iter()
            .filter_map(|s| Some((s.file_path.strip_suffix(".json")?, s.content.as_object()?)));
        self.projected_sidecars
            .iter()
            .map(|(name, metadata)| (name.as_str(), metadata))
            .chain(bids_named)
            .collect()
    }

    /// Read, with bounded concurrency, the file bodies and TSV headers the serial
    /// passes will consume, into [`Self::content_cache`] / [`Self::tabular_header`],
    /// so a network filesystem's per-file latency is overlapped rather than paid one
    /// round-trip at a time.
    ///
    /// A file's body is read either by Rust or by DuckDB; we prefetch every body Rust
    /// reads. Full bodies (→ `content_cache`): JSON sidecars, `.bval`/`.bvec` (the
    /// `diffusion` reader), and adapter `read`-disposition files (`fs_stats`/…) with the
    /// siblings their readers ask for (→ `siblings`) — see
    /// [`Self::read_in_rust`]. A `.tsv` body is DuckDB's (`read_csv`), so only
    /// its header is prefetched (→ `tabular_header`). Failed reads are left uncached —
    /// the consuming pass falls back to a direct read (and handles the error there).
    async fn prefetch_contents(
        &mut self,
        dataset_description: &[std::path::PathBuf],
        other_files: &[std::path::PathBuf],
    ) {
        use futures::stream::StreamExt;
        // The data dial: bounded so a huge dataset cannot open thousands of sockets at once,
        // and tunable because the ceiling that helps on one filesystem hurts on another.
        let concurrency = crate::concurrency::data();

        let rel = |p: &std::path::PathBuf| p.to_string_lossy().to_string();
        // Full-body reads: `dataset_description.json`, plus every other file whose body a pass
        // reads in Rust (`read_in_rust` decides which).
        let mut body_paths: Vec<String> = dataset_description.iter().map(rel).collect();
        // The files there are. A reader asks for ones that its producer may not have written, and
        // a failed read of each would cost a round trip.
        let walked: HashSet<String> = if self.term_maps.is_empty() {
            HashSet::new()
        } else {
            other_files.iter().map(rel).collect()
        };
        for path in other_files.iter().map(rel) {
            let Some(mut siblings) = self.read_in_rust(&path) else {
                continue;
            };
            siblings.retain(|sibling| walked.contains(sibling));
            if !siblings.is_empty() {
                body_paths.extend(siblings.iter().cloned());
                self.siblings.insert(path.clone(), siblings);
            }
            body_paths.push(path);
        }
        // Header candidates: uncompressed `.tsv` (per-row files sniff a header;
        // `.tsv.gz` is never read here).
        let tsv_paths: Vec<String> = other_files
            .iter()
            .filter(|p| p.to_string_lossy().ends_with(".tsv"))
            .map(rel)
            .collect();

        let (body_res, hdr_res) = {
            let fs = &self.fs;
            let body_fut = futures::stream::iter(body_paths)
                .map(|p| async move {
                    let c = fs.read_to_string(Path::new(&p)).await.ok();
                    (p, c)
                })
                .buffer_unordered(concurrency)
                .collect::<Vec<_>>();
            let hdr_fut = futures::stream::iter(tsv_paths)
                .map(|p| async move {
                    let h = fs
                        .read_head(Path::new(&p), 64 * 1024)
                        .await
                        .ok()
                        .and_then(|c| tsv_header_from_line(c.split('\n').next().unwrap_or("")));
                    (p, h)
                })
                .buffer_unordered(concurrency)
                .collect::<Vec<_>>();
            futures::join!(body_fut, hdr_fut)
        };

        for (p, c) in body_res {
            if let Some(c) = c {
                timing::count(Counter::BodiesRead, 1);
                self.content_cache.insert(p, c);
            }
        }
        for (p, h) in hdr_res {
            timing::count(Counter::HeadsRead, 1);
            self.tabular_header.insert(p, h);
        }
    }

    /// Whether a pass reads this file's body **in Rust** (so [`Self::prefetch_contents`]
    /// should cache it): `None` if not, and otherwise the other files that it wants with it.
    ///
    /// Rust reads the JSON sidecars, `.bval`/`.bvec` (the native `diffusion` reader), and the
    /// term-map adapter files that the ingestion schema classifies as `read` by a
    /// [`ContentReader`] (`fs_stats`) — mirroring [`Self::ingest_projected`]. Only the last of
    /// these can ask for other files ([`ContentReader::siblings`]). `.tsv` bodies are DuckDB's, as
    /// are the bodies of the `matrix` engine's files.
    ///
    /// `dataset_type` isn't known until `dataset_description.json` is processed (after
    /// prefetch), so it's passed as `None`; the diffusion (`extension`) and adapter
    /// (`suffix`) `read` rules don't reference it. A rule that did would forgo the prefetch,
    /// and with it the siblings of its files: the pass still reads the file itself, but finds
    /// no columns beside it.
    fn read_in_rust(&self, rel_path: &str) -> Option<Vec<String>> {
        let is_sidecar = rel_path.ends_with(".json");
        let Some((_, facts)) = self.project(rel_path) else {
            let read = is_sidecar || rel_path.ends_with(".bval") || rel_path.ends_with(".bvec");
            return read.then(Vec::new);
        };
        let leading = format!("/{rel_path}");
        let rule = self
            .schema
            .ingestion()
            .classify(&projected_context(&leading, &facts, None));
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
    /// Leaves the entry in the cache, so use it only where the body is read more than once
    /// (`dataset_description.json` is, by the id pass and then by the insert pass). Everywhere
    /// else prefer [`Self::take_cached`], which does not copy the body.
    async fn read_cached(&self, path: &Path, rel: &str) -> Result<String> {
        match self.content_cache.get(rel) {
            Some(c) => Ok(c.clone()),
            None => Ok(self.fs.read_to_string(path).await?),
        }
    }

    /// Like [`Self::read_cached`], but *moves* the body out of the cache.
    ///
    /// For the single-consumer cases — a JSON sidecar, a `.bval`/`.bvec`, an adapter file — the
    /// body is parsed once and dropped, so cloning it out of the cache copies a whole file for
    /// nothing. Sidecars are not always small (a converter can attach megabytes of per-slice
    /// DICOM metadata to one `_bold.json`), and the copies are live at the same time as the
    /// originals. Moving also lets the cache drain as the passes advance, rather than every body
    /// staying resident until the passes finish and the caches are released.
    async fn take_cached(&mut self, path: &Path, rel: &str) -> Result<String> {
        match self.content_cache.remove(rel) {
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
            self.pending_participants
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
                self.pending_sessions.push(Value::Object(session_data));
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
        if file_name == "dataset_description.json" {
            self.register(rel_path, None);
            self.process_dataset_description(path, db, dataset_id)
                .await?;
            return Ok(());
        }
        if file_name.ends_with(".json") {
            self.register(rel_path, None);
            self.process_json_file(path, db, dataset_id, rel_path, &entities)
                .await?;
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
            self.imaging_files.push(ImagingFile {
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
        // like polars); `ignore` skips it. `datatype` is intentionally not bound here so a
        // configured adapter's datatype-keyed rules can't claim ordinary BIDS files.
        let path_with_slash = format!("/{rel_path}");
        let null = Value::Null;
        let disposition = {
            let ctx = FileContext {
                path: &path_with_slash,
                datatype: None,
                suffix: Some(&suffix),
                extension: Some(&extension),
                sidecar: &null,
                dataset_type: self.dataset_type.as_deref(),
            };
            self.schema
                .ingestion()
                .classify(&ctx)
                .map(|r| (r.disposition, r.reader.clone()))
        };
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
                self.walk_status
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
        self.registry_extra.push(RegistryEntry {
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
                        self.projected_sidecars.insert(name, metadata);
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
                self.imaging_files.push(ImagingFile {
                    dataset_id: dataset_id.to_string(),
                    file_path: rel_path.to_string(),
                    projected: projected_json(rel_path, &facts),
                });
                // A cataloged file is deliberately left on disk, contents unread — record
                // that outcome the way the BIDS-path `catalog` arm does. It is also what
                // keeps a *cataloged* file distinguishable in the registry from one the
                // term map merely recognized (disposition `None`, NULL status).
                if disposition == Some(Disposition::Catalog) {
                    self.walk_status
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
            self.walk_status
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
            self.walk_status.insert(rel_path.to_string(), status);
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
        for sibling in self.siblings.remove(rel_path).unwrap_or_default() {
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
                        self.reader_undeclared
                            .entry(batch.table.clone())
                            .or_default()
                            .extend(batch.undeclared);
                    }
                    let pending = self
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
                self.walk_status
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
            self.companions.push(Companion {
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
    /// for the rest of the run — which is the whole point, since what motivates the policy is
    /// single keys of a few megabytes.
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
        _db: &BidsDb, // db not used here anymore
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
        self.process_intended_for(rel_path, &json_value)?;

        // Store sidecar info for later inheritance processing.
        self.sidecars.push(SidecarInfo {
            dataset_id: dataset_id.to_string(),
            file_path: rel_path.to_string(),
            entities: entities.clone(),
            suffix,
            content: json_value,
        });

        Ok(())
    }

    async fn process_dataset_description(
        &mut self,
        path: &Path,
        db: &BidsDb,
        dataset_id: &str,
    ) -> Result<()> {
        let content = self.read_cached(path, &path.to_string_lossy()).await?;
        let mut json_value: Value = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(e) => {
                eprintln!(
                    "Warning: skipping unparseable dataset_description.json at {}: {}",
                    path.display(),
                    e
                );
                return Ok(());
            }
        };

        // Remember DatasetType (raw/derivative) — the `derivatives.*` tabular
        // selectors (dseg lookups) gate on it. Only the root description sets it;
        // nested ones are processed later and must not clobber it.
        if self.dataset_type.is_none()
            && let Some(dt) = json_value.get("DatasetType").and_then(|v| v.as_str())
        {
            self.dataset_type = Some(dt.to_string());
        }

        // Only the dataset's OWN description is stored — the shallowest, which this pass
        // reaches first. A nested one under `derivatives/` describes a *different* dataset,
        // and the write below replaces rather than defers, so letting one through here
        // would overwrite this dataset's row with a derivative's.
        //
        // (`root_description_json`, which `record_links` reads at finalize, is captured in
        // `parse`'s pass 0 instead: `resolve_root` needs it before the walk gets here.)
        if self.has_dataset_description {
            return Ok(());
        }

        if let Value::Object(ref mut map) = json_value {
            map.insert(
                "dataset_id".to_string(),
                Value::String(dataset_id.to_string()),
            );
        }

        // Replace rather than defer to whatever is stored (the `eh-04` follow-up). A
        // dataset's description is re-read on every index run, so first-writer-wins meant a
        // re-index kept a stale row: a `dataset_description.json` added or corrected since
        // the first run never reached the catalog. It matters more now that a dataset can
        // have several roots, since every one of them re-states this row.
        db.insert_or_replace(&self.schema, "dataset_description", &json_value)
            .with_context(|| format!("inserting dataset_description for {dataset_id}"))?;
        self.has_dataset_description = true;
        Ok(())
    }

    /// Record this dataset's cross-dataset link declarations for the query-time
    /// `dataset_relations` view (docs/adr/0003). Refreshes the ingest-derived rows
    /// (`SourceDatasets`, `DatasetLinks`) and all identities so a re-index reflects the
    /// current `dataset_description.json`; user-provided `declared` links (`--source-dataset`,
    /// `bidslake link add`) are merged idempotently and never cleared here. Runs for every
    /// dataset, including adapter-ingested ones with no description (they still get their
    /// `self`/`root_uri` identity and any `--source-dataset`).
    fn record_links(&self, db: &BidsDb, dataset_id: &str) -> Result<()> {
        db.clear_derived_links(dataset_id)?;

        // What this dataset IS: its own id, and each of its roots.
        db.record_dataset_identity(
            dataset_id,
            &links::canonicalize(&format!("dataset:{dataset_id}")),
            "self",
        )?;
        // Every root, read back from `dataset_roots` rather than just this run's — because
        // `clear_derived_links` above dropped *all* of this dataset's identities, so
        // re-recording only `self.fs.root()` would leave a multi-root dataset having
        // silently forgotten the roots this run did not walk.
        for root in db.dataset_roots(dataset_id)? {
            db.record_dataset_identity(dataset_id, &links::canonicalize(&root), "root_uri")?;
        }

        if let Some(desc) = &self.root_description_json {
            if let Some(doi) = desc.get("DatasetDOI").and_then(Value::as_str) {
                db.record_dataset_identity(dataset_id, &links::canonicalize(doi), "DatasetDOI")?;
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
                let root_uri = self.fs.root();
                for (name, uri) in named {
                    if let Some(uri) = uri.as_str() {
                        db.record_dataset_link(
                            dataset_id,
                            "named",
                            name,
                            uri,
                            &links::canonicalize_relative_to(uri, &root_uri),
                        )?;
                    }
                }
            }
        }

        for reference in &self.declared_sources {
            db.record_dataset_link(
                dataset_id,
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
        self.pending_gradients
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
    /// deferred to the recordings flush; every other tabular file — ingested, deferred,
    /// or unmatched — records a `status` on its registry row so nothing is silently dropped.
    async fn process_tabular_file(
        &mut self,
        rel_path: &str,
        file_name: &str,
        dataset_id: &str,
        entities: &HashMap<String, String>,
    ) -> Result<()> {
        let (suffix, extension) = split_suffix_ext(file_name);

        // Uncompressed headerless recordings — chiefly the motion time-series —
        // are still ingested. They have no header row; their column names come from
        // the merged sidecar `Columns` or the associated channels file, so they are
        // deferred to the flush once every sidecar has been collected.
        let datatype_dir = self.datatype_dir_in_path(rel_path);
        let recordings = self.schema.recordings();
        if recordings.contains(&suffix, datatype_dir.as_deref()) {
            self.pending_recordings.push(PendingRecording {
                dataset_id: dataset_id.to_string(),
                rel_path: rel_path.to_string(),
                suffix,
                entities: entities.clone(),
            });
            return Ok(());
        }

        // Datatype from the path, or — for a file above a datatype directory, like
        // a session-level channels.tsv — inferred from the datatype dirs beneath it.
        let datatype = datatype_dir.or_else(|| self.infer_datatype(rel_path, &suffix, &extension));
        // BIDS selector paths are dataset-relative with a leading slash.
        let path_with_slash = format!("/{rel_path}");
        let sidecar = Value::Null;
        let ctx = FileContext {
            path: &path_with_slash,
            datatype: datatype.as_deref(),
            suffix: Some(&suffix),
            extension: Some(&extension),
            sidecar: &sidecar,
            dataset_type: self.dataset_type.as_deref(),
        };

        let table = self.schema.tabular().route(&ctx).cloned();
        match table {
            Some(spec) => {
                // Defer every tabular file, whatever its identity, so siblings whose headers
                // name the same columns are ingested in one batched `read_csv`. The header is
                // read here in Rust to group by those names, and the batch declares them to
                // `read_csv` outright, so no file pays for a dialect sniff.
                //
                // Statement-per-file is what this replaces, and the cost it avoided grows
                // with the width of the target table: a keyed table like `scans` carries a
                // generated concept column per BIDS entity, and a row-at-a-time INSERT
                // re-binds every one of them.
                //
                // Scoped so the timer covers only the reads, not the routing and bookkeeping
                // in the match below.
                let (source, header) = {
                    let _t = timing::scope(Phase::TabularReadCsv);
                    // A ready-to-use `read_csv` source (absolute local path or `s3://`
                    // URL); the backend has already resolved the scheme.
                    let source = self.fs.read_csv_source(Path::new(rel_path)).await?;
                    // Header from the concurrent prefetch; fall back to a direct read
                    // if it wasn't prefetched (shouldn't happen for a per-row `.tsv`).
                    let header = match self.tabular_header.get(rel_path) {
                        Some(h) => h.clone(),
                        None => self
                            .fs
                            .read_head(Path::new(rel_path), 64 * 1024)
                            .await
                            .ok()
                            .and_then(|c| tsv_header_from_line(c.split('\n').next().unwrap_or(""))),
                    };
                    (source, header)
                };

                match header {
                    None => {
                        // Unreadable or column-less: contributes no rows, but is
                        // still recorded so the tabular-coverage invariant holds.
                        self.walk_status
                            .insert(rel_path.to_string(), TabularStatus::Ingested);
                    }
                    Some(columns) => {
                        // `scans.tsv` builds its `file_path` from its own `filename`
                        // column relative to the directory it sits in; a session table
                        // stamps the subject it belongs to. Both vary per file, so they
                        // travel with it into the batch's path map.
                        let aux = match &spec.identity {
                            RowIdentity::PerFile => rel_path
                                .rsplit_once('/')
                                .map(|(dir, _)| dir)
                                .unwrap_or("")
                                .to_string(),
                            RowIdentity::PerEntity {
                                per_subject: true, ..
                            } => {
                                let Some(sub) = entities.get("sub") else {
                                    eprintln!(
                                        "Warning: {rel_path} names no subject, so its rows have \
                                         no key in {}; none are ingested",
                                        spec.table
                                    );
                                    self.walk_status
                                        .insert(rel_path.to_string(), TabularStatus::Failed);
                                    return Ok(());
                                };
                                format!("sub-{sub}")
                            }
                            _ => String::new(),
                        };
                        self.pending_tabular.push(PendingTabular {
                            aux,
                            spec,
                            rel_path: rel_path.to_string(),
                            source,
                            columns,
                        });
                    }
                }
            }
            None => {
                // A validated dataset should not reach here (all its tabular files
                // are schema-described). Warn rather than fail so a newer BIDS
                // extension than the vendored schema doesn't abort ingest.
                eprintln!("Warning: no tabular_data rule for {rel_path}; skipping");
                self.walk_status
                    .insert(rel_path.to_string(), TabularStatus::Skipped);
            }
        }
        Ok(())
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
    /// the authority on tabular malformation. Because a read cannot error, there is no
    /// dry-run and no per-file fallback.
    ///
    /// The trade-off that buys: each group is one batch `INSERT`, so if it fails (an IO or read
    /// error, say) the whole group's rows are dropped for this run with no per-file isolation.
    /// The affected files are recorded with `status = "failed"` rather than `"ingested"` on their
    /// registry rows, so the loss is visible instead of looking like an empty-but-successful
    /// ingest.
    async fn flush_tabular(&mut self, db: &BidsDb) -> Result<()> {
        if self.pending_tabular.is_empty() {
            return Ok(());
        }
        let dataset_id = self.dataset_id.as_ref().unwrap().clone();
        // Move the pending list out so the group loop can borrow `&self`.
        let pending = std::mem::take(&mut self.pending_tabular);

        // Group by (table, column names). The batch declares the key's columns to one
        // `read_csv`, so every column resolves identically in every member. Borrowed from
        // `pending`, so a wide header is not copied once per file to key it.
        let mut groups: HashMap<(&str, &[String]), Vec<usize>> = HashMap::new();
        for (i, p) in pending.iter().enumerate() {
            groups
                .entry((p.spec.table.as_str(), p.columns.as_slice()))
                .or_default()
                .push(i);
        }

        // Undeclared column names already recorded this run. An undeclared name is a
        // property of the *table*, not of the file it was seen in, and a wide derivative
        // table repeats the same names in every one of its files — so recording each name
        // once per run yields the same catalog as recording it once per file.
        let mut recorded_undeclared: HashSet<(String, String)> = HashSet::new();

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
        // by `__src`, so it is already per file, and the statuses are recorded for the window's
        // own files.
        for (&(_, columns), idxs) in &groups {
            // A name the header repeats in exactly the same spelling is read once (see
            // `ReadColumns`). Said once per header, not once per window.
            let head = &pending[idxs[0]];
            let repeated = ReadColumns::new(columns).exact_repeats();
            if !repeated.is_empty() {
                eprintln!(
                    "Warning: the header of {} repeats column(s) {repeated:?} ({} file(s) share \
                     it); only the first column of each name is ingested",
                    head.rel_path,
                    idxs.len()
                );
            }
            for window in idxs.chunks(BATCH_WINDOW_FILES) {
                let members: Vec<&PendingTabular> = window.iter().map(|&i| &pending[i]).collect();
                let spec = &members[0].spec;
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
                    &dataset_id,
                    &self.root_uri,
                    &files,
                    columns,
                    preserve_order,
                    store_undeclared,
                );
                let fresh: Vec<String> = if store_undeclared {
                    Vec::new()
                } else {
                    undeclared
                        .into_iter()
                        .filter(|n| recorded_undeclared.insert((spec.table.clone(), n.clone())))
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
                // Keyed tables take the TSV's row over the stub the walk synthesized. Both
                // always exist by now — the walk creates a stub for every subject and session
                // it sees, and this flush runs after it — so the two do collide on the primary
                // key, and the verb is what decides the winner. `OR REPLACE` states that
                // precedence outright rather than leaving it to whichever row is written first.
                // It decides between two roots' copies of one `participants.tsv` or
                // `samples.tsv` too: the root indexed last wins. A per-row table has no key to
                // collide on, and a re-index has cleared its earlier rows already (see
                // `BidsDb::clear_files`).
                let verb = match spec.identity {
                    RowIdentity::PerRow => "INSERT",
                    _ => "INSERT OR REPLACE",
                };
                let sql = format!("{verb} INTO {} BY NAME {select}", spec.table);
                // A batch-INSERT execution failure (e.g. an IO/read error) drops this
                // group's rows for the run — record its members as `failed` so the
                // registry can distinguish that from an empty-but-successful ingest,
                // rather than claiming `ingested` with 0 rows.
                let status = if let Err(e) = db.conn.execute(&sql, []) {
                    eprintln!(
                        "Warning: batched tabular insert into {} failed: {e}",
                        spec.table
                    );
                    TabularStatus::Failed
                } else {
                    TabularStatus::Ingested
                };
                // One statement for the window, not one per member: the predicate scans
                // `file_registry` rather than using its primary key, so a per-file update
                // makes this pass cost `files × registry_rows`.
                let ids: Vec<Uuid> = members
                    .iter()
                    .map(|m| self.file_key(&dataset_id, &m.rel_path))
                    .collect();
                db.record_file_statuses(&ids, status)?;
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
    /// `ingested` rather than aborting the dataset.
    fn flush_reader_table(&mut self, db: &BidsDb, table: &str) {
        let Some(pending) = self.pending_reader_rows.get_mut(table) else {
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
        if self.pending_matrix.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending_matrix);
        let specs = std::mem::take(&mut self.matrix_specs);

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
            let Some(spec) = specs.get(table) else {
                continue;
            };
            let preserve_order = self.schema.ingestion().ordered(table);
            let concepts = self.schema.ingestion().materialized_concepts(table);

            for window in idxs.chunks(BATCH_WINDOW_FILES) {
                let members: Vec<&PendingMatrix> = window.iter().map(|&i| &pending[i]).collect();
                let read_csv = matrix_read_csv(&members);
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
    /// Must run **before** `flush_tabular`: a keyed tabular table is ingested with
    /// `INSERT OR REPLACE` precisely so the row read from `participants.tsv` beats the stub the
    /// walk synthesized, and that ordering is what decides the winner. Writing the stubs after
    /// the flush would invert it.
    fn flush_implicit_entities(&mut self, db: &BidsDb) -> Result<()> {
        let participants = std::mem::take(&mut self.pending_participants);
        db.insert_many_if_absent(&self.schema, "participants", &participants)?;
        let sessions = std::mem::take(&mut self.pending_sessions);
        db.insert_many_if_absent(&self.schema, "sessions", &sessions)?;
        Ok(())
    }

    /// Flush every table's remaining accumulated reader rows, and record the columns that the
    /// readers left out of them. Run once, after the per-file pass, beside the other deferred
    /// writes.
    fn flush_reader_rows(&mut self, db: &BidsDb) -> Result<()> {
        let tables: Vec<String> = self.pending_reader_rows.keys().cloned().collect();
        for table in tables {
            self.flush_reader_table(db, &table);
        }
        self.pending_reader_rows.clear();
        for (table, names) in std::mem::take(&mut self.reader_undeclared) {
            let names: Vec<String> = names.into_iter().collect();
            db.record_undeclared_columns(&table, &names)?;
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
        let dir = Path::new(rel_path)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        // Datatype directories beneath the file's directory. A root-level file
        // (dir empty) is above every datatype directory in the dataset.
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut candidates: Vec<&str> = self
            .datatype_dirs
            .iter()
            .filter(|(p, _)| p.starts_with(&prefix))
            .map(|(_, dt)| dt.as_str())
            .collect();
        candidates.sort_unstable();
        candidates.dedup();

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

    /// Ingest the deferred headerless recordings. Run in the flush phase, after all
    /// sidecars are collected (physio/stim column names come from the merged
    /// sidecar `Columns`) and all channels are ingested (motion column names come
    /// from the associated `_channels.tsv`).
    async fn flush_recordings(&self, db: &BidsDb) -> Result<()> {
        if self.pending_recordings.is_empty() {
            return Ok(());
        }
        println!(
            "Ingesting {} continuous recordings (physio/stim/motion)...",
            self.pending_recordings.len()
        );
        // Built once for the whole flush: every recording asks the same index which
        // sidecars apply to it.
        let index = SidecarIndex::new(&self.sidecars);
        // Statuses are collected and written per outcome at the end, for the reason
        // `record_file_statuses` documents: the update scans `file_registry`, so issuing one
        // per recording costs `recordings × registry_rows`.
        let mut ingested: Vec<Uuid> = Vec::new();
        let mut skipped: Vec<Uuid> = Vec::new();
        for rec in &self.pending_recordings {
            let table = self
                .ingest_recording(db, rec, &index)
                .await
                .unwrap_or_else(|e| {
                    eprintln!(
                        "Warning: failed to ingest recording {}: {}",
                        rec.rel_path, e
                    );
                    None
                });
            let id = self.file_key(&rec.dataset_id, &rec.rel_path);
            if table.is_some() {
                ingested.push(id);
            } else {
                skipped.push(id);
            }
        }
        db.record_file_statuses(&ingested, TabularStatus::Ingested)?;
        db.record_file_statuses(&skipped, TabularStatus::Skipped)?;
        Ok(())
    }

    /// Ingest one headerless recording. Returns `(table, rows)`, or `(None, 0)` if
    /// its column names could not be resolved (so it is recorded as skipped).
    async fn ingest_recording(
        &self,
        db: &BidsDb,
        rec: &PendingRecording,
        index: &SidecarIndex<'_>,
    ) -> Result<Option<String>> {
        // Suffix → target table, from the schema-derived recording set.
        let Some(recording_spec) = self.schema.recordings().get(rec.suffix.as_str()) else {
            return Ok(None);
        };
        let table = recording_spec.table.as_str();
        // Typed columns if the schema declares any for this table (`physio`,
        // `physio_events`), empty otherwise — which is what makes `stim`/`motion` bare.
        let columns: Vec<ColumnSpec> = self.recording_columns(table);

        // Column names, in file order: from the associated channels file (motion) or
        // the merged sidecar `Columns` (physio/stim/physioevents).
        let colnames = match recording_spec.names {
            ColumnNames::Channels => self.channel_columns(db, rec)?,
            ColumnNames::Sidecar => self.sidecar_columns(rec, index),
        };
        if colnames.is_empty() {
            return Ok(None); // headerless file with no column names → skip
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

        // Pre-flight on the validator connection: many recordings are non-gzip
        // git-annex placeholders whose read errors would otherwise poison the
        // transaction. A readable-but-empty file passes and simply yields 0 rows.
        let read_from = format!("read_csv({}, {read_opts})", sql_lit(&source));
        if !self.read_csv_ok(&read_from) {
            return Ok(Some(table.to_string()));
        }

        // Recordings are positional (row N is sample N), so preserve line order.
        let preserve_order = self.schema.ingestion().ordered(&spec.table);
        let store_undeclared = self.schema.ingestion().undeclared(&spec.table) == Undeclared::Store;
        let (sql, undeclared) = build_tabular_insert_sql(
            &spec,
            &source,
            self.file_key(&rec.dataset_id, &rec.rel_path),
            &colnames,
            &read_opts,
            preserve_order,
            store_undeclared,
        );
        if !store_undeclared {
            db.record_undeclared_columns(&spec.table, &undeclared)?;
        }
        match db.conn.execute(&sql, []) {
            Ok(_) => Ok(Some(table.to_string())),
            Err(e) => {
                eprintln!(
                    "Warning: failed to ingest recording {}: {}",
                    rec.rel_path, e
                );
                Ok(Some(table.to_string()))
            }
        }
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
    /// The rows may describe an image, as a motion table's do. The table's policy says so with a
    /// `describes`, and the images are then found by [`Self::resolve_projected_associations`]. No
    /// table that bidslake ships for this engine declares one yet.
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
        self.pending_matrix.push(PendingMatrix {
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
        self.matrix_specs
            .entry(spec.table.clone())
            .or_insert_with(|| spec.clone());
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
        let source = pending.source.clone();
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
        let read_from = format!("read_csv({}, {read_opts})", sql_lit(&source));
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
            let q = quote_ident(&c.name);
            let field = format!("raw.f[{}]", i + 1);
            if needs_try_cast(&c.sql_type) {
                selects.push(format!("TRY_CAST({field} AS {}) AS {q}", c.sql_type));
            } else {
                selects.push(format!("{field} AS {q}"));
            }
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
    /// collected in memory during the walk — no disk re-read.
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
    fn process_intended_for(&mut self, source_file: &str, sidecar: &Value) -> Result<()> {
        if let Some(intended_for) = sidecar.get("IntendedFor") {
            // Association type = the source file's BIDS datatype (fmap → "fieldmap"), derived from
            // the schema rather than guessed from path substrings.
            let assoc_type =
                match bids_core::datatype::parent_datatype(source_file, &self.datatypes) {
                    Some("fmap") => "fieldmap".to_string(),
                    Some(dt) => dt.to_string(),
                    None => "intended_for".to_string(),
                };

            match intended_for {
                Value::String(target) => {
                    // Single target — skipped if it names another dataset (unresolved).
                    if let Some(normalized_target) = Self::normalize_path(target, source_file) {
                        self.pending_associations.push(PendingAssociation {
                            source_file: source_file.to_string(),
                            target_file: normalized_target,
                            assoc_type: assoc_type.clone(),
                        });
                    }
                }
                Value::Array(targets) => {
                    // Multiple targets
                    for target in targets {
                        if let Some(target_str) = target.as_str()
                            && let Some(normalized_target) =
                                Self::normalize_path(target_str, source_file)
                        {
                            self.pending_associations.push(PendingAssociation {
                                source_file: source_file.to_string(),
                                target_file: normalized_target,
                                assoc_type: assoc_type.clone(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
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

    /// Schema-driven structural associations for the whole dataset: for each data file in the
    /// tree, resolve the schema's `meta.associations` (via the shared `bids_schema` resolver)
    /// into `(source data file → discovered associated file)` rows — events↔bold, bval/bvec↔dwi,
    /// channels/electrodes/coordsystem↔electrophysiology, physio, …
    ///
    /// The tree comes from the **registry path set**, not from the backend, so this runs on
    /// every backend rather than only the ones that can produce a `read_file_tree`. The
    /// resolver is pure path matching — it reads no file content — so a content-less
    /// [`FileTree::from_paths`] is exactly enough, and `registered_paths` is the same set the
    /// walk produced (`test_file_registry::every_walked_file_has_a_registry_row` asserts the
    /// two are equal). It differs only where an ingestion `ignore` rule fired, which is the
    /// reading we want: a file bidslake was told not to register is not an association target
    /// either, so a structural association's `target_file_id` is never NULL.
    fn resolve_structural_associations(&self) -> Vec<PendingAssociation> {
        let tree = FileTree::from_paths("", self.registered_paths());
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
                out.push(PendingAssociation {
                    source_file: file.path.trim_start_matches('/').to_string(),
                    target_file: h.target_file.path.trim_start_matches('/').to_string(),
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
    fn resolve_projected_associations(&self) -> Vec<PendingAssociation> {
        let mut out = Vec::new();
        if self.companions.is_empty() {
            return out;
        }
        let meta_assoc = self.schema.associations();
        let index = bids_schema::context::SchemaIndex::new(self.schema.raw());

        fn folders(file_path: &str) -> impl Iterator<Item = &Path> {
            Path::new(file_path).ancestors().skip(1)
        }
        let mut images: HashMap<&Path, Vec<(&str, FileFacts)>> = self
            .companions
            .iter()
            .flat_map(|companion| folders(&companion.file_path))
            .map(|folder| (folder, Vec::new()))
            .collect();
        for file in &self.imaging_files {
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
        for companion in &self.companions {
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
                        .map(|(image, _)| PendingAssociation {
                            source_file: image.to_string(),
                            target_file: companion.file_path.clone(),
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

/// Split a tabular filename into its BIDS `(suffix, extension)` via the shared
/// bids-core parser. The suffix is the trailing token (or the stem for
/// `participants.tsv` / `samples.tsv`); the extension is `.tsv` or `.tsv.gz`.
fn split_suffix_ext(file_name: &str) -> (String, String) {
    let parts = read_entities(file_name);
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
/// `read_opts` is the `read_csv` argument list after the path. It must declare each column
/// under the name [`ReadColumns`] gives it, which this derives from `colnames` too.
// A SQL builder with many distinct inputs; grouping them into a struct would add
// indirection without clarity, and `preserve_order` mirrors `build_tabular_batch_select`.
#[allow(clippy::too_many_arguments)]
fn build_tabular_insert_sql(
    spec: &TableSpec,
    source: &str,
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
        let (col, q) = (quote_ident(alias), quote_ident(&c.name));
        if needs_try_cast(&c.sql_type) {
            selects.push(format!("TRY_CAST({col} AS {}) AS {q}", c.sql_type));
        } else {
            selects.push(format!("{col} AS {q}"));
        }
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
        "INSERT INTO {} BY NAME SELECT {} FROM read_csv({}, {read_opts}{sequential})",
        spec.table,
        selects.join(", "),
        sql_lit(source),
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
            _ if needs_try_cast(&c.sql_type) => format!("TRY_CAST({col} AS {})", c.sql_type),
            _ => col,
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
    let read_opts = format!(
        "header=true, auto_detect=false, columns={{{}}}, {}",
        cols.struct_fields(),
        non_poisoning_read_flags!()
    );

    let locals = files
        .iter()
        .map(|(l, _, _)| sql_lit(l))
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

    // Both reads are DuckDB's default parallel scan, which overlaps the batch's files, one per
    // worker thread, instead of paying each file's open latency in turn. The ordered read
    // lands in a `MATERIALIZED` CTE and is numbered from there, because a `row_number()`
    // window directly over `read_csv` serializes the scan beneath it to one file at a time,
    // with or without `parallel=false`. The CTE keeps each file's lines in line order, even
    // where DuckDB splits one large file across threads, which is all `ORDERED_ROW_IDX` needs
    // (psadil/bidslake#39).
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
fn matrix_read_csv(members: &[&PendingMatrix]) -> String {
    let locals = members
        .iter()
        .map(|m| sql_lit(&m.source))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "read_csv([{locals}], header=false, auto_detect=false, columns={{'line': 'VARCHAR'}}, \
         {}, filename='__src')",
        non_poisoning_read_flags_lines!(),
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
        let q = quote_ident(&c.name);
        let field = format!("raw.f[{}]", i + 1);
        if needs_try_cast(&c.sql_type) {
            selects.push(format!("TRY_CAST({field} AS {}) AS {q}", c.sql_type));
        } else {
            selects.push(format!("{field} AS {q}"));
        }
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

/// Parse a TSV file's header from its first line, read in Rust (via
/// [`BidsFileSystem::read_head`]), into the file's own column names.
///
/// Read here rather than asked of DuckDB because the header is what files are *grouped by*,
/// so it is needed before any `read_csv` runs — and once known it is declared to `read_csv`
/// outright, which is what lets the batch skip the dialect sniffer entirely.
///
/// The names are the line without its line ending (`\n` or `\r\n`) or a leading UTF-8 BOM,
/// split on the fixed tab. Batches key on them (see [`BidsParser::flush_tabular`]), the read
/// declares them (see [`ReadColumns`]), and the schema's columns are matched against them.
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
/// Accepts the line with or without a trailing newline, so it serves both the
/// local and remote header reads. `None` if the header is empty.
fn tsv_header_from_line(line: &str) -> Option<Vec<String>> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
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
    use super::{BidsParser, build_bidsignore, file_id, is_primary_data};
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
        use crate::schema::tabular::{ColumnSpec, RowIdentity, TableSpec};

        let spec = |table: &str, identity| TableSpec {
            table: table.to_string(),
            columns: Vec::new(),
            identity,
            file_based: true,
            rule_ids: Vec::new(),
        };

        // An ordered batch: the default parallel scan into a materialized CTE, each file's rows
        // numbered by the global row number taken over that CTE. Not `parallel=false`, and not
        // the global number rebased to each file's first, which needs the files contiguous.
        let assert_parallel_ordered = |sql: &str| {
            assert!(!sql.contains("parallel=false"), "{sql}");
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
                "/t/f.tsv",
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
        assert_parallel_ordered(&ordered);

        // Order-insensitive per-row (e.g. events) → streamed from `read_csv`, unnumbered.
        let unordered = batched(&spec("events", RowIdentity::PerRow), false);
        assert!(!unordered.contains("parallel=false"), "{unordered}");
        assert!(!unordered.contains("MATERIALIZED"), "{unordered}");
        assert!(!unordered.contains("row_idx"), "{unordered}");

        // Keyed tables carry no row_idx → never numbered, even with preserve_order.
        let entity = RowIdentity::PerEntity {
            key: Vec::new(),
            per_subject: false,
        };
        let pk = batched(&spec("participants", entity), true);
        assert!(!pk.contains("parallel=false"), "{pk}");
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
            let read_from = matrix_read_from(&matrix_read_csv(&[&pending]), preserve);
            matrix_batch_sql(&motion, &[&pending], &[], preserve, &read_from)
        };
        assert_parallel_ordered(&matrix(true));
        let unordered = matrix(false);
        assert!(!unordered.contains("parallel=false"), "{unordered}");
        assert!(!unordered.contains("MATERIALIZED"), "{unordered}");
        assert!(!unordered.contains("row_idx"), "{unordered}");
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
        use crate::{fs::LocalFileSystem, schema::Schema};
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
        let members: Vec<&PendingMatrix> = window.iter().collect();

        let err = parser
            .preflight_whole_read(&matrix_read_csv(&members))
            .expect_err("the window's last file is unreadable");

        let name = format!("p{:03}.par", BATCH_WINDOW_FILES - 1);
        assert!(err.to_string().contains(&name), "{err}");
        Ok(())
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
                "/t/f.tsv",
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
    /// parses to the same names whatever its line ending, and whether or not it starts with a
    /// BOM: one declared `read_csv` reads such files alike. Keyed on the raw line, each variant
    /// took a batch of its own (psadil/bidslake#56). The callers pass the text before the first
    /// `\n`, so a CRLF header arrives ending in `\r`.
    #[rstest]
    #[case::lf("onset\tnote", &["onset", "note"])]
    #[case::crlf("onset\tnote\r", &["onset", "note"])]
    #[case::bom_lf("\u{feff}onset\tnote", &["onset", "note"])]
    #[case::bom_crlf("\u{feff}onset\tnote\r", &["onset", "note"])]
    #[case::lf_line("onset\tnote\n", &["onset", "note"])]
    #[case::crlf_line("onset\tnote\r\n", &["onset", "note"])]
    // A trailing tab's empty name stays empty under CRLF, rather than becoming `\r`.
    #[case::trailing_tab_lf("onset\t", &["onset", ""])]
    #[case::trailing_tab_crlf("onset\t\r", &["onset", ""])]
    fn a_header_names_its_columns_whatever_its_line_ending(
        #[case] line: &str,
        #[case] names: &[&str],
    ) {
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
        /// `file_id` is a primary key written with `INSERT OR REPLACE`, so a collision would
        /// merge two files into one row rather than raise — which `BidsDb::check_id_collisions`
        /// now refuses at the upsert. This is the half that can be checked without a catalog,
        /// and the half that would fail first if the hash, the truncation to 128 bits, the
        /// version/variant stamp, or the `\x1f` join ever changed.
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
