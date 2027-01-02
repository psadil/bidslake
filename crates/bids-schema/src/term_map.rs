//! BIDS **term maps**: declarative projections that map a standardized-but-non-BIDS file
//! path onto BIDS concepts, following BIDS Extension Proposal 043 ("BIDS Term Mapping").
//!
//! A term map is a list of rules; each rule has a PCRE `Template` matched against a
//! dataset-relative path, whose named capture groups bind BIDS entities, plus literal
//! `Entities`/`Concepts`/`Metadata`. Where an [`overlay`](crate::overlay) extends the BIDS
//! schema *vocabulary*, a term map recognizes files that have no BIDS name at all
//! (FreeSurfer's `sub-01/stats/aseg.stats`) and projects each onto a [`FileFacts`] tuple.
//!
//! This module is pure and I/O-free (`&str -> Option<FileFacts>`) so both `bidslake` and the
//! `bids-validator-rs` validator can consume it. It does **not** read file bodies or decide
//! what to do with a matched file — that is the job of bidslake's ingestion schema and
//! content readers. A term-map document is validated against a hand-written JSON-Schema
//! metaschema ([`TERM_MAPPING_METASCHEMA_JSON`]).
//!
//! PCRE is one of the two `Template` syntaxes BEP-043 floats; bidslake pins it (versioned by
//! the document's `BIDSMapVersion`) and supports the subset the `regex` crate provides —
//! named groups, optional groups, character classes, no look-around or back-references —
//! which is enough to collapse FreeSurfer's `sub-01_ses-1` / `sub-01` / `01` subject-dir
//! forms into one rule. That collapsing is why this module has no `render`: a term map only
//! reads. Naming a file a pipeline is about to write is [`layout`](crate::layout)'s job, on
//! the argument ADR 0002 makes.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::descriptions::{Descriptions, bundled_descriptions_source};

/// The hand-written JSON-Schema metaschema (draft 2020-12) for term-map documents.
pub const TERM_MAPPING_METASCHEMA_JSON: &str = include_str!("../data/term-mapping-metaschema.json");

/// Capture-group / entity-name aliases: BEP-043 uses the long forms, BIDS keys are short.
const ENTITY_ALIASES: &[(&str, &str)] = &[("subject", "sub"), ("session", "ses")];

fn alias_entity(name: &str) -> &str {
    ENTITY_ALIASES
        .iter()
        .find(|(from, _)| *from == name)
        .map(|(_, to)| *to)
        .unwrap_or(name)
}

/// An error loading or compiling a term map. Typed (not `anyhow`) as this is a library
/// boundary; still composes into `anyhow` via `?`.
#[derive(Debug, thiserror::Error)]
pub enum TermMapError {
    /// The file could not be read at all — absent, unreadable, or not UTF-8. Raised only by
    /// [`load_term_map`], before anything about the document is known, so `path` is the only
    /// record of which map failed.
    #[error("reading term map {path}")]
    Read {
        /// The path as passed to [`load_term_map`], rendered through `Path::display`, hence
        /// lossy for a path that is not valid UTF-8.
        path: String,
        /// The `read_to_string` failure: `NotFound`, a permission error, or `InvalidData` for
        /// a file whose bytes are not UTF-8.
        #[source]
        source: std::io::Error,
    },
    /// The bytes are not a term-map document. Raised for a JSON syntax error, and again after
    /// metaschema validation if the value still will not deserialize into [`TermMapFile`] —
    /// the second is close to unreachable, because the metaschema already pins the type of
    /// every key this crate deserializes.
    #[error("parsing term map {path} as JSON")]
    Parse {
        /// The path as passed to [`load_term_map`], rendered through `Path::display`.
        path: String,
        /// The `serde_json` diagnostic, whose usefulness depends on which of the two raise
        /// sites produced it. The syntax-error raise reads the document text, so `line()` and
        /// `column()` point at the offending byte. The post-validation raise goes through
        /// `serde_json::from_value`, which has no text to point into: those errors carry a bare
        /// message — `invalid type: integer 3, expected a string`, or the bare name of a
        /// missing field — with `line() == 0` and `column() == 0`, so no position, and no field
        /// path either, since paths are `serde_path_to_error`'s job and never serde_json's. One
        /// more reason that raise is close to unreachable: were it ever to fire it would also
        /// be near-undebuggable.
        #[source]
        source: serde_json::Error,
    },
    /// The document is JSON but not a BEP-043 term map: a mapping with no `Template`, a
    /// missing `BIDSVersion`/`BIDSMapVersion`/`Mappings`, or an unrecognized key that is not
    /// `x_`-prefixed. Only [`load_term_map`] raises it — [`TermMap::from_file`] never
    /// validates, so a document deserialized by hand skips the metaschema entirely.
    #[error("term map does not conform to the term-mapping metaschema:\n{}", .violations.join("\n"))]
    Invalid {
        /// Every violation [`validate_term_map`] found, not merely the first, sorted and
        /// deduplicated. Each line names the JSON Pointer of the offending instance location
        /// before the message, so the reader can find the mapping by index.
        violations: Vec<String>,
    },
    /// A `Template` the `regex` crate refused. Not only malformed syntax: PCRE constructs the
    /// crate does not implement — look-around, back-references — land here too, and that is
    /// the practical limit on what a bundled or user term map may write.
    #[error("term-map template `{template}` is not a valid regular expression: {source}")]
    BadTemplate {
        /// The template exactly as the document wrote it, without the `^(?:…)$` anchoring
        /// [`TermMap::from_file`] wraps around it, so the string can be grepped in the source
        /// document. The sentinel `<set>` means every template compiled individually but the
        /// combined `RegexSet` did not (a compiled-size limit); no one template is at fault.
        template: String,
        /// The `regex` crate's diagnostic. Its span offsets refer to the *anchored* pattern,
        /// so they sit four characters ahead of the template as written.
        #[source]
        source: regex::Error,
    },
}

// ---------------------------------------------------------------------------
// On-disk format (BEP-043 Term Mapping).
// ---------------------------------------------------------------------------

/// A parsed term-map document.
#[derive(Debug, Clone, Deserialize)]
pub struct TermMapFile {
    /// The BIDS release whose entity, datatype and suffix vocabulary the mappings are written
    /// against (`"1.11.1"` in every bundled map). The metaschema *requires* the key; the
    /// `Option` reflects only that [`TermMap::from_file`] will compile a document that never
    /// passed through [`load_term_map`]'s validation. Nothing branches on the value — it is
    /// provenance, not a compatibility gate.
    #[serde(rename = "BIDSVersion", default)]
    pub bids_version: Option<String>,
    /// The version of the BEP-043 *mapping format* (`"0.1.0"` in every bundled map), distinct
    /// from [`bids_version`](Self::bids_version): that one versions the BIDS vocabulary the
    /// mappings name, this one the grammar they are written in — the key that would select the
    /// `Template` dialect (see the [module docs](crate::term_map) for the dialect this crate
    /// pins). Nothing in the workspace reads either key, so a document declaring any value at
    /// all is still compiled as PCRE. Required by the metaschema, `Option` for the same reason
    /// as above.
    #[serde(rename = "BIDSMapVersion", default)]
    pub bids_map_version: Option<String>,
    /// The rules, in document order — which is load-bearing, not cosmetic. [`TermMap`] matches
    /// with a `RegexSet` and takes the lowest matching index, so a narrow mapping must be
    /// written before any catch-all that would also match it; reordering a bundled map changes
    /// what a path classifies as. An empty `[]` validates and yields a term map that classifies
    /// nothing rather than an error (`RegexSet::new([])` compiles and matches nothing). An
    /// *absent* `Mappings` is a different case: the metaschema requires the key, so the `default`
    /// is reachable only through [`TermMap::from_file`] on a hand-built document, never through
    /// [`load_term_map`].
    #[serde(rename = "Mappings", default)]
    pub mappings: Vec<Mapping>,
}

/// One BEP-043 mapping rule.
#[derive(Debug, Clone, Deserialize)]
pub struct Mapping {
    /// A PCRE matched against a dataset-relative path; named groups bind BIDS entities.
    #[serde(rename = "Template")]
    pub template: String,
    /// Literal BIDS entity -> value pairs (constants not captured by the template).
    #[serde(rename = "Entities", default)]
    pub entities: BTreeMap<String, String>,
    /// What BIDS thing the matched file *is*. Optional, and an absent `Concepts` — or one that
    /// sets neither key — is the deliberate shape of a mapping that only **recognizes** a path:
    /// FreeSurfer's `scripts/`, `touch/` and shipped-template rules match, which is what
    /// suppresses the validator's `NotIncluded` issue (ADR 0002), while asserting no
    /// *concept* — no `datatype`, no `suffix` — for an ingestion rule to select on. Recognition
    /// is not silence, though: `scripts/` and `touch/` still capture `subject`, and a captured
    /// entity is projected onto the file's registry row and mints a participant. Only the
    /// shipped-template rule asserts literally nothing, which is its whole point — `fsaverage`
    /// must not become a subject.
    #[serde(rename = "Concepts", default)]
    pub concepts: Concepts,
    /// BEP-043 `Metadata`: free-form JSON the rule asserts about every file it matches, the way
    /// a sidecar would. The metaschema constrains it no further than `type: object`, so any
    /// key/value shape validates. Copied verbatim into [`FileFacts::metadata`]; no bundled
    /// map sets it and no consumer reads it yet, so today it is carried, not applied.
    #[serde(rename = "Metadata", default)]
    pub metadata: Map<String, Value>,
}

/// BEP-043 `Concepts`: the BIDS `datatype`/`suffix` a mapped file represents.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Concepts {
    /// The BIDS datatype the matched file belongs to (`"anat"`, `"func"`). Lowercase and
    /// unrenamed because it is a BIDS *concept* name, not one of BEP-043's PascalCase document
    /// keys. Optional; `None` leaves it to a group named `datatype` in the template. Without one
    /// the datatype is unknown, and the concept is then absent from
    /// [`TermMap::projectable_concepts`] unless some other mapping supplies it. Not checked
    /// against the schema's datatype list here — an unknown datatype compiles, classifies, and
    /// only surfaces downstream.
    #[serde(default)]
    pub datatype: Option<String>,
    /// The BIDS suffix the matched file represents (`"segstats"`, `"parcstats"`, `"dseg"`).
    /// Optional, and leaving it out is a decision rather than an omission: bidslake's ingestion
    /// fragments dispatch a content *reader* on `suffix`, so a catch-all that claimed
    /// `"segstats"` for every `stats/*.stats` would push files like `sclimbic.stats` through
    /// the `fs_stats` reader with nothing to tell them apart. The bundled *data* catch-alls —
    /// `stats/[^/]+`, `mri/[^/]+\.mgz`, `surf/[^/]+`, `label/[^/]+` — therefore set only
    /// [`datatype`](Self::datatype). The bookkeeping ones — `scripts/`, `touch/`, `tmp|trash`,
    /// `README`, the `xhemi/` tail and the shipped-template rule — go further and set no
    /// concepts at all, per [`Mapping::concepts`].
    #[serde(default)]
    pub suffix: Option<String>,
}

// ---------------------------------------------------------------------------
// Classification output.
// ---------------------------------------------------------------------------

