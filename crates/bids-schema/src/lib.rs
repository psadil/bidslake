//! Shared BIDS *semantics*: the raw schema JSON (single source of truth) and the BIDS
//! schema-expression-language evaluator.
//!
//! This crate is the one place that owns the vendored BIDS schema and how to *evaluate* it.
//! It also owns the artifacts that extend BIDS without forking it: [`overlay`]
//! (vocabulary), [`term_map`] (path → concepts, BEP-043), [`descriptions`] (what the `desc`
//! labels among those concepts mean) and [`layout`] (concepts → path, the write direction, for a
//! tree that is not BIDS), plus [`naming`] — the write direction for a tree that *is* — and the
//! schema-parameterized [`associations`] resolver and the shared [`context`] file-context
//! builder.

pub mod associations;
pub mod context;
pub mod datatypes;
pub mod descriptions;
pub mod expression;
pub mod layout;
pub mod metaschema;
pub mod naming;
pub mod overlay;
pub mod term_map;

/// Proptest strategies for the JSON and selector source this crate handles, for use by this
/// crate's own tests and by crates above it. Behind the `proptest` feature — see `Cargo.toml`.
#[cfg(any(test, feature = "proptest"))]
pub mod strategy;

use serde_json::Value;

/// The BIDS "pseudo-file" extensions (`objects.extensions` values ending in `/`, e.g. `.ds/`,
/// `.mefd/`, `.ome.zarr/`) — directories that BIDS treats as a single opaque file. Pass these to
/// `bids_core::filetree::read_file_tree` so such directories are emitted as files, not descended.
pub fn pseudo_file_extensions(schema: &Value) -> Vec<String> {
    schema
        .get("objects")
        .and_then(|o| o.get("extensions"))
        .and_then(|e| e.as_object())
        .map(|exts| {
            exts.values()
                .filter_map(|v| v.get("value").and_then(|x| x.as_str()))
                .filter(|s| s.ends_with('/'))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// The bundled BIDS schema JSON (schema_version 2.0.0, BIDS 1.11.2), vendored in-tree from
/// `bids-standard/bids-schema` (pinned; see `third_party/bids-schema/.pinned-commit`) and
/// embedded at build time. The single source of truth for the whole workspace.
pub const SCHEMA_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/schema.json"));

/// The BIDS **metaschema** of [`SCHEMA_JSON`]'s own release — the JSON Schema (draft 2020-12)
/// a valid schema of that release must satisfy, and which the bundled schema does, outright.
/// Vendored (pinned to the release's tag) from `bids-standard/bids-specification` — a
/// *different* upstream repo than [`SCHEMA_JSON`] — and embedded at build time, among the
/// other releases' in [`metaschema::METASCHEMAS`]. Used by [`overlay::validate_effective`].
pub const METASCHEMA_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/metaschema.json"));

/// The hand-written JSON-Schema metaschema (draft 2020-12) for bidslake **ingestion
/// schemas** — the bidslake-specific documents that decide read/catalog/ignore + reader +
/// per-table policy for files already projected onto BIDS concepts. Unlike the BIDS
/// metaschema this is bidslake's own (BIDS has no database to read into); it is embedded here
/// only because the bundled data lives in this crate. The [`crate::term_map`] engine is
/// shared; the ingestion *model* lives in `bidslake`.
pub const INGESTION_METASCHEMA_JSON: &str = include_str!("../data/ingestion-metaschema.json");

/// Ingestion fragments bidslake ships, addressable by name on `--adapter`. Excludes
/// `base`, which is not an adapter — it is applied on every ingest.
pub const BUNDLED_INGESTION_NAMES: &[&str] = &[
    "fmriprep",
    "qsiprep",
    "freesurfer",
    "feat",
    "hcp",
    "dcmstack",
];

/// The raw JSON of a bundled ingestion fragment, or `None` if `name` is not bundled.
pub fn bundled_ingestion_source(name: &str) -> Option<&'static str> {
    Some(match name {
        "base" => include_str!("../data/ingestion/base.json"),
        "fmriprep" => include_str!("../data/ingestion/fmriprep.json"),
        "qsiprep" => include_str!("../data/ingestion/qsiprep.json"),
        "freesurfer" => include_str!("../data/ingestion/freesurfer.json"),
        "feat" => include_str!("../data/ingestion/feat.json"),
        "hcp" => include_str!("../data/ingestion/hcp.json"),
        // Not a pipeline but a *converter convention*: dcmstack's DcmMeta extension
        // attaches per-slice DICOM dumps to an otherwise ordinary sidecar under
        // `global` and `time`. Named here rather than left to each site because the
        // convention is the producer's, not the dataset's — the same two keys, the
        // same reason, wherever dcmstack ran.
        "dcmstack" => include_str!("../data/ingestion/dcmstack.json"),
        _ => return None,
    })
}

/// Validate an ingestion document against [`INGESTION_METASCHEMA_JSON`], returning the list
/// of violations (empty on success). Lives here because this crate owns the `jsonschema`
/// dependency and the embedded metaschema; the ingestion *model* lives in `bidslake`.
pub fn validate_ingestion(document: &Value) -> Vec<String> {
    let metaschema: Value =
        serde_json::from_str(INGESTION_METASCHEMA_JSON).expect("ingestion metaschema must parse");
    let validator = jsonschema::validator_for(&metaschema)
        .expect("ingestion metaschema must compile as a JSON Schema");
    let mut violations: Vec<String> = validator
        .iter_errors(document)
        .map(|e| format!("  at `{}`: {e}", e.instance_path()))
        .collect();
    violations.sort();
    violations.dedup();
    violations
}