/// The BIDS concepts a term map projects onto a path. `datatype`/`suffix`/`extension` feed
/// the ingestion selectors; `entities` populate materialized concept columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFacts {
    /// BIDS entity short key to bare label, e.g. `{"sub": "01", "hemi": "lh"}`. Built from the
    /// winning template's named capture groups and then overwritten by that mapping's literal
    /// `Entities`, both aliased from BEP-043's long spellings (`subject`, `session`) to the
    /// short BIDS keys the rest of the system uses. Values carry no `key-` prefix. A capture
    /// group that did not participate in the match contributes no key at all, so an optional
    /// `(?:_ses-…)?` group leaves `ses` absent rather than present-and-empty.
    pub entities: BTreeMap<String, String>,
    /// [`Concepts::datatype`] of the winning mapping, verbatim, or else what its template captured
    /// as `datatype`. `None` is an answer, not a failure: it says the producer's own tooling owns
    /// this file but it is not data — a log, a `touch` marker, a shipped template subject. What it
    /// buys is narrow, and worth stating exactly: it keeps the bundled `datatype == "anat"`
    /// catalog rule from claiming the file, so the file earns a plain `file_registry` row rather
    /// than a `scans` row (ADR 0006), and the validator still counts the path as recognized. It
    /// does not mean the file leaves no trace — that registry row still carries the projection, so
    /// any `sub` the template captured registers a participant. Suppressing the row itself takes
    /// an `ignore` rule, which is the ingestion schema's business, not this field's.
    pub datatype: Option<String>,
    /// [`Concepts::suffix`] of the winning mapping, verbatim, or else what its template captured
    /// as `suffix`. `None` is what keeps a content reader from being dispatched, so a catch-all
    /// match yields a file that is cataloged with its body never opened.
    pub suffix: Option<String>,
    /// What the winning template captured as `extension`, or else the final path component from
    /// its **first** `.` onward ([`filename_extension`]). The first `.` is where BIDS begins an
    /// extension, because no BIDS label or suffix may contain one. A producer's name may, so
    /// without a capture `lh.aparc.a2009s.stats` yields `.aparc.a2009s.stats`, not `.stats`: a
    /// mapping whose files have dots in their stems has to say where the extension starts.
    /// `None` when the last component has no `.` at all.
    pub extension: Option<String>,
    /// The winning mapping's [`Mapping::metadata`], cloned. Populated straight from the
    /// document with no merging across mappings (only one mapping ever wins) and no
    /// interaction with BIDS sidecar inheritance. Empty for every bundled map, and no consumer
    /// reads it today.
    pub metadata: Map<String, Value>,
}

impl FileFacts {
    /// What the name of a file says of it by itself, which is only where its extension starts.
    /// [`state`](Self::state) adds to that what is known from elsewhere.
    pub fn of_name(rel_path: &str) -> Self {
        Self {
            entities: BTreeMap::new(),
            datatype: None,
            suffix: None,
            extension: filename_extension(rel_path).map(str::to_string),
            metadata: Map::new(),
        }
    }

    /// Look up an entity value by (aliased) BIDS key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entities.get(key).map(String::as_str)
    }

    /// Record what a capture group or an `Entities` literal states under `name`.
    ///
    /// BEP-043 lets a template use three names that are not entities: `datatype`, `suffix` and
    /// `extension`. Each fills the field it names, so that a selector sees it.
    pub fn state(&mut self, name: &str, value: &str) {
        let concept = match name {
            "datatype" => &mut self.datatype,
            "suffix" => &mut self.suffix,
            "extension" => &mut self.extension,
            _ => {
                self.entities
                    .insert(alias_entity(name).to_string(), value.to_string());
                return;
            }
        };
        *concept = Some(value.to_string());
    }
}

// ---------------------------------------------------------------------------
// Compiled term map.
// ---------------------------------------------------------------------------

struct CompiledMapping {
    regex: regex::Regex,
    spec: Mapping,
}

/// A compiled, ready-to-classify term map.
pub struct TermMap {
    mappings: Vec<CompiledMapping>,
    set: regex::RegexSet,
    descriptions: Descriptions,
}

impl TermMap {
    /// Compile a parsed document. Each `Template` is anchored and compiled as a regex.
    pub fn from_file(file: TermMapFile) -> Result<Self, TermMapError> {
        let mut mappings = Vec::with_capacity(file.mappings.len());
        let mut patterns = Vec::with_capacity(file.mappings.len());
        for m in file.mappings {
            let anchored = format!("^(?:{})$", m.template);
            let regex =
                regex::Regex::new(&anchored).map_err(|source| TermMapError::BadTemplate {
                    template: m.template.clone(),
                    source,
                })?;
            patterns.push(anchored);
            mappings.push(CompiledMapping { regex, spec: m });
        }
        let set = regex::RegexSet::new(&patterns).map_err(|source| TermMapError::BadTemplate {
            template: "<set>".to_string(),
            source,
        })?;
        Ok(TermMap {
            mappings,
            set,
            descriptions: Descriptions::default(),
        })
    }

    /// Say what the `desc` labels that this map gives out mean. They are no part of the BEP-043
    /// document, which has nowhere to put them.
    pub fn with_descriptions(mut self, descriptions: Descriptions) -> Self {
        self.descriptions = descriptions;
        self
    }

    /// What the `desc` labels that this map gives out mean. Empty for a map that explains none.
    pub fn descriptions(&self) -> &Descriptions {
        &self.descriptions
    }

    /// Every BIDS concept this term map is capable of projecting onto some path:
    /// the literal `Entities` keys, the named capture groups of each `Template`
    /// (aliased to BIDS short keys), and whichever of `datatype`/`suffix` its
    /// `Concepts` set. `extension` is a member only if some template captures it.
    ///
    /// This is the *static* upper bound over all mappings, not what any one path
    /// yields, and it is deliberately derived rather than declared: a term map
    /// already states what it projects, so asking an author to repeat that in a
    /// second artifact would be a second source of truth. bidslake uses it to
    /// decide which generated concept columns must consult the stored projection
    /// (see `bidslake::schema::dynamic`) — a set worth keeping tight, because every
    /// column in it pays a `COALESCE` on read.
    pub fn projectable_concepts(&self) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        for m in &self.mappings {
            out.extend(m.spec.entities.keys().map(|k| alias_entity(k).to_string()));
            out.extend(
                m.regex
                    .capture_names()
                    .flatten()
                    .map(|n| alias_entity(n).to_string()),
            );
            if m.spec.concepts.datatype.is_some() {
                out.insert("datatype".to_string());
            }
            if m.spec.concepts.suffix.is_some() {
                out.insert("suffix".to_string());
            }
        }
        out
    }

    /// Project a dataset-relative path onto BIDS concepts, or `None` if no rule matches.
    pub fn classify(&self, rel_path: &str) -> Option<FileFacts> {
        let idx = self.set.matches(rel_path).into_iter().next()?;
        let mapping = &self.mappings[idx];
        let caps = mapping.regex.captures(rel_path)?;

        let mut facts = FileFacts::of_name(rel_path);
        facts.metadata = mapping.spec.metadata.clone();
        for name in mapping.regex.capture_names().flatten() {
            if let Some(m) = caps.name(name) {
                facts.state(name, m.as_str());
            }
        }
        // Literal Entities override/augment — aliased on the same terms as the capture groups
        // above. BEP-043 spells these long (`subject`, `session`) while BIDS keys are short, so
        // an unaliased literal produced a fact keyed `subject` while `projectable_concepts`
        // advertised `sub`. `bidslake::schema::dynamic` reads that set to decide which
        // generated columns consult the stored projection, so the column never looked and the
        // value read NULL. Every bundled map happens to use short keys, which is why no
        // test over them could see it.
        for (k, v) in &mapping.spec.entities {
            facts.state(k, v);
        }
        let concepts = &mapping.spec.concepts;
        facts.datatype = concepts.datatype.clone().or(facts.datatype);
        facts.suffix = concepts.suffix.clone().or(facts.suffix);
        Some(facts)
    }

    /// Whether this term map recognizes `path` at *any* depth: the path itself, then each of its
    /// `/`-suffixes in turn.
    ///
    /// Templates are anchored, so [`classify`](Self::classify) deliberately refuses a path with a
    /// leading `derivatives/` or `sourcedata/` component — that anchoring is what stops a mapping
    /// reading such a component as a subject label ([ADR 0002](
    /// ../../../docs/adr/0002-adapters-and-layouts.md) §2). Recognition is the one place that is
    /// relaxed (§7): a FreeSurfer tree nested at `derivatives/fmriprep/sourcedata/freesurfer/`
    /// holds files that plainly *are* part of the producer's output, and reporting them as "not
    /// part of BIDS" would be wrong even though indexing them needs its own dataset root.
    ///
    /// So this answers a strictly weaker question than `classify`, and the two are not
    /// interchangeable: nothing here yields concepts, because which suffix matched is not a fact
    /// about the file the catalog could store.
    pub fn recognizes_under(&self, path: &str) -> bool {
        let mut suffix = path.trim_start_matches('/');
        loop {
            if self.classify(suffix).is_some() {
                return true;
            }
            match suffix.split_once('/') {
                Some((_, rest)) => suffix = rest,
                None => return false,
            }
        }
    }
}

/// Whether **any** of `term_maps` recognizes `path`, in the sense of
/// [`TermMap::recognizes_under`].
///
/// The plural form callers actually hold: an adapter set is a `Vec<TermMap>`, and asking each in
/// turn is the whole of what both the validator's `NotIncluded` suppression and a generator's
/// "did anything claim this?" check need.
pub fn any_recognizes_under(term_maps: &[TermMap], path: &str) -> bool {
    term_maps.iter().any(|tm| tm.recognizes_under(path))
}

/// The extension of the final path component, from its first `.` (BIDS filename semantics).
///
/// What a file is taken to have unless a template captures an `extension`, so comparing the two
/// tells whether [`FileFacts::extension`] says anything the name does not.
pub fn filename_extension(path: &str) -> Option<&str> {
    let fname = path.rsplit('/').next().unwrap_or(path);
    fname.find('.').map(|i| &fname[i..])
}

// ---------------------------------------------------------------------------
// Validation + registry.
// ---------------------------------------------------------------------------

/// Validate a term-map document against [`TERM_MAPPING_METASCHEMA_JSON`]. Returns the list of
/// violations (empty on success).
pub fn validate_term_map(document: &Value) -> Vec<String> {
    let metaschema: Value = serde_json::from_str(TERM_MAPPING_METASCHEMA_JSON)
        .expect("embedded term-mapping metaschema must parse");
    let validator = jsonschema::validator_for(&metaschema)
        .expect("term-mapping metaschema must compile as a JSON Schema");
    let mut violations: Vec<String> = validator
        .iter_errors(document)
        .map(|e| format!("  at `{}`: {e}", e.instance_path()))
        .collect();
    violations.sort();
    violations.dedup();
    violations
}

/// Term maps bidslake ships, addressable by name.
pub const BUNDLED_TERM_MAP_NAMES: &[&str] = &["freesurfer", "feat", "hcp"];

/// The raw JSON source of a bundled term map, or `None` if `name` is not bundled.
pub fn bundled_term_map_source(name: &str) -> Option<&'static str> {
    Some(match name {
        "freesurfer" => include_str!("../data/term-maps/freesurfer.json"),
        "feat" => include_str!("../data/term-maps/feat.json"),
        "hcp" => include_str!("../data/term-maps/hcp.json"),
        _ => return None,
    })
}

/// The parsed+compiled bundled term map for `name`, with the adapter's descriptions of its
/// `desc` labels if it has any (build-tested, hence `expect`).
pub fn bundled_term_map(name: &str) -> Option<TermMap> {
    let raw = bundled_term_map_source(name)?;
    let file: TermMapFile = serde_json::from_str(raw).expect("bundled term map must be valid JSON");
    let map = TermMap::from_file(file).expect("bundled term map must compile");
    Some(match bundled_descriptions_source(name) {
        Some(tsv) => map.with_descriptions(tsv.parse().expect("bundled descriptions must parse")),
        None => map,
    })
}

/// Read, validate, parse, and compile a term map from disk.
pub fn load_term_map(path: &Path) -> Result<TermMap, TermMapError> {
    let display = path.display().to_string();
    let content = std::fs::read_to_string(path).map_err(|source| TermMapError::Read {
        path: display.clone(),
        source,
    })?;
    let document: Value = serde_json::from_str(&content).map_err(|source| TermMapError::Parse {
        path: display.clone(),
        source,
    })?;
    let violations = validate_term_map(&document);
    if !violations.is_empty() {
        return Err(TermMapError::Invalid { violations });
    }
    let file: TermMapFile =
        serde_json::from_value(document).map_err(|source| TermMapError::Parse {
            path: display,
            source,
        })?;
    TermMap::from_file(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rstest::rstest;

    fn fs() -> TermMap {
        bundled_term_map("freesurfer").expect("bundled")
    }

    fn feat() -> TermMap {
        bundled_term_map("feat").expect("bundled")
    }

    fn hcp() -> TermMap {
        bundled_term_map("hcp").expect("bundled")
    }

    proptest! {
        /// Every concept a path actually projects is one the map said it could project.
        ///
        /// `projectable_concepts` is the *static* upper bound `bidslake::schema::dynamic` uses
        /// to decide which generated columns consult the stored projection. If `classify`
        /// produces a key outside it, the column that key belongs to is never told to look, and
        /// the value reads NULL — a wrong answer with nothing logged.
        ///
        /// The entity key is generated across both spellings BEP-043 allows. The bundled maps
        /// use one spelling each, so no test over them can reach this: the long forms are exactly
        /// what a BEP-043 author writes, which is why `alias_entity` exists. The three names that
        /// are not entities are generated too, because each fills a field instead of a key.
        #[test]
        fn every_concept_a_path_projects_was_declared_projectable(
            declared in prop::sample::select(
                &["subject", "session", "sub", "ses", "desc", "datatype", "suffix", "extension"][..]
            ),
            captured in prop::sample::select(&["subject", "session", "desc"][..]),
            concept in prop::sample::select(&["datatype", "suffix", "extension", "seg"][..]),
            stated in prop::option::of(Just(
                serde_json::json!({ "datatype": "anat", "suffix": "segstats" })
            )),
            label in "[0-9A-Za-z+]{1,6}",
        ) {
            let map = mapping(
                &format!(r"(?P<{captured}>[0-9A-Za-z+]+)/stats/aseg.a2009s(?P<{concept}>\.stats)"),
                serde_json::json!({ declared: "fixed" }),
                stated.unwrap_or_else(|| serde_json::json!({})),
            );
            let declarable = map.projectable_concepts();
            let path = format!("{label}/stats/aseg.a2009s.stats");

            let facts = map
                .classify(&path)
                .expect("the template matches this path by construction");

            let named = facts.extension.as_deref() == filename_extension(&path);
            let projected: std::collections::BTreeSet<String> = facts
                .entities
                .into_keys()
                .chain(facts.datatype.map(|_| "datatype".to_string()))
                .chain(facts.suffix.map(|_| "suffix".to_string()))
                .chain((!named).then(|| "extension".to_string()))
                .collect();
            prop_assert!(
                projected.is_subset(&declarable),
                "projected {projected:?} but declared {declarable:?}"
            );
        }
    }

    /// Every bundled term map, not just one — a new map that violates the metaschema or
    /// fails to compile should fail here rather than at a user's first ingest. Mirrors
    /// `bundled_ingestion_is_metaschema_valid` in `bidslake::schema::ingestion`.
    #[test]
    fn bundled_term_maps_are_metaschema_valid() {
        for name in BUNDLED_TERM_MAP_NAMES {
            let raw = bundled_term_map_source(name)
                .unwrap_or_else(|| panic!("term map {name:?} is registered but missing"));
            let doc: Value = serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("bundled term map {name:?} is not JSON: {e}"));
            let violations = validate_term_map(&doc);
            assert!(
                violations.is_empty(),
                "bundled term map {name:?} invalid: {violations:?}"
            );
            // And it must actually compile, not merely validate.
            bundled_term_map(name)
                .unwrap_or_else(|| panic!("bundled term map {name:?} does not compile"));
        }
    }

    /// A one-mapping term map, for the tests of what a mapping may state.
    fn mapping(template: &str, entities: Value, concepts: Value) -> TermMap {
        let doc = serde_json::json!({
            "BIDSVersion": "1.11.1",
            "BIDSMapVersion": "0.1.0",
            "Mappings": [{ "Template": template, "Entities": entities, "Concepts": concepts }]
        });
        let file: TermMapFile = serde_json::from_value(doc).expect("built well-formed");
        TermMap::from_file(file).expect("template is a valid regex")
    }

    /// HCP separates a surface's fields with dots, so the filename rule takes most of the name
    /// for the extension. A template that captures `extension` says where it starts.
    #[rstest]
    #[case::captured(
        r"(?P<sub>[0-9]+)\.[LR]\.white\.32k(?P<extension>\.surf\.gii)",
        ".surf.gii"
    )]
    #[case::not_captured(
        r"(?P<sub>[0-9]+)\.[LR]\.white\.32k\.surf\.gii",
        ".L.white.32k.surf.gii"
    )]
    // An optional group that takes no part in the match states nothing.
    #[case::group_not_in_the_match(
        r"(?P<sub>[0-9]+)\.[LR]\.white\.32k\.surf(?:\.gii|(?P<extension>\.gz))",
        ".L.white.32k.surf.gii"
    )]
    fn an_extension_starts_where_the_template_says(#[case] template: &str, #[case] expected: &str) {
        let map = mapping(template, serde_json::json!({}), serde_json::json!({}));

        let facts = map.classify("01.L.white.32k.surf.gii").expect("match");

        assert_eq!(facts.extension.as_deref(), Some(expected));
        // It is not an entity: `extension` is one of the three names that fill a field.
        assert_eq!(facts.entities.keys().collect::<Vec<_>>(), ["sub"]);
    }

    /// `Concepts` is where BEP-043 puts a literal datatype and suffix, so they win over a capture
    /// of the same name, as a literal entity wins over a captured one.
    #[rstest]
    #[case::captured(serde_json::json!({}), "func", "bold")]
    #[case::stated(serde_json::json!({ "datatype": "dwi", "suffix": "sbref" }), "dwi", "sbref")]
    fn a_captured_datatype_and_suffix_give_way_to_literal_concepts(
        #[case] concepts: Value,
        #[case] datatype: &str,
        #[case] suffix: &str,
    ) {
        let template = r"(?P<datatype>func)/(?P<suffix>bold)\.nii";
        let map = mapping(template, serde_json::json!({}), concepts);

        let facts = map.classify("func/bold.nii").expect("match");

        assert_eq!(
            (facts.datatype.as_deref(), facts.suffix.as_deref()),
            (Some(datatype), Some(suffix))
        );
        assert!(facts.entities.is_empty(), "{:?}", facts.entities);
    }

    #[test]
    fn malformed_term_map_is_rejected() {
        // A mapping missing the required `Template`.
        let doc = serde_json::json!({
            "BIDSVersion": "1.11.1", "BIDSMapVersion": "0.1.0",
            "Mappings": [ { "Concepts": { "datatype": "anat" } } ]
        });
        assert!(!validate_term_map(&doc).is_empty());
    }

    /// The three ways a FreeSurfer subject directory can be named, each yielding the same
    /// `aseg.stats` classification.
    #[rstest]
    #[case::bids_subject_and_session("sub-01_ses-1/stats/aseg.stats", "01", Some("1"))]
    #[case::bids_subject_only("sub-02/stats/aseg.stats", "02", None)]
    // A bare label, which is what `recon-all` writes when nobody imposes BIDS naming.
    #[case::bare_label("03/stats/aseg.stats", "03", None)]
    fn pcre_collapses_all_subject_dir_forms(
        #[case] path: &str,
        #[case] sub: &str,
        #[case] ses: Option<&str>,
    ) {
        let f = fs()
            .classify(path)
            .unwrap_or_else(|| panic!("no match: {path}"));

        assert_eq!(
            (
                f.get("sub"),
                f.get("ses"),
                f.get("seg"),
                f.suffix.as_deref()
            ),
            (Some(sub), ses, Some("aseg"), Some("segstats"))
        );
    }

    /// `parc` is captured — its value *is* the filename token — while `hemi` is declared, because
    /// FreeSurfer spells a hemisphere `lh`/`rh` and BIDS spells it `L`/`R`. A capture group can
    /// only yield the text it matched, so the two hemispheres get a mapping each and the label is
    /// stated rather than read off the path.
    #[rstest]
    #[case("sub-01_ses-1/stats/lh.aparc.a2009s.stats", "L")]
    #[case("sub-01_ses-1/stats/rh.aparc.a2009s.stats", "R")]
    fn aparc_declares_a_bids_hemisphere_and_captures_the_parcellation(
        #[case] path: &str,
        #[case] hemi: &str,
    ) {
        let f = fs().classify(path).expect("match");

        assert_eq!(
            (f.get("hemi"), f.get("parc"), f.suffix.as_deref()),
            (Some(hemi), Some("aparc.a2009s"), Some("parcstats"))
        );
    }

    /// The nine `surf/` basenames BEP-011 has a term for project it, which is what lets one
    /// `WHERE suffix = 'thickness'` reach both this tree and an fMRIPrep
    /// `_hemi-L_thickness.shape.gii`. FreeSurfer names these positionally, so the mapping
    /// declares the suffix rather than capturing it — the filename carries no BIDS suffix to
    /// parse (ADR 0002, *Vocabulary is not identity*).
    #[rstest]
    #[case("bert/surf/lh.thickness", "thickness")]
    #[case("bert/surf/rh.curv", "curv")]
    #[case("bert/surf/lh.sulc", "sulc")]
    #[case("bert/surf/rh.area", "area")]
    #[case("bert/surf/lh.white", "white")]
    #[case("bert/surf/rh.pial", "pial")]
    #[case("bert/surf/lh.inflated", "inflated")]
    #[case("bert/surf/rh.sphere", "sphere")]
    #[case("bert/surf/lh.smoothwm", "smoothwm")]
    fn a_surface_measure_projects_its_bep011_suffix(#[case] path: &str, #[case] expected: &str) {
        let f = fs().classify(path).expect("match");

        assert_eq!(f.suffix.as_deref(), Some(expected), "{path}");
    }

    /// The other side of the same mapping, and the one that is easy to get wrong. `recon-all`
    /// writes ~90 files into `surf/`, and only the nine above have a BIDS term: the rest are
    /// intermediates (`.nofix`, `.preaparc`), curvature derivatives (`?h.smoothwm.K1.crv`),
    /// registered forms (`?h.sphere.reg`) and variants measured against another surface
    /// (`?h.area.pial`). Every one of them shares a prefix with a mapped name, so an unanchored
    /// or prefix-matching template would claim it and put a wrong suffix in the catalog. They
    /// must keep falling through to the `surf/[lr]h\.[^/]+` catch-all, which states a datatype
    /// and no suffix — recognized, cataloged, and honestly unnamed.
    ///
    /// Every case here is a real filename from
    /// `third_party/bids-examples/ieeg_epilepsy_ecog/derivatives/freesurfer/sub-ecog01_ses-preimp/surf/`.
    #[rstest]
    #[case::registered_sphere("bert/surf/lh.sphere.reg")]
    #[case::curvature_derivative("bert/surf/lh.smoothwm.K1.crv")]
    #[case::area_on_another_surface("bert/surf/rh.area.pial")]
    #[case::curv_on_another_surface("bert/surf/lh.curv.pial")]
    #[case::averaged_curv("bert/surf/rh.avg_curv")]
    #[case::unfixed_intermediate("bert/surf/lh.inflated.nofix")]
    #[case::preaparc_intermediate("bert/surf/rh.white.preaparc")]
    #[case::pial_variant("bert/surf/lh.pial.T1")]
    #[case::area_midway("bert/surf/rh.area.mid")]
    fn a_surface_file_with_no_bep011_term_projects_no_suffix(#[case] path: &str) {
        let f = fs().classify(path).expect("recognized by the catch-all");

        assert_eq!(f.suffix, None, "{path}");
    }

    /// The projected label is never the filename token, for any of the five hemisphere-keyed
    /// mappings. `lh` in a `hemi` column would join with nothing a BIDS-named producer wrote.
    #[rstest]
    #[case("bert/stats/lh.curv.stats", "L")]
    #[case("bert/label/rh.aparc.annot", "R")]
    #[case("bert/label/lh.cortex.label", "L")]
    #[case("bert/surf/rh.thickness", "R")]
    fn a_hemisphere_projects_the_bids_label_not_the_freesurfer_token(
        #[case] path: &str,
        #[case] expected: &str,
    ) {
        let f = fs().classify(path).expect("match");

        assert_eq!(f.get("hemi"), Some(expected), "{path}");
    }

    /// The volumetric segmentations are the ones downstream code actually reaches for
    /// (`wmparc.mgz` above all), so they carry `seg` rather than being swallowed by the
    /// `mri/*.mgz` catch-all — which binds no entity and left consumers string-matching
    /// the path. Order matters: `RegexSet` yields the lowest matching index, so the
    /// specific mapping must precede the catch-all.
    #[rstest]
    #[case("sub-10113_ses-V1/mri/wmparc.mgz", "wmparc")]
    #[case("bert/mri/aseg.mgz", "aseg")]
    #[case("bert/mri/aparc+aseg.mgz", "aparc+aseg")]
    #[case("bert/mri/aparc.a2009s+aseg.mgz", "aparc.a2009s+aseg")]
    #[case("bert/mri/aparc.DKTatlas+aseg.mgz", "aparc.DKTatlas+aseg")]
    fn volumetric_segmentations_carry_seg(#[case] path: &str, #[case] seg: &str) {
        let f = fs()
            .classify(path)
            .unwrap_or_else(|| panic!("no match: {path}"));

        assert_eq!(
            (f.get("seg"), f.suffix.as_deref(), f.datatype.as_deref()),
            (Some(seg), Some("dseg"), Some("anat")),
            "{path}"
        );
    }

    /// ...and the catch-all still claims every other volume, so adding the specific
    /// mapping above it cannot make a file stop being recognized.
    #[rstest]
    #[case("bert/mri/T1.mgz")]
    #[case("bert/mri/brainmask.mgz")]
    #[case("bert/mri/orig.mgz")]
    fn other_volumes_still_match_the_catch_all(#[case] path: &str) {
        let f = fs()
            .classify(path)
            .unwrap_or_else(|| panic!("no match: {path}"));

        assert_eq!(
            (f.datatype.as_deref(), f.get("seg")),
            (Some("anat"), None),
            "{path}"
        );
    }

    #[test]
    fn unrelated_path_is_none() {
        assert!(
            fs().classify("sub-01/func/sub-01_task-rest_bold.nii.gz")
                .is_none()
        );
    }

    /// The three subject-dir forms the FreeSurfer templates admit, recognized at the depth
    /// `classify` already handles.
    #[rstest]
    #[case::leading_slash("/sub-01/stats/aseg.stats")]
    #[case::sessionless("sub-02/stats/lh.aparc.stats")]
    #[case::bare_label("bert/surf/lh.thickness")]
    fn recognition_covers_every_subject_dir_form(#[case] path: &str) {
        assert!(fs().recognizes_under(path), "{path}");
    }

    /// The `/`-suffix walk, which is the whole reason recognition is not just `classify`:
    /// anchoring makes `classify` refuse this path outright, and a nested `recon-all` tree is
    /// still the producer's output (ADR 0002 §7).
    #[test]
    fn recognition_reaches_a_nested_derivative_path() {
        let nested = "/derivatives/fmriprep/sourcedata/freesurfer/sub-01_ses-1/stats/aseg.stats";

        let recognized = fs().recognizes_under(nested);

        assert!(
            recognized,
            "classify alone gives {:?}",
            fs().classify(nested)
        );
    }

    /// Relaxing the anchor must not make recognition total: an ordinary BIDS file is *not* this
    /// producer's, and suppressing `NotIncluded` for it would hide a real validator finding.
    #[test]
    fn recognition_does_not_claim_an_ordinary_bids_file() {
        assert!(!fs().recognizes_under("/sub-01/func/sub-01_task-rest_bold.nii.gz"));
    }

    #[test]
    fn no_term_map_recognizes_nothing() {
        assert!(!any_recognizes_under(&[], "/sub-01/stats/aseg.stats"));
    }

    /// A census over a real `recon-all` subject established that the specific mappings above
    /// reach about a third of the tree; the rest is whole subtrees, not edge cases. Anything
    /// this map leaves unclassified is invisible to concept queries *and* raises `NotIncluded`
    /// in `bids-validator-rs` (which asks [`any_recognizes_under`]), so recognition — not
    /// projection — is what a subtree catch-all is for. One path per subtree that was missed,
    /// so a narrowing shows up here rather than on a user's tree.
    #[rstest]
    // label/: only *.ctab and ?h.*.annot were covered, and .label is the bulk of it.
    #[case("bert/label/lh.cortex.label")]
    #[case("bert/label/lh.BA1_exvivo.thresh.label")]
    #[case("bert/label/aparc.annot.ctab")]
    // stats/: the parc alternation named aparc*/BA_exvivo* only.
    #[case("bert/stats/sclimbic.stats")]
    #[case("bert/stats/lh.curv.stats")]
    #[case("bert/stats/synthseg.vol.csv")]
    // mri/: both mappings required a direct child ending in .mgz.
    #[case("bert/mri/orig/001.mgz")]
    #[case("bert/mri/transforms/talairach.xfm")]
    #[case("bert/mri/transforms/synthmorph.mni305/log/run.log")]
    #[case("bert/mri/samseg/samseg.fs.stats")]
    #[case("bert/mri/wm1.txt")]
    // surf/: the mapping required a ?h. prefix.
    #[case("bert/surf/autodet.gw.stats.lh.dat")]
    // Bookkeeping subtrees, recognized but projecting nothing.
    #[case("bert/scripts/recon-all.log")]
    #[case("bert/scripts/log/label-cortex.lh.log")]
    #[case("bert/touch/wmsegment.touch")]
    #[case("bert/tmp/filled.edits.txt")]
    #[case("bert/trash/anything")]
    #[case("bert/README.txt")]
    // The mirrored-hemisphere subtree, whose data half is cataloged like the top-level one
    // and whose bookkeeping half is only recognized.
    #[case("bert/xhemi/surf/lh.area")]
    #[case("bert/xhemi/mri/transforms/talairach.xfm")]
    #[case("bert/xhemi/label/lh.aparc.annot")]
    #[case("bert/xhemi/scripts/recon-all.done")]
    #[case("bert/xhemi/touch/talairach.touch")]
    fn every_recon_all_subtree_is_recognized(#[case] path: &str) {
        let f = fs()
            .classify(path)
            .unwrap_or_else(|| panic!("unrecognized: {path}"));

        // The subject must survive every mapping: it is what `scans.sub` projects from,
        // and what the participants stub is synthesized from.
        assert_eq!(f.get("sub"), Some("bert"), "{path}");
    }

    /// A catch-all states `datatype` but never `suffix`, because `suffix` is what the
    /// ingestion fragment dispatches a *reader* on (`data/ingestion/freesurfer.json` routes
    /// `segstats`/`parcstats` to `fs_stats`). Claiming `segstats` for every `stats/*.stats`
    /// would send files like `sclimbic.stats` through that reader into `freesurfer_aseg` with
    /// no `seg` to tell them apart. Recognition is the catch-all's job; reading more stats
    /// families needs a `seg` capture per family and is tracked separately.
    #[rstest]
    #[case("bert/stats/sclimbic.stats")]
    #[case("bert/stats/qa.stats")]
    #[case("bert/stats/lh.curv.stats")]
    #[case("bert/label/lh.cortex.label")]
    #[case("bert/mri/wm1.txt")]
    #[case("bert/surf/autodet.gw.stats.lh.dat")]
    fn catch_alls_claim_no_suffix_so_no_reader_is_dispatched(#[case] path: &str) {
        let f = fs().classify(path).expect(path);

        assert_eq!(
            (f.datatype.as_deref(), f.suffix.as_deref()),
            (Some("anat"), None),
            "{path}"
        );
    }

    /// A real `SUBJECTS_DIR` holds FreeSurfer's shipped template subjects beside the study's
    /// own — `fsaverage` and friends. They look exactly like a subject directory, so the
    /// subject-capturing mappings would bind `sub = "fsaverage"`, catalog the template as study
    /// data and mint a participant for it. The regex crate has no lookaround, so an earlier
    /// mapping claims them instead: recognized (no validator noise) with nothing projected.
    #[rstest]
    #[case("fsaverage/label/lh.PALS_B12_Brodmann.annot")]
    #[case("fsaverage/mri/aseg.mgz")]
    #[case("fsaverage5/surf/lh.white")]
    #[case("fsaverage_sym/stats/aseg.stats")]
    #[case("cvs_avg35_inMNI152/mri/norm.mgz")]
    #[case("lh.EC_average/mri/T1.mgz")]
    fn template_subjects_are_recognized_but_not_participants(#[case] path: &str) {
        let f = fs()
            .classify(path)
            .unwrap_or_else(|| panic!("unrecognized: {path}"));

        assert_eq!(
            (f.get("sub"), f.datatype.as_deref(), f.suffix.as_deref()),
            (None, None, None),
            "{path}"
        );
    }

    /// ...and a study subject whose label merely starts with the same letters is unaffected,
    /// which is what keeps the template mappings from being a blunt prefix match.
    #[test]
    fn a_subject_named_like_a_template_is_still_a_subject() {
        let real = fs()
            .classify("fsaverageStudy01/mri/aseg.mgz")
            .expect("subject");

        assert_eq!(real.get("sub"), Some("fsaverageStudy01"));
    }

    /// The subtree catch-alls must not claim concepts they cannot know. A log or a touch file
    /// is not anatomical data, so it is recognized with nothing projected — the distinction
    /// ADR 0002 draws for catch-alls.
    #[rstest]
    #[case("bert/scripts/recon-all.log")]
    #[case("bert/touch/wmsegment.touch")]
    #[case("bert/xhemi/scripts/recon-all.done")]
    #[case("bert/README.txt")]
    fn bookkeeping_subtrees_project_no_concepts(#[case] path: &str) {
        let f = fs().classify(path).expect(path);

        assert_eq!(
            (f.datatype.as_deref(), f.suffix.as_deref()),
            (None, None),
            "{path}"
        );
    }

    /// ...while `xhemi`'s data half is anat, like the top-level tree it mirrors.
    #[rstest]
    #[case("bert/xhemi/surf/lh.area")]
    #[case("bert/xhemi/mri/aparc+aseg.mgz")]
    fn the_mirrored_hemisphere_data_half_is_anat(#[case] path: &str) {
        let f = fs().classify(path).expect(path);

        assert_eq!(f.datatype.as_deref(), Some("anat"), "{path}");
    }

    /// Adding the catch-alls must not shadow the mappings that carry concepts. `RegexSet`
    /// yields the lowest matching index, so this pins the ordering the file depends on.
    #[test]
    fn specific_mappings_still_win_over_the_new_catch_alls() {
        let tm = fs();
        let seg = tm.classify("bert/stats/aseg.stats").expect("aseg");
        assert_eq!(seg.get("seg"), Some("aseg"));
        assert_eq!(seg.suffix.as_deref(), Some("segstats"));

        let parc = tm.classify("bert/stats/lh.aparc.stats").expect("aparc");
        assert_eq!(parc.get("parc"), Some("aparc"));
        assert_eq!(parc.suffix.as_deref(), Some("parcstats"));

        let dseg = tm.classify("bert/mri/wmparc.mgz").expect("wmparc");
        assert_eq!(dseg.get("seg"), Some("wmparc"));
        assert_eq!(dseg.suffix.as_deref(), Some("dseg"));

        let ctab = tm.classify("bert/label/aparc.annot.ctab").expect("ctab");
        assert_eq!(ctab.suffix.as_deref(), Some("fslabels"));

        // A hemisphere surface keeps `hemi` and its `anat` datatype rather than falling to
        // the `surf/` catch-all. The label is the BIDS one, not the `lh` in the path.
        let surf = tm.classify("bert/surf/lh.thickness").expect("surf");
        assert_eq!(
            (surf.get("hemi"), surf.datatype.as_deref()),
            (Some("L"), Some("anat"))
        );
    }

    /// The set drives DDL (which concept columns consult the projection), so it must
    /// cover literal `Entities`, named capture groups, and `Concepts` alike — and
    /// stay tight, since every member costs a `COALESCE` on read.
    ///
    /// The exact set is what encodes two rules that are easy to get wrong. `extension` is
    /// absent because no template of this map captures it: it comes off the filename then, so
    /// wrapping it would buy nothing and cost a COALESCE per row. And the members are `sub`/`ses`, not
    /// `subject`/`session` — capture groups use BEP-043's long forms, while the DDL needs the
    /// BIDS short keys, so the aliasing has to happen before a concept lands here.
    #[test]
    fn projectable_concepts_span_every_source() {
        let got = fs().projectable_concepts();
        let want: std::collections::BTreeSet<String> =
            ["datatype", "hemi", "parc", "seg", "ses", "sub", "suffix"]
                .iter()
                .map(|s| s.to_string())
                .collect();
        assert_eq!(got, want);
    }

    /// `feat`'s counterpart, pinned because this map is the one whose tree names things BIDS
    /// has no word for. Every member here is an entity BIDS or the derivative ecosystem
    /// already uses, which is why `overlays/feat.json` declares only `from`/`to`/`mode`.
    ///
    /// The set is where an invented entity would first show: a capture group named for a FIX
    /// rater or training set widens it, earns a `COALESCE` on every `all_files` read, and then
    /// resolves against a column no schema emits — so the value reads NULL with nothing
    /// logged. FSL's own names for those two are not BIDS labels anyway (`HCP25_hp2000`), so
    /// they stay in the filename and `desc` carries `auto`/`manual` instead.
    #[test]
    fn feat_projects_only_entities_bids_already_has() {
        let got = feat().projectable_concepts();
        let want: std::collections::BTreeSet<String> = [
            "datatype", "desc", "from", "mode", "run", "seg", "ses", "sub", "suffix", "task", "to",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(got, want);
    }

    /// A file's labels on one line: `datatype suffix extension entity=label …`, with `-` for one
    /// that the file does not have.
    fn labels(map: &TermMap, path: &str) -> String {
        let facts = map
            .classify(path)
            .unwrap_or_else(|| panic!("unrecognized: {path}"));
        [&facts.datatype, &facts.suffix, &facts.extension]
            .map(|label| label.as_deref().unwrap_or("-").to_string())
            .into_iter()
            .chain(facts.entities.iter().map(|(k, v)| format!("{k}={v}")))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// BIDS allows a `+` in a label. A template that ends one there misses the file or, where
    /// anything can follow, gives it the label of another.
    #[rstest]
    #[case::feat(
        feat(),
        "sub-A+B_ses-1+2_task-stroop+whitebg_run-1.feat/mask.nii.gz",
        "func mask .nii.gz desc=brain run=1 ses=1+2 sub=A+B task=stroop+whitebg"
    )]
    #[case::freesurfer(
        fs(),
        "sub-A+B_ses-1+2/stats/aseg.stats",
        "anat segstats .stats seg=aseg ses=1+2 sub=A+B"
    )]
    #[case::hcp(
        hcp(),
        "A+B_V1_MR/MNINonLinear/fsaverage_LR32k/A+B_V1_MR.L.atlasroi.32k_fs_LR.shape.gii",
        "anat mask .shape.gii den=32k desc=cortex hemi=L ses=V1 space=fsLR sub=A+B"
    )]
    fn a_label_keeps_its_plus(#[case] map: TermMap, #[case] path: &str, #[case] expected: &str) {
        assert_eq!(labels(&map, path), expected);
    }

    /// FEAT adds a `+` to the name of a folder that exists already. It is not a part of the run.
    #[test]
    fn a_run_ends_before_the_plus_of_feat() {
        let path = "sub-01_task-rest_run-01+.feat/mask.nii.gz";

        let got = labels(&feat(), path);

        assert_eq!(got, "func mask .nii.gz desc=brain run=01 sub=01 task=rest");
    }

    /// Every template spells the labels out, so a new one can lack the `+`. A run is an index,
    /// which has none.
    #[test]
    fn templates_allow_a_plus_in_every_label_and_in_no_run() {
        let wrong: Vec<String> = BUNDLED_TERM_MAP_NAMES
            .iter()
            .flat_map(|name| bundled_term_map(name).expect("bundled").mappings)
            .map(|mapping| mapping.spec.template)
            .filter(|template| {
                // What FIX has before `.txt` is not a label either.
                let labels = template
                    .replace("(?P<run>[0-9A-Za-z]+)", "")
                    .replace(r"[0-9A-Za-z]+\.txt", "");
                labels.contains("[0-9A-Za-z]+") || labels.contains("(?P<run>[0-9A-Za-z+]+)")
            })
            .collect();

        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The folder names a run: its task, its number, its phase-encoding direction and, for a 7T
    /// run, its scanner. Young Adult 3T, Young Adult 7T, Aging and Development each do it their
    /// own way, and a volume's grid follows from which of them it is.
    #[rstest]
    #[case::rest(
        "000001/MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR.nii.gz",
        "func bold .nii.gz desc=preproc dir=LR res=2 run=1 space=MNI152NLin6Asym sub=000001 task=rest"
    )]
    #[case::rest_cleaned(
        "000001/MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR_hp2000_clean.nii.gz",
        "func bold .nii.gz desc=hp2000clean dir=LR res=2 run=1 space=MNI152NLin6Asym sub=000001 task=rest"
    )]
    #[case::task(
        "000001/MNINonLinear/Results/tfMRI_WM_RL/tfMRI_WM_RL.nii.gz",
        "func bold .nii.gz desc=preproc dir=RL res=2 space=MNI152NLin6Asym sub=000001 task=WM"
    )]
    #[case::reference_image(
        "000001/MNINonLinear/Results/tfMRI_WM_RL/tfMRI_WM_RL_SBRef.nii.gz",
        "func sbref .nii.gz dir=RL res=2 space=MNI152NLin6Asym sub=000001 task=WM"
    )]
    // fMRIPrep writes this mask as well, as `desc-goodvoxels_mask`.
    #[case::surface_mapping_mask(
        "000001/MNINonLinear/Results/tfMRI_WM_RL/RibbonVolumeToSurfaceMapping/goodvoxels.nii.gz",
        "func mask .nii.gz desc=goodvoxels dir=RL res=2 space=MNI152NLin6Asym sub=000001 task=WM"
    )]
    #[case::surface_mapping_mask_of_rest(
        "HCA0000001_V1_MR/MNINonLinear/Results/rfMRI_REST2_PA/RibbonVolumeToSurfaceMapping/goodvoxels.nii.gz",
        "func mask .nii.gz desc=goodvoxels dir=PA res=2 run=2 ses=V1 space=MNI152NLin6Asym sub=HCA0000001 task=rest"
    )]
    #[case::surface_mapping_mask_7t(
        "000001/MNINonLinear/Results/tfMRI_MOVIE1_7T_AP/RibbonVolumeToSurfaceMapping/goodvoxels.nii.gz",
        "func mask .nii.gz acq=7T desc=goodvoxels dir=AP res=1p6 run=1 space=MNI152NLin6Asym sub=000001 task=MOVIE"
    )]
    #[case::surface_mapping_mask_of_rest_7t(
        "000001/MNINonLinear/Results/rfMRI_REST2_7T_AP/RibbonVolumeToSurfaceMapping/goodvoxels.nii.gz",
        "func mask .nii.gz acq=7T desc=goodvoxels dir=AP res=1p6 run=2 space=MNI152NLin6Asym sub=000001 task=rest"
    )]
    #[case::rest_7t(
        "000001/MNINonLinear/Results/rfMRI_REST2_7T_AP/rfMRI_REST2_7T_AP.nii.gz",
        "func bold .nii.gz acq=7T desc=preproc dir=AP res=1p6 run=2 space=MNI152NLin6Asym sub=000001 task=rest"
    )]
    #[case::movie_7t(
        "000001/MNINonLinear/Results/tfMRI_MOVIE1_7T_AP/tfMRI_MOVIE1_7T_AP.nii.gz",
        "func bold .nii.gz acq=7T desc=preproc dir=AP res=1p6 run=1 space=MNI152NLin6Asym sub=000001 task=MOVIE"
    )]
    #[case::retinotopy_7t(
        "000001/MNINonLinear/Results/tfMRI_RETCCW_7T_AP/tfMRI_RETCCW_7T_AP_SBRef.nii.gz",
        "func sbref .nii.gz acq=7T dir=AP res=1p6 space=MNI152NLin6Asym sub=000001 task=RETCCW"
    )]
    #[case::aging_rest(
        "HCA0000001_V1_MR/MNINonLinear/Results/rfMRI_REST2_PA/rfMRI_REST2_PA_hp0_clean.nii.gz",
        "func bold .nii.gz desc=hp0clean dir=PA res=2 run=2 ses=V1 space=MNI152NLin6Asym sub=HCA0000001 task=rest"
    )]
    #[case::development_task(
        "HCD0000001_V1_MR/MNINonLinear/Results/tfMRI_GUESSING_AP/tfMRI_GUESSING_AP.nii.gz",
        "func bold .nii.gz desc=preproc dir=AP res=2 ses=V1 space=MNI152NLin6Asym sub=HCD0000001 task=GUESSING"
    )]
    // Several runs in one file have neither a number nor a direction, and tasks joined to rest
    // have no one task either.
    #[case::every_rest_run(
        "HCA0000001_V1_MR/MNINonLinear/Results/rfMRI_REST/rfMRI_REST_hp0_clean.nii.gz",
        "func bold .nii.gz desc=hp0clean res=2 ses=V1 space=MNI152NLin6Asym sub=HCA0000001 task=rest"
    )]
    #[case::every_run(
        "HCA0000001_V1_MR/MNINonLinear/Results/fMRI_CONCAT_ALL/fMRI_CONCAT_ALL_hp0_clean.nii.gz",
        "func bold .nii.gz desc=hp0clean res=2 ses=V1 space=MNI152NLin6Asym sub=HCA0000001"
    )]
    fn hcp_labels_a_run_by_its_folder(#[case] path: &str, #[case] expected: &str) {
        assert_eq!(labels(&hcp(), path), expected);
    }

    /// Surfaces and volume in one file. The 1.6 mm files of 7T runs are on the 170k grid, whose
    /// name has a dot in it, so those templates capture the extension.
    #[rstest]
    #[case::folding_aligned(
        "000001/MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR_Atlas.dtseries.nii",
        "func bold .dtseries.nii den=91k dir=LR run=1 space=fsLR sub=000001 task=rest"
    )]
    #[case::area_aligned(
        "000001/MNINonLinear/Results/tfMRI_WM_RL/tfMRI_WM_RL_Atlas_MSMAll.dtseries.nii",
        "func bold .dtseries.nii den=91k desc=MSMAll dir=RL space=fsLR sub=000001 task=WM"
    )]
    #[case::cleaned(
        "000001/MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR_Atlas_hp2000_clean.dtseries.nii",
        "func bold .dtseries.nii den=91k desc=hp2000clean dir=LR run=1 space=fsLR sub=000001 task=rest"
    )]
    #[case::cleaned_and_area_aligned(
        "000001/MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR_Atlas_MSMAll_hp2000_clean.dtseries.nii",
        "func bold .dtseries.nii den=91k desc=MSMAllhp2000clean dir=LR run=1 space=fsLR sub=000001 task=rest"
    )]
    #[case::fine_grid(
        "000001/MNINonLinear/Results/tfMRI_MOVIE1_7T_AP/tfMRI_MOVIE1_7T_AP_Atlas_1.6mm_MSMAll_hp2000_clean.dtseries.nii",
        "func bold .dtseries.nii acq=7T den=170k desc=MSMAllhp2000clean dir=AP run=1 space=fsLR sub=000001 task=MOVIE"
    )]
    #[case::aging(
        "HCA0000001_V1_MR/MNINonLinear/Results/tfMRI_CARIT_PA/tfMRI_CARIT_PA_Atlas_MSMAll_hp0_clean.dtseries.nii",
        "func bold .dtseries.nii den=91k desc=MSMAllhp0clean dir=PA ses=V1 space=fsLR sub=HCA0000001 task=CARIT"
    )]
    #[case::mean_map(
        "HCD0000001_V1_MR/MNINonLinear/Results/rfMRI_REST1_AP/rfMRI_REST1_AP_Atlas_mean.dscalar.nii",
        "func boldref .dscalar.nii den=91k desc=mean dir=AP run=1 ses=V1 space=fsLR sub=HCD0000001 task=rest"
    )]
    #[case::native_surface(
        "000001/MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR.L.native.func.gii",
        "func bold .func.gii dir=LR hemi=L run=1 space=fsnative sub=000001 task=rest"
    )]
    fn hcp_labels_a_surface_run_by_its_grid_and_cleaning(
        #[case] path: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(labels(&hcp(), path), expected);
    }

    /// Every run folder holds both images of its field map, and they differ in direction. A
    /// folder's `dir` is the run's, so it is not theirs: the first of the pair is always the one
    /// with the negative direction.
    #[rstest]
    #[case("rfMRI_REST1_LR/PhaseOne_gdc_dc.nii.gz", "LR")]
    #[case("rfMRI_REST1_LR/PhaseTwo_gdc_dc.nii.gz", "RL")]
    #[case("rfMRI_REST1_RL/PhaseOne_gdc_dc.nii.gz", "LR")]
    #[case("tfMRI_WM_RL/PhaseTwo_gdc_dc.nii.gz", "RL")]
    #[case("tfMRI_MOVIE2_7T_PA/tfMRI_MOVIE2_7T_PA_PhaseOne_gdc_dc.nii.gz", "AP")]
    #[case("rfMRI_REST2_7T_AP/rfMRI_REST2_7T_AP_PhaseTwo_gdc_dc.nii.gz", "PA")]
    #[case("rfMRI_REST1_PA/rfMRI_REST1_PA_PhaseOne_gdc_dc.nii.gz", "AP")]
    fn hcp_labels_a_field_map_with_its_own_direction(#[case] path: &str, #[case] dir: &str) {
        let facts = hcp()
            .classify(&format!("000001/MNINonLinear/Results/{path}"))
            .expect("recognized");

        assert_eq!(
            (
                facts.datatype.as_deref(),
                facts.suffix.as_deref(),
                facts.get("dir")
            ),
            (Some("fmap"), Some("epi"), Some(dir)),
            "{path}"
        );
    }

    /// The text files that the ingestion rules read, with some that look like them. The rules go
    /// by path and suffix, so a wrong suffix here is a file that is not read, or one that should
    /// not be.
    #[rstest]
    #[case::motion(
        "000001/MNINonLinear/Results/tfMRI_WM_LR/Movement_Regressors.txt",
        "func timeseries .txt desc=motion dir=LR sub=000001 task=WM"
    )]
    #[case::motion_detrended(
        "000001/MNINonLinear/Results/tfMRI_WM_LR/Movement_Regressors_dt.txt",
        "func timeseries .txt desc=dt dir=LR sub=000001 task=WM"
    )]
    #[case::displacement(
        "000001/MNINonLinear/Results/tfMRI_WM_LR/Movement_RelativeRMS.txt",
        "func timeseries .txt desc=RelativeRMS dir=LR sub=000001 task=WM"
    )]
    // One number for the whole run, so it is not a time series.
    #[case::mean_displacement(
        "000001/MNINonLinear/Results/tfMRI_WM_LR/Movement_RelativeRMS_mean.txt",
        "func - .txt dir=LR sub=000001 task=WM"
    )]
    #[case::tissue_signal(
        "000001/MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR_CSF.txt",
        "func timeseries .txt desc=CSF dir=LR run=1 sub=000001 task=rest"
    )]
    #[case::events(
        "000001/MNINonLinear/Results/tfMRI_WM_LR/EVs/0bk_body.txt",
        "func events .txt dir=LR sub=000001 task=WM"
    )]
    #[case::scanner_sync(
        "000001/MNINonLinear/Results/tfMRI_WM_LR/EVs/Sync.txt",
        "func - .txt dir=LR sub=000001 task=WM"
    )]
    #[case::raw_events(
        "000001/unprocessed/3T/tfMRI_WM_LR/LINKED_DATA/EPRIME/EVs/0bk_body.txt",
        "func events .txt dir=LR sub=000001 task=WM"
    )]
    #[case::raw_events_in_development(
        "HCD0000001_V1_MR/unprocessed/tfMRI_CARIT_AP/LINKED_DATA/PSYCHOPY/EVs/go.txt",
        "func events .txt dir=AP ses=V1 sub=HCD0000001 task=CARIT"
    )]
    #[case::gradient_values(
        "000001/T1w/Diffusion/bvals",
        "dwi dwi - desc=preproc space=T1w sub=000001"
    )]
    #[case::gradient_directions_7t(
        "000001/T1w/Diffusion_7T/bvecs",
        "dwi dwi - acq=7T desc=preproc space=T1w sub=000001"
    )]
    #[case::raw_gradient_values(
        "000001/unprocessed/3T/Diffusion/000001_3T_DWI_dir95_LR.bval",
        "dwi dwi .bval acq=dir95 dir=LR sub=000001"
    )]
    fn hcp_labels_the_text_files_beside_a_run(#[case] path: &str, #[case] expected: &str) {
        assert_eq!(labels(&hcp(), path), expected);
    }

    /// `contrast` is the number that HCP gives the contrast, and `stat` is FSL's name for the
    /// map. `Contrasts.txt` has the same `task` and `desc` as the maps, which is how a query gets
    /// from a contrast's name to its files.
    #[rstest]
    #[case::names(
        "s2_level2_MSMAll.feat/Contrasts.txt",
        "func design .txt desc=s2MSMAll sub=000001 task=WM"
    )]
    #[case::effect(
        "s2_level2_MSMAll.feat/GrayordinatesStats/cope11.feat/cope1.dtseries.nii",
        "func statmap .dtseries.nii contrast=11 den=91k desc=s2MSMAll space=fsLR stat=cope sub=000001 task=WM"
    )]
    #[case::variance(
        "s4_level2.feat/GrayordinatesStats/cope3.feat/varcope1.dtseries.nii",
        "func statmap .dtseries.nii contrast=3 den=91k desc=s4 space=fsLR stat=varcope sub=000001 task=WM"
    )]
    #[case::residuals(
        "s2_level2.feat/GrayordinatesStats/cope3.feat/res4d.dtseries.nii",
        "func statmap .dtseries.nii contrast=3 den=91k desc=s2 space=fsLR stat=res4d sub=000001 task=WM"
    )]
    // A label has no underscores, so these two names lose theirs.
    #[case::degrees_of_freedom(
        "s2_level2.feat/GrayordinatesStats/cope3.feat/tdof_t1.dtseries.nii",
        "func statmap .dtseries.nii contrast=3 den=91k desc=s2 space=fsLR stat=tdoft sub=000001 task=WM"
    )]
    #[case::random_effects(
        "s2_level2.feat/GrayordinatesStats/cope3.feat/mean_random_effects_var1.dtseries.nii",
        "func statmap .dtseries.nii contrast=3 den=91k desc=s2 space=fsLR stat=meanrandomeffectsvar sub=000001 task=WM"
    )]
    #[case::mask(
        "s2_level2.feat/GrayordinatesStats/cope3.feat/mask.dtseries.nii",
        "func mask .dtseries.nii contrast=3 den=91k desc=s2 space=fsLR sub=000001 task=WM"
    )]
    #[case::every_z_map(
        "s2_level2_MSMAll.feat/000001_tfMRI_WM_level2_hp200_s2_MSMAll.dscalar.nii",
        "func statmap .dscalar.nii den=91k desc=s2MSMAll space=fsLR stat=zstat sub=000001 task=WM"
    )]
    #[case::volume(
        "s4_level2vol.feat/cope3.feat/stats/zstat1.nii.gz",
        "func statmap .nii.gz contrast=3 desc=s4 res=2 space=MNI152NLin6Asym stat=zstat sub=000001 task=WM"
    )]
    fn hcp_labels_a_second_level_map_by_contrast_and_statistic(
        #[case] file: &str,
        #[case] expected: &str,
    ) {
        let path = format!("000001/MNINonLinear/Results/tfMRI_WM/tfMRI_WM_hp200_{file}");

        assert_eq!(labels(&hcp(), &path), expected);
    }

    /// Images in the space of the subject's own T1w image have no `space`, as in fMRIPrep, unless
    /// they are of something else. What minimal preprocessing hands on is `desc=preproc`.
    #[rstest]
    #[case::own_space(
        "000001/T1w/T1w_acpc_dc_restore.nii.gz",
        "anat T1w .nii.gz desc=preproc sub=000001"
    )]
    #[case::own_space_other_image(
        "000001/T1w/T2w_acpc_dc_restore.nii.gz",
        "anat T2w .nii.gz desc=preproc sub=000001"
    )]
    #[case::own_space_brain(
        "000001/T1w/T1w_acpc_dc_restore_brain.nii.gz",
        "anat T1w .nii.gz desc=brain sub=000001"
    )]
    #[case::own_space_diffusion_grid(
        "000001/T1w/T1w_acpc_dc_restore_1.25.nii.gz",
        "anat T1w .nii.gz desc=preproc res=1p25 sub=000001"
    )]
    #[case::standard_space(
        "HCA0000001_V1_MR/MNINonLinear/T1w_restore.nii.gz",
        "anat T1w .nii.gz desc=preproc ses=V1 space=MNI152NLin6Asym sub=HCA0000001"
    )]
    #[case::standard_space_2mm(
        "000001/MNINonLinear/T1w_restore.2.nii.gz",
        "anat T1w .nii.gz desc=preproc res=2 space=MNI152NLin6Asym sub=000001"
    )]
    #[case::standard_space_fine(
        "000001/MNINonLinear/T2w_restore.1.60.nii.gz",
        "anat T2w .nii.gz desc=preproc res=1p6 space=MNI152NLin6Asym sub=000001"
    )]
    #[case::segmentation(
        "000001/MNINonLinear/aparc.a2009s+aseg.nii.gz",
        "anat dseg .nii.gz desc=aparca2009saseg seg=aparc.a2009s+aseg space=MNI152NLin6Asym sub=000001"
    )]
    #[case::subcortical_regions(
        "000001/MNINonLinear/ROIs/Atlas_ROIs.2.nii.gz",
        "anat dseg .nii.gz desc=AtlasROIs res=2 space=MNI152NLin6Asym sub=000001"
    )]
    #[case::tissue_mask(
        "000001/MNINonLinear/ROIs/CSFReg.2.nii.gz",
        "anat mask .nii.gz label=CSF res=2 space=MNI152NLin6Asym sub=000001"
    )]
    #[case::warp_to_standard_space(
        "000001/MNINonLinear/xfms/acpc_dc2standard.nii.gz",
        "anat xfm .nii.gz from=T1w mode=image sub=000001 to=MNI152NLin6Asym"
    )]
    #[case::warp_of_a_run(
        "000001/MNINonLinear/xfms/rfMRI_REST1_LR2standard.nii.gz",
        "func xfm .nii.gz dir=LR from=boldref mode=image run=1 sub=000001 task=rest to=MNI152NLin6Asym"
    )]
    #[case::diffusion(
        "000001/T1w/Diffusion/data.nii.gz",
        "dwi dwi .nii.gz desc=preproc space=T1w sub=000001"
    )]
    #[case::crossing_fibres(
        "000001/T1w/Diffusion.bedpostX/dyads2_thr0.05.nii.gz",
        "dwi - .nii.gz desc=bedpostx space=T1w sub=000001"
    )]
    fn hcp_labels_an_image_by_its_space(#[case] path: &str, #[case] expected: &str) {
        assert_eq!(labels(&hcp(), path), expected);
    }

    /// `space` is where the coordinates are and `den` is the mesh: the same 32k mesh comes in the
    /// subject's own space and in HCP's standard one. For a CIFTI file, `den` is the grid that goes
    /// with the mesh instead, as in fMRIPrep's files. Every one of these names has dots in it.
    #[rstest]
    #[case::own_mesh_and_space(
        "000001/T1w/Native/000001.L.white.native.surf.gii",
        "anat white .surf.gii hemi=L sub=000001"
    )]
    #[case::standard_mesh_in_own_space(
        "000001/T1w/fsaverage_LR32k/000001.R.pial.32k_fs_LR.surf.gii",
        "anat pial .surf.gii den=32k hemi=R space=T1w sub=000001"
    )]
    #[case::standard_mesh(
        "000001/MNINonLinear/fsaverage_LR32k/000001.L.midthickness.32k_fs_LR.surf.gii",
        "anat midthickness .surf.gii den=32k hemi=L space=fsLR sub=000001"
    )]
    #[case::fine_mesh(
        "000001/MNINonLinear/000001.L.very_inflated.164k_fs_LR.surf.gii",
        "anat vinflated .surf.gii den=164k hemi=L space=fsLR sub=000001"
    )]
    #[case::mesh_for_7t(
        "000001/MNINonLinear/fsaverage_LR59k/000001.L.inflated_1.6mm_MSMAll.59k_fs_LR.surf.gii",
        "anat inflated .surf.gii den=59k desc=MSMAll hemi=L space=fsLR sub=000001"
    )]
    #[case::registration_sphere(
        "HCA0000001_V1_MR/MNINonLinear/Native/HCA0000001_V1_MR.L.sphere.reg.reg_LR.native.surf.gii",
        "anat sphere .surf.gii desc=reg hemi=L ses=V1 space=fsLR sub=HCA0000001"
    )]
    #[case::thickness(
        "000001/MNINonLinear/fsaverage_LR32k/000001.thickness_MSMAll.32k_fs_LR.dscalar.nii",
        "anat thickness .dscalar.nii den=91k desc=MSMAll space=fsLR sub=000001"
    )]
    #[case::thickness_of_one_hemisphere(
        "000001/MNINonLinear/fsaverage_LR32k/000001.R.thickness.32k_fs_LR.shape.gii",
        "anat thickness .shape.gii den=32k hemi=R space=fsLR sub=000001"
    )]
    // No grid goes with this mesh.
    #[case::thickness_on_the_fine_mesh(
        "000001/MNINonLinear/000001.thickness.164k_fs_LR.dscalar.nii",
        "anat thickness .dscalar.nii den=164k space=fsLR sub=000001"
    )]
    #[case::area_in_own_space(
        "000001/T1w/fsaverage_LR32k/000001.midthickness_MSMAll_va.32k_fs_LR.dscalar.nii",
        "anat area .dscalar.nii den=91k desc=MSMAll space=T1w sub=000001"
    )]
    #[case::curvature_on_the_own_mesh(
        "000001/MNINonLinear/Native/000001.curvature.native.dscalar.nii",
        "anat curv .dscalar.nii sub=000001"
    )]
    #[case::myelin(
        "000001/MNINonLinear/fsaverage_LR32k/000001.MyelinMap_BC.32k_fs_LR.dscalar.nii",
        "anat T1wT2wratio .dscalar.nii den=91k desc=BC space=fsLR sub=000001"
    )]
    #[case::distortion(
        "000001/MNINonLinear/fsaverage_LR32k/000001.ArealDistortion_MSMSulc.32k_fs_LR.dscalar.nii",
        "anat distortion .dscalar.nii den=91k desc=ArealMSMSulc space=fsLR sub=000001"
    )]
    // Several measures of what one registration does. The suffix is the same for all of them.
    #[case::distortion_of_edges(
        "000001/MNINonLinear/fsaverage_LR59k/000001.EdgeDistortion_1.6mm_MSMAll.59k_fs_LR.dscalar.nii",
        "anat distortion .dscalar.nii den=170k desc=EdgeMSMAll space=fsLR sub=000001"
    )]
    #[case::strain(
        "HCA0000001_V1_MR/MNINonLinear/Native/HCA0000001_V1_MR.L.StrainR_MSMAll.native.shape.gii",
        "anat distortion .shape.gii desc=StrainRMSMAll hemi=L ses=V1 sub=HCA0000001"
    )]
    #[case::distortion_by_no_registration(
        "000001/MNINonLinear/Native/000001.SphericalDistortion.native.dscalar.nii",
        "anat distortion .dscalar.nii desc=Spherical sub=000001"
    )]
    #[case::distortion_by_no_registration_resampled(
        "000001/MNINonLinear/fsaverage_LR32k/000001.SphericalDistortion_MSMSulc.32k_fs_LR.dscalar.nii",
        "anat distortion .dscalar.nii den=91k desc=Spherical space=fsLR sub=000001"
    )]
    // Aging and Development have this map for both registrations.
    #[case::myelin_bias(
        "HCA0000001_V1_MR/MNINonLinear/fsaverage_LR32k/HCA0000001_V1_MR.BiasField_MSMSulc.32k_fs_LR.dscalar.nii",
        "anat - .dscalar.nii den=91k desc=BiasField ses=V1 space=fsLR sub=HCA0000001"
    )]
    #[case::myelin_bias_msmall(
        "HCA0000001_V1_MR/MNINonLinear/fsaverage_LR32k/HCA0000001_V1_MR.BiasField_MSMAll.32k_fs_LR.dscalar.nii",
        "anat - .dscalar.nii den=91k desc=BiasFieldMSMAll ses=V1 space=fsLR sub=HCA0000001"
    )]
    #[case::parcellation(
        "000001/MNINonLinear/fsaverage_LR32k/000001.aparc.a2009s.32k_fs_LR.dlabel.nii",
        "anat dseg .dlabel.nii den=91k parc=aparc.a2009s space=fsLR sub=000001"
    )]
    #[case::cortex_mask(
        "000001/MNINonLinear/fsaverage_LR32k/000001.L.atlasroi.32k_fs_LR.shape.gii",
        "anat mask .shape.gii den=32k desc=cortex hemi=L space=fsLR sub=000001"
    )]
    fn hcp_labels_a_surface_by_its_mesh_and_space(#[case] path: &str, #[case] expected: &str) {
        assert_eq!(labels(&hcp(), path), expected);
    }

    proptest! {
        // Each case has a name for every mapping. More of them only vary the optional parts.
        #![proptest_config(ProptestConfig { cases: 4, ..ProptestConfig::default() })]

        /// A map has the same labels in both of its formats, but for `den`, which is the grid of
        /// a CIFTI file.
        ///
        /// A capture can copy `32k` from a name and cannot make `91k` of it, so the two formats
        /// meet different mappings. This is what fails if one of those is changed without the
        /// other, or if a mapping for a new map leaves out the grids.
        #[test]
        fn hcp_labels_a_map_alike_in_both_formats_but_for_its_density(
            maps in crate::strategy::hcp_maps(),
        ) {
            static HCP: std::sync::LazyLock<TermMap> = std::sync::LazyLock::new(hcp);
            let labels_of = |path: &str| {
                let facts = HCP
                    .classify(path)
                    .expect("a template matches this path by construction");
                (facts.datatype, facts.suffix, facts.entities)
            };

            let unlike: Vec<_> = maps
                .iter()
                .filter(|(gifti, cifti, grid)| {
                    let mut expected = labels_of(gifti);
                    expected.2.insert("den".to_string(), grid.to_string());
                    labels_of(cifti) != expected
                })
                .collect();

            prop_assert!(unlike.is_empty(), "{unlike:#?}");
        }
    }

    /// Raw scans get the labels that BIDS has for them. Young Adult sorts them by scanner, and a
    /// 7T scan says so in `acq`. A diffusion scan already has an `acq`, its gradient table.
    #[rstest]
    #[case::t1w(
        "000001/unprocessed/3T/T1w_MPR1/000001_3T_T1w_MPR1.nii.gz",
        "anat T1w .nii.gz run=1 sub=000001"
    )]
    #[case::t2w(
        "000001/unprocessed/3T/T2w_SPC2/000001_3T_T2w_SPC2.nii.gz",
        "anat T2w .nii.gz run=2 sub=000001"
    )]
    #[case::rest(
        "000001/unprocessed/3T/rfMRI_REST1_LR/000001_3T_rfMRI_REST1_LR.nii.gz",
        "func bold .nii.gz dir=LR run=1 sub=000001 task=rest"
    )]
    #[case::movie_7t(
        "000001/unprocessed/7T/tfMRI_MOVIE1_AP/000001_7T_tfMRI_MOVIE1_AP.nii.gz",
        "func bold .nii.gz acq=7T dir=AP run=1 sub=000001 task=MOVIE"
    )]
    #[case::spin_echo_field_map(
        "000001/unprocessed/3T/rfMRI_REST1_LR/000001_3T_SpinEchoFieldMap_RL.nii.gz",
        "fmap epi .nii.gz dir=RL sub=000001"
    )]
    #[case::gradient_echo_field_map(
        "000001/unprocessed/3T/T1w_MPR1/000001_3T_FieldMap_Phase.nii.gz",
        "fmap phasediff .nii.gz sub=000001"
    )]
    #[case::transmit_field(
        "000001/unprocessed/3T/T1w_MPR1/000001_3T_AFI.nii.gz",
        "fmap TB1AFI .nii.gz sub=000001"
    )]
    #[case::receive_field(
        "000001/unprocessed/3T/T1w_MPR1/000001_3T_BIAS_32CH.nii.gz",
        "fmap RB1COR .nii.gz acq=head sub=000001"
    )]
    #[case::diffusion_reference(
        "000001/unprocessed/7T/Diffusion/000001_7T_DWI_dir71_AP_SBRef.nii.gz",
        "dwi sbref .nii.gz acq=dir71 dir=AP sub=000001"
    )]
    #[case::physiology(
        "000001/unprocessed/3T/rfMRI_REST1_LR/LINKED_DATA/PHYSIO/000001_3T_rfMRI_REST1_LR_Physio_log.txt",
        "func physio .txt dir=LR run=1 sub=000001 task=rest"
    )]
    #[case::aging_sidecar(
        "HCA0000001_V1_MR/unprocessed/tfMRI_FACENAME_PA/HCA0000001_V1_MR_tfMRI_FACENAME_PA.json",
        "func bold .json dir=PA ses=V1 sub=HCA0000001 task=FACENAME"
    )]
    #[case::aging_t1w(
        "HCA0000001_V1_MR/unprocessed/T1w_MPR_vNav_4e_e1e2_mean/HCA0000001_V1_MR_T1w_MPR_vNav_4e_e1e2_mean.nii.gz",
        "anat T1w .nii.gz ses=V1 sub=HCA0000001"
    )]
    #[case::aging_t1w_echo(
        "HCA0000001_V1_MR/unprocessed/T1w_MPR_vNav_4e_e1e2_mean/OTHER_FILES/HCA0000001_V1_MR_T1w_MPR_vNav_Norm_4e_e2.nii.gz",
        "anat T1w .nii.gz echo=2 rec=Norm ses=V1 sub=HCA0000001"
    )]
    #[case::aging_hippocampus(
        "HCA0000001_V1_MR/unprocessed/TSE_HiResHp/HCA0000001_V1_MR_TSE_HiResHp.nii.gz",
        "anat T2w .nii.gz acq=HiResHp ses=V1 sub=HCA0000001"
    )]
    #[case::development_perfusion(
        "HCD0000001_V1_MR/unprocessed/mbPCASLhr/HCD0000001_V1_MR_mbPCASLhr_PA.nii.gz",
        "perf asl .nii.gz dir=PA ses=V1 sub=HCD0000001"
    )]
    #[case::development_diffusion(
        "HCD0000001_V1_MR/unprocessed/Diffusion/HCD0000001_V1_MR_dMRI_dir98_AP.json",
        "dwi dwi .json acq=dir98 dir=AP ses=V1 sub=HCD0000001"
    )]
    #[case::development_first_volumes(
        "HCD0000001_V1_MR/unprocessed/rfMRI_REST1_AP/OTHER_FILES/HCD0000001_V1_MR_rfMRI_REST1_AP_InitialFrames.nii.gz",
        "func bold .nii.gz desc=InitialFrames dir=AP run=1 ses=V1 sub=HCD0000001 task=rest"
    )]
    // Young children were scanned in shorter pieces, which are lettered.
    #[case::development_split_run(
        "HCD0000001_V1_MR/unprocessed/rfMRI_REST1a_AP/HCD0000001_V1_MR_rfMRI_REST1a_AP.nii.gz",
        "func bold .nii.gz dir=AP run=1a ses=V1 sub=HCD0000001 task=rest"
    )]
    fn hcp_labels_a_raw_scan_as_bids_does(#[case] path: &str, #[case] expected: &str) {
        assert_eq!(labels(&hcp(), path), expected);
    }

    /// The subject folder holds a `recon-all` tree and MELODIC's output, which other adapters
    /// label too. A query finds HCP's by the same labels.
    #[rstest]
    #[case::segmentation_volumes(
        "000001/T1w/000001/stats/aseg.stats",
        "anat segstats .stats seg=aseg sub=000001"
    )]
    #[case::parcellation_statistics(
        "HCA0000001_V1_MR/T1w/HCA0000001_V1_MR/stats/lh.aparc.a2009s.stats",
        "anat parcstats .stats hemi=L parc=aparc.a2009s ses=V1 sub=HCA0000001"
    )]
    #[case::segmentation(
        "000001/T1w/000001/mri/wmparc.mgz",
        "anat dseg .mgz seg=wmparc sub=000001"
    )]
    #[case::colour_table(
        "000001/T1w/000001/label/aparc.annot.ctab",
        "anat fslabels .ctab sub=000001"
    )]
    #[case::component_time_courses(
        "000001/MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR_hp2000.ica/filtered_func_data.ica/melodic_mix",
        "func mixing - desc=MELODIC dir=LR run=1 sub=000001 task=rest"
    )]
    #[case::component_statistics(
        "HCD0000001_V1_MR/MNINonLinear/Results/fMRI_CONCAT_ALL/fMRI_CONCAT_ALL_hp0.ica/filtered_func_data.ica/melodic_ICstats",
        "func metrics - desc=MELODIC ses=V1 sub=HCD0000001"
    )]
    #[case::component_maps(
        "000001/MNINonLinear/Results/tfMRI_MOVIE1_7T_AP/tfMRI_MOVIE1_7T_AP_hp2000.ica/filtered_func_data.ica/melodic_IC.nii.gz",
        "func components .nii.gz acq=7T desc=IC dir=AP res=1p6 run=1 space=MNI152NLin6Asym sub=000001 task=MOVIE"
    )]
    #[case::hand_classification(
        "HCA0000001_V1_MR/MNINonLinear/Results/rfMRI_REST1_AP/ReclassifyAsNoise.txt",
        "func classification .txt desc=ReclassifyAsNoise dir=AP run=1 ses=V1 sub=HCA0000001 task=rest"
    )]
    fn hcp_labels_other_tools_files_as_their_own_adapters_do(
        #[case] path: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(labels(&hcp(), path), expected);
    }

    /// What is not data keeps only its subject, and everything else in a known folder at least
    /// gets a datatype, so that nothing in a subject folder is unknown.
    #[rstest]
    #[case::provenance("000001/.xdlm/000001_3T_Diffusion_unproc.json", "- - .json sub=000001")]
    #[case::release_notes("000001/release-notes/MEG.txt", "- - .txt sub=000001")]
    #[case::freesurfer_marker(
        "000001/T1w/000001/touch/aseg.stats.touch",
        "- - .stats.touch sub=000001"
    )]
    #[case::report(
        "000001/MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR_hp2000.ica/filtered_func_data.ica/report/f1.txt",
        "- - .txt sub=000001"
    )]
    #[case::raw_scan_list("000001/unprocessed/3T/000001_3T.csv", "- - .csv sub=000001")]
    #[case::meg(
        "000001/MEG/Wrkmem/srcavgdics/000001_MEG_Wrkmem_srcavgdics_[LM-TIM-face]_[FB-gammalow].power.Yeo2011.ptseries.nii",
        "meg - .ptseries.nii sub=000001 task=Wrkmem"
    )]
    #[case::anything_else(
        "HCD0000001_V1_MR/T1w/some_new_file.nii.gz",
        "anat - .nii.gz ses=V1 sub=HCD0000001"
    )]
    fn hcp_labels_the_rest_with_what_is_certain(#[case] path: &str, #[case] expected: &str) {
        assert_eq!(labels(&hcp(), path), expected);
    }

    /// The map starts at a subject folder, so BIDS files and other pipelines' trees are not its.
    #[rstest]
    #[case::bids("sub-01/func/sub-01_task-rest_bold.nii.gz")]
    #[case::freesurfer("bert/stats/aseg.stats")]
    #[case::fsl("sub-01/ses-V1/task-rest/run-01.ica/filtered_func_data.ica/melodic_mix")]
    #[case::beside_the_subjects("README.txt")]
    fn hcp_leaves_other_trees_alone(#[case] path: &str) {
        assert_eq!(hcp().classify(path), None);
    }

    /// `hcp`'s counterpart. `contrast` and `stat` are the two that BIDS lacks and no other bundled
    /// adapter declares, so `overlays/hcp.json` does. `extension` is here because HCP's names have
    /// dots in them.
    #[test]
    fn hcp_adds_a_contrast_and_a_statistic_to_the_known_entities() {
        let got = hcp().projectable_concepts();
        let want: std::collections::BTreeSet<String> = [
            "acq",
            "contrast",
            "datatype",
            "den",
            "desc",
            "dir",
            "echo",
            "extension",
            "from",
            "hemi",
            "label",
            "mode",
            "parc",
            "rec",
            "res",
            "run",
            "seg",
            "ses",
            "space",
            "stat",
            "sub",
            "suffix",
            "task",
            "to",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(got, want);
    }
}
