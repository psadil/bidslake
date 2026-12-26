//! A schema-driven model of BIDS **tabular files**.
//!
//! Everything here is derived from the vendored BIDS schema — `rules.tabular_data`
//! (which tables exist and what columns they hold) and `objects.columns` (the true
//! TSV header and type of each column). Nothing is hardcoded.
//!
//! ## What the BIDS schema says
//!
//! `rules.tabular_data` is a map of *groups* (`modality_agnostic`, `eeg`, `pet`, …),
//! each holding one or more **rules**. A rule has:
//! - `selectors` — a list of predicates (all ANDed) deciding which files it applies
//!   to. The tabular subset uses only equality on `path`/`suffix`/`extension`/
//!   `datatype`/`sidecar.*`/`dataset.dataset_description.DatasetType`, plus the
//!   `intersects([suffix], [...])` set test. See [`Selector`].
//! - `columns` — a map of *column key* → requirement level. The key is a
//!   schema-internal identifier (`acq_time__scans`, `name__channels`); the real TSV
//!   header is `objects.columns[key].name` (`acq_time`, `name`). **Never** strip the
//!   `__` suffix to guess the header — `source__optodes`'s name is `source_type`.
//! - `initial_columns` — the columns a file must start with, in order. Here they only
//!   order the table's columns.
//! - `index_columns` — the columns that uniquely identify a row *within one file*. They
//!   are the table's key only where that file fills the table, because the rule pins it by
//!   `path`, as for `participants.tsv` and `samples.tsv` (see [`RowIdentity`]).
//!
//! The lone structural wrinkle: the `derivatives` group nests one level deeper
//! (`derivatives.common_derivatives.{SegmentationLookup,Descriptions}`). [`Tabular`]
//! finds rules recursively (any node carrying both `selectors` and `columns`), so
//! that nesting needs no special case.
//!
//! ## Rules compose; tables are per-rule
//!
//! Selectors are additive: a `*_blood.tsv` matches `pet.Blood` and up to four
//! sidecar-conditional siblings (`BloodPlasma`, …); a `*_physio.tsv.gz` matches
//! `PhysioColumns` and, when the sidecar says so, `PhysioEyeTracking`. Those
//! conditional rules are **overlays** — they share their base rule's table and just
//! add columns. [`Tabular::load`] groups rules whose *identity* selectors (suffix /
//! datatype / extension / path, i.e. everything except the `sidecar.*` and
//! `DatasetType` conditions) are equal, so each group yields exactly one
//! [`TableSpec`] whose columns are the union across the group. Groups that name the
//! same table are one group, so a table is never defined twice.
//!
//! A schema overlay (docs/adr/0001) can add rules of its own, for a file that BIDS or a
//! bundled adapter already describes too. That file's table keeps the name it has. So BIDS's
//! rules come first, then an adapter's, then the caller's (see [`Origin`]), wherever a single
//! rule decides: what a table is called, whether one file fills it, and which table a file goes
//! to.
//!
//! BIDS describes two recordings, `motion` and `stim`, without a rule for their columns. Their
//! tables have the name of the suffix instead, and an overlay's rule for just such a recording
//! gives its columns to that table.

use super::dynamic::{json_type_to_sql, to_snake_case};
use super::recording::{Recording, Recordings};
use bids_schema::expression::identifiers;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// One column of a tabular table, resolved from `objects.columns`.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSpec {
    /// The schema key (`acq_time__scans`). Kept for provenance/debugging.
    pub key: String,
    /// The real TSV header and DuckDB column name (`acq_time`).
    pub name: String,
    /// The DuckDB column type (`TEXT`, `DOUBLE`, `BIGINT`, `BOOLEAN`, …).
    pub sql_type: String,
    /// The entity prefix the schema's `pattern` puts on every value of the column: `sub-` for
    /// `participant_id`, whose pattern is `^sub-[0-9a-zA-Z+]+$`. `None` for any other column.
    pub id_prefix: Option<String>,
}

/// A single `selectors` predicate. Only the forms that actually occur under
/// `rules.tabular_data` are modelled; anything else parses to [`Selector::Unsupported`]
/// and never matches (so a future schema that adds a new selector form fails safe —
/// affected files become unclassified rather than mis-routed).
#[derive(Clone, Debug, PartialEq)]
pub enum Selector {
    /// `path == "/participants.tsv"` — dataset-relative path, leading slash.
    Path(String),
    /// `suffix == "events"`.
    Suffix(String),
    /// `intersects([suffix], ["dseg", "probseg"])` — suffix in a set.
    SuffixIn(Vec<String>),
    /// `extension == ".tsv"`.
    Extension(String),
    /// `datatype == "eeg"` (or single-quoted `'phenotype'`).
    Datatype(String),
    /// `sidecar.PhysioType == "eyetrack"`, `sidecar.PlasmaAvail == true`.
    Sidecar {
        /// The metadata field, with the selector's `sidecar.` prefix stripped — `PhysioType`,
        /// `PlasmaAvail`. Looked up in the *merged* sidecar ([`FileContext::sidecar`]), so a
        /// value inherited from a dataset-level JSON satisfies the condition exactly as a
        /// local one does.
        key: String,
        /// The literal the field must equal, parsed by the same rules as any other selector's
        /// right-hand side: in BIDS 1.11 that is `true` for the four `pet.Blood*` overlays and
        /// the string `"eyetrack"` for `physio.PhysioEyeTracking`.
        ///
        /// Nothing that routes a file ever compares against it. Matching runs on the raw
        /// selector string through the shared evaluator ([`TabularRule::matches_with`]), and
        /// grouping discards the whole variant as a non-identity selector before any value is
        /// examined — so this copy is read only by `Debug` and by the tests that pin the
        /// parser.
        value: Value,
    },
    /// `dataset.dataset_description.DatasetType == "derivative"`.
    DatasetType(String),
    /// Any selector string this module does not understand.
    Unsupported(String),
}

impl Selector {
    /// Parse one selector string from the schema.
    pub fn parse(s: &str) -> Selector {
        let s = s.trim();

        // intersects([suffix], ["a", "b"])
        if let Some(rest) = s.strip_prefix("intersects(") {
            let inner = rest.trim_end_matches(')');
            // Expect two array args: the field list and the value list.
            if let Some((lhs, rhs)) = split_top_comma(inner)
                && lhs.trim() == "[suffix]"
            {
                return Selector::SuffixIn(parse_str_array(rhs.trim()));
            }
            return Selector::Unsupported(s.to_string());
        }

        // <lhs> == <rhs>
        let Some((lhs, rhs)) = s.split_once("==") else {
            return Selector::Unsupported(s.to_string());
        };
        let lhs = lhs.trim();
        let rhs_val = parse_literal(rhs.trim());
        let rhs_str = rhs_val.as_str().map(|s| s.to_string());

        match lhs {
            "path" => opt(rhs_str, Selector::Path, s),
            "suffix" => opt(rhs_str, Selector::Suffix, s),
            "extension" => opt(rhs_str, Selector::Extension, s),
            "datatype" => opt(rhs_str, Selector::Datatype, s),
            "dataset.dataset_description.DatasetType" => opt(rhs_str, Selector::DatasetType, s),
            _ => {
                if let Some(key) = lhs.strip_prefix("sidecar.") {
                    Selector::Sidecar {
                        key: key.to_string(),
                        value: rhs_val,
                    }
                } else {
                    Selector::Unsupported(s.to_string())
                }
            }
        }
    }

    /// Is this an *identity* selector (decides which table) rather than a
    /// *condition* (a per-file gate that overlays a rule onto its base table)?
    fn is_identity(&self) -> bool {
        matches!(
            self,
            Selector::Path(_)
                | Selector::Suffix(_)
                | Selector::SuffixIn(_)
                | Selector::Extension(_)
                | Selector::Datatype(_)
        )
    }

    /// A stable string key for grouping rules into tables, independent of `Debug`
    /// output (which is explicitly not a stability contract). Only the identity
    /// variants need a meaningful key — [`TabularRule::identity_key`] filters to
    /// those via [`Self::is_identity`] — but the match is total so it can't silently
    /// change if a variant is added.
    fn canonical(&self) -> String {
        match self {
            Selector::Path(p) => format!("path={p}"),
            Selector::Suffix(s) => format!("suffix={s}"),
            Selector::SuffixIn(v) => format!("suffixin={}", v.join(",")),
            Selector::Extension(e) => format!("extension={e}"),
            Selector::Datatype(d) => format!("datatype={d}"),
            Selector::Sidecar { key, value } => format!("sidecar.{key}={value}"),
            Selector::DatasetType(d) => format!("datasettype={d}"),
            Selector::Unsupported(s) => format!("unsupported={s}"),
        }
    }
}

/// Where a [`TabularRule`] comes from, in order of precedence. Where only one of several rules
/// can decide, such as what the table they share is called, it is one of the first origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    /// BIDS itself: the schema has the rule without any overlay.
    Bids,
    /// An overlay that bidslake ships, such as an adapter's. It comes before the caller's
    /// because the rest of the adapter knows a table by the name this rule gives it: the
    /// ingestion policy, with the views it declares, and the readers.
    Bundled,
    /// Any other overlay, which is the caller's.
    Caller,
}

/// One leaf rule of `rules.tabular_data`.
#[derive(Clone, Debug)]
pub struct TabularRule {
    /// Dotted id, e.g. `pet.Blood`, `derivatives.common_derivatives.Descriptions`.
    pub id: String,
    /// Where the rule comes from, and so which of the rules for a file it comes before.
    pub origin: Origin,
    /// Parsed selectors — used **only** for structural grouping into DDL tables
    /// (`is_identity`/`identity_key`/`datatype`), not for matching.
    pub selectors: Vec<Selector>,
    /// The raw selector strings, evaluated by the shared BIDS expression evaluator for *matching*.
    pub selectors_raw: Vec<String>,
    /// Columns in a stable order: `initial_columns` first, then the rest by key.
    pub columns: Vec<ColumnSpec>,
    /// The rule's `index_columns`, in the schema's order: what identifies a row within one
    /// file. Empty where the rule declares none.
    pub index_columns: Vec<ColumnSpec>,
}

impl TabularRule {
    /// A rule matches a file iff all its selectors evaluate true against an
    /// already-built `bids_schema::expression::EvalContext` — delegated to the shared BIDS expression
    /// evaluator (`bids_schema::expression`) over the raw selector strings, so the
    /// full schema selector language is honoured (not bidslake's partial parser).
    /// `route`/`matching_rules` build the (loop-invariant) context once per file
    /// and reuse it across every rule.
    pub fn matches_with(&self, eval: &bids_schema::expression::EvalContext) -> bool {
        bids_schema::expression::do_selectors_select(Some(self.selectors_raw.as_slice()), eval)
    }

    /// Whether the rule selects by what a file is called, its suffix or its path. One that does
    /// not, like BIDS's `Phenotype`, takes every TSV of a datatype.
    fn selects_by_name(&self) -> bool {
        self.selectors_raw.iter().any(|selector| {
            identifiers(selector)
                .is_ok_and(|names| names.contains("suffix") || names.contains("path"))
        })
    }

    /// The `datatype ==` selector's value, if the rule has one (used to
    /// disambiguate `channels`/`electrodes` tables across modalities).
    fn datatype(&self) -> Option<&str> {
        self.selectors.iter().find_map(|s| match s {
            Selector::Datatype(d) => Some(d.as_str()),
            _ => None,
        })
    }

    /// The file this rule names by `path`, if it does. It is the only one per root that the rule
    /// can match.
    fn pinned_file(&self) -> Option<&str> {
        self.selectors.iter().find_map(|s| match s {
            Selector::Path(path) => Some(path.as_str()),
            _ => None,
        })
    }

    /// Whether this rule's selectors name `suffix` — via `suffix == "x"` or
    /// `intersects([suffix], [...])`.
    fn selects_suffix(&self, suffix: &str) -> bool {
        self.selectors.iter().any(|s| match s {
            Selector::Suffix(x) => x == suffix,
            Selector::SuffixIn(xs) => xs.iter().any(|x| x == suffix),
            _ => false,
        })
    }

    /// Whether this rule describes `recording`, so that its columns belong in that table: it names
    /// the suffix and no other, and no datatype or extension the recording does not have. As in
    /// [`Self::identity_key`], a condition makes no difference. A rule that selects by `path` is
    /// about one file, and may key its table by what is unique in that file.
    fn describes(&self, recording: &Recording) -> bool {
        self.selects_suffix(&recording.suffix)
            && self.selectors.iter().all(|s| match s {
                Selector::SuffixIn(suffixes) => suffixes.len() == 1,
                Selector::Extension(extension) => extension.starts_with(".tsv"),
                Selector::Datatype(datatype) => recording.is_under(Some(datatype)),
                Selector::Path(_) => false,
                _ => true,
            })
    }

    /// A canonical string of just the identity selectors, so rules that differ
    /// only by a `sidecar.*`/`DatasetType` condition group to the same table.
    fn identity_key(&self) -> String {
        let mut parts: Vec<String> = self
            .selectors
            .iter()
            .filter(|s| s.is_identity())
            .map(Selector::canonical)
            .collect();
        parts.sort();
        parts.join("&")
    }
}

/// How a table's rows are keyed. Governs the DDL (the primary key and the structural
/// columns) and the idempotency strategy at ingest.
///
/// It follows from the rules' `index_columns`, which identify a row *within one file*. A table
/// that one file fills needs nothing more: they identify a row in the whole dataset, which may
/// ship that file from several roots (docs/adr/0005). One file fills it if every rule of the first
/// [`Origin`] pins that file by `path`. Any other table is filled from many files, so its key
/// needs something from outside the file that the rules do not state. `sessions` and `scans` have
/// such a key; every other table gets a row per line.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::enum_variant_names)] // Per{File,Entity,Row} reads clearly as a set
pub enum RowIdentity {
    /// One row per data file (`scans`): the file its `filename` column names, by `file_id`.
    PerFile,
    /// One row per entity of the dataset (`participants`, `samples`, `sessions`), whichever
    /// root's file describes it. No `file_id`/`row_idx`.
    PerEntity {
        /// The rule's `index_columns`, which with `dataset_id` make up the primary key.
        key: Vec<ColumnSpec>,
        /// Whether each file lists the entities of one subject, so that `key` is unique only
        /// within a subject (`sessions`). The subject comes from the file's name and joins the
        /// primary key as `participant_id`.
        per_subject: bool,
    },
    /// One row per source line — the default for data tables. No PK; carries a
    /// `row_idx` ordinal.
    PerRow,
}

/// A materialized DuckDB table derived from one or more rules.
#[derive(Clone, Debug)]
pub struct TableSpec {
    /// The DuckDB table name: the base rule's leaf name, snake-cased, with a trailing
    /// `_columns` dropped (`PhysioColumns` → `physio`). Where rules from more than one
    /// [`Origin`] describe the table, the base comes from the first of them. Where BIDS describes
    /// a recording but has no rule for its columns, the name is the recording's suffix. Unique
    /// across [`Tabular::tables`], and it has to be — it is the key the generated definition is
    /// filed under in [`crate::schema::Schema`], where a second spec of the same name replaces
    /// the first in silence rather than colliding.
    pub table: String,
    /// The union of the group's columns (see the module docs), deduped by resolved TSV header
    /// rather than by schema key, with a header two rules claim at different types widened to
    /// `TEXT`.
    ///
    /// Not the same list as the emitted DDL. The generator drops entries a structural column
    /// already carries — `filename` on a [`RowIdentity::PerFile`] table *is* the registry's
    /// path, and an entity table's `index_columns` are primary-key columns — and prepends the
    /// structural columns themselves. Nor is it the columns a *file* has: a header no rule
    /// declares is the ingestion policy's business, landing in `other_data` or in
    /// `tabular_undeclared_columns`.
    pub columns: Vec<ColumnSpec>,
    /// How rows are keyed, and so which primary key and structural columns the DDL gets.
    pub identity: RowIdentity,
    /// Whether the table has a `file_path` column (and thus gets the generated
    /// virtual BIDS-concept columns). True for everything except entity tables.
    pub file_based: bool,
    /// The rule ids merged into this table, for provenance/debugging.
    #[allow(dead_code)] // read by tests and forthcoming coverage tooling
    pub rule_ids: Vec<String>,
}

/// The parsed tabular model: every rule, and the tables they roll up into.
#[derive(Clone, Debug)]
pub struct Tabular {
    rules: Vec<TabularRule>,
    tables: Vec<TableSpec>,
    /// rule id → index into `tables`, for [`Tabular::route`].
    rule_table: HashMap<String, usize>,
}

impl Tabular {
    /// Parse the tabular model out of a BIDS `schema.json` value, taking every rule in it for
    /// one of BIDS's own.
    pub fn load(schema: &Value) -> Self {
        Self::build(schema, &[], schema, &[])
    }

    /// Parse the tabular model out of `merged`, which is `base` with overlays merged into it.
    ///
    /// `base` and `bundled`, the overlays among them that bidslake ships, tell each rule's
    /// [`Origin`]. `merged` cannot, because a rule does not say where it came from, and the
    /// metaschema allows it no key to say so in.
    pub fn load_with_overlays(base: &Value, bundled: &[&Value], merged: &Value) -> Self {
        let bids = Self::load(base);
        let without_columns: Vec<Recording> = Recordings::load(base, &bids)
            .iter()
            .filter(|r| bids.table_for_suffix(&r.suffix).is_none())
            .cloned()
            .collect();
        Self::build(base, bundled, merged, &without_columns)
    }

    /// `without_columns` are the recordings BIDS describes but has no column rule for.
    fn build(
        base: &Value,
        bundled: &[&Value],
        merged: &Value,
        without_columns: &[Recording],
    ) -> Self {
        let columns_obj = &merged["objects"]["columns"];
        let known: Vec<(Origin, &Value)> = std::iter::once((Origin::Bids, base))
            .chain(bundled.iter().map(|&overlay| (Origin::Bundled, overlay)))
            .map(|(origin, document)| (origin, &document["rules"]["tabular_data"]))
            .collect();
        let mut rules = Vec::new();
        if let Some(td) = merged["rules"]["tabular_data"].as_object() {
            for (group, gval) in td {
                collect_rules(group, gval, &under(&known, group), columns_obj, &mut rules);
            }
        }
        // By origin, because where several rules could decide, the first one does. Then by id,
        // so that table generation is stable across runs.
        rules.sort_by(|a, b| (a.origin, &a.id).cmp(&(b.origin, &b.id)));

        let (tables, rule_table) = build_tables(&rules, without_columns);
        Tabular {
            rules,
            tables,
            rule_table,
        }
    }

    /// Every table `rules.tabular_data` implies — one per group of rules sharing an identity,
    /// so the 28 rules of BIDS 1.11 yield 23 specs. Deterministically ordered (rules are
    /// sorted before grouping, by [`Origin`] and then by dotted id), which is what keeps the
    /// emitted DDL byte-stable across runs.
    ///
    /// The *declared* set only, and the caller is usually the one that has to notice the gap:
    /// a headerless recording the schema gives no column rule (`stim`, `motion`) is absent
    /// here and is generated as a bare row table elsewhere, and the hand-written tables of
    /// [`super::STATIC_TABLES`] were never rules at all.
    pub fn tables(&self) -> &[TableSpec] {
        &self.tables
    }

    /// The table called `name`, if a rule declares it (see [`Self::tables`]).
    pub fn table(&self, name: &str) -> Option<&TableSpec> {
        self.tables.iter().find(|spec| spec.table == name)
    }

    /// The table whose rules declare columns for `suffix`, or `None` if the schema
    /// declares none.
    ///
    /// Asks about the *suffix*, not about a file: unlike [`Self::route`] it needs no
    /// datatype, extension or sidecar, so it answers for a rule that constrains those
    /// too (`nirs.nirsOptodes` names `datatype == "nirs"` alongside its suffix). Used
    /// by [`super::recording`] to tell a recording whose columns the schema declares
    /// from one whose table is generated bare.
    pub fn table_for_suffix(&self, suffix: &str) -> Option<&TableSpec> {
        self.rules
            .iter()
            .filter(|r| r.selects_suffix(suffix))
            .find_map(|r| self.rule_table.get(&r.id))
            .map(|&i| &self.tables[i])
    }

    /// Every rule whose selectors all pass for `ctx` (additive — a file can match
    /// a base rule and its sidecar-conditional overlays). Test-only helper for
    /// asserting overlay matching; ingest routes via [`Self::route`].
    #[cfg(test)]
    pub fn matching_rules(&self, ctx: &FileContext) -> Vec<&TabularRule> {
        let (file, dataset) = ctx.eval_bindings();
        let null = Value::Null;
        let eval = bids_schema::expression::EvalContext::new(&file, &dataset, &null, &null);
        self.rules
            .iter()
            .filter(|r| r.matches_with(&eval))
            .collect()
    }

    /// The table a file routes to, or `None` if no rule matches it. All of BIDS's rules
    /// that match a given file share one table (they differ only by conditions), so the
    /// first match's table is the answer. An overlay's rule may select the same file in
    /// another way and so have another table, but it comes after those of an earlier
    /// [`Origin`].
    pub fn route(&self, ctx: &FileContext) -> Option<&TableSpec> {
        let rule = self.first_match(ctx)?;
        self.rule_table.get(&rule.id).map(|&i| &self.tables[i])
    }

    /// The first rule that matches a file, in order of [`Origin`]. The selector context is
    /// loop-invariant, so it is built once here rather than per rule.
    fn first_match(&self, ctx: &FileContext) -> Option<&TabularRule> {
        let (file, dataset) = ctx.eval_bindings();
        let null = Value::Null;
        let eval = bids_schema::expression::EvalContext::new(&file, &dataset, &null, &null);
        self.rules.iter().find(|r| r.matches_with(&eval))
    }

    /// Which of `datatypes` a file belongs to whose own path names none, such as a
    /// `channels.tsv` that applies to the runs in the directories below it. `None` where no rule
    /// tells, or where more than one is possible, so that the file is left unrouted rather than
    /// put in the wrong table.
    ///
    /// Only a rule that selects by name tells. BIDS's `Phenotype` selects on nothing but the
    /// datatype, so it matches whatever it is asked about under `phenotype`. And if BIDS or a
    /// bundled adapter has a rule that tells, the caller's do not count: one that names no
    /// datatype matches under every one of them.
    pub fn infer_datatype<'d>(&self, file: &FileContext, datatypes: &[&'d str]) -> Option<&'d str> {
        let mut matches: Vec<(&'d str, Origin)> = datatypes
            .iter()
            .filter_map(|&datatype| {
                let datatype_in = FileContext {
                    datatype: Some(datatype),
                    ..*file
                };
                let rule = self.first_match(&datatype_in)?;
                rule.selects_by_name().then_some((datatype, rule.origin))
            })
            .collect();
        if matches.iter().any(|&(_, origin)| origin != Origin::Caller) {
            matches.retain(|&(_, origin)| origin != Origin::Caller);
        }
        match matches[..] {
            [(datatype, _)] => Some(datatype),
            _ => None,
        }
    }
}

/// The subset of the BIDS `meta.context` needed to evaluate tabular selectors.
/// Built by the ingest pipeline from a file's path, parsed entities, and merged
/// sidecar. `path` is dataset-relative **with a leading slash** (to match
/// `path == "/participants.tsv"` selectors).
pub struct FileContext<'a> {
    /// The path the walk produced — relative to the root it was walked from, prefixed with
    /// the slash described above. A `path ==` selector compares it whole, never by basename,
    /// so only a `participants.tsv` sitting at the top of a root routes to `participants`; one
    /// under `phenotype/` or inside a derivative subdirectory matches no path rule.
    pub path: &'a str,
    /// The BIDS datatype directory the file belongs to (`eeg`, `func`), or `None` when the
    /// path names none. This is the field that separates `eeg_channels` from `meg_channels`,
    /// so a `_channels.tsv` arriving with `None` matches no modality rule and routes nowhere.
    /// That is why the ingest pipeline infers one for a table sitting *above* a datatype
    /// directory (a session-level `channels.tsv`) from the datatype directories beneath it
    /// ([`Tabular::infer_datatype`]), and deliberately leaves this `None` when that is ambiguous.
    pub datatype: Option<&'a str>,
    /// The BIDS suffix, without the leading underscore and without the extension — `events`,
    /// `channels`, and `participants` for a bare `participants.tsv`. Every rule but
    /// `Participants`, `Samples` and `Phenotype` selects on it, so `None` means almost nothing
    /// can match; the ingest path always supplies it, and it is `None` only in a
    /// [`FileContext::default`] built for a caller that is not routing a file.
    pub suffix: Option<&'a str>,
    /// The extension **with** its leading dot, and kept whole for compound forms: `.tsv.gz`,
    /// never `.gz`. Selectors test it for equality, which is what lets a `*_physio.tsv.gz`
    /// still reach `PhysioColumns` — that rule selects on suffix alone — while every rule
    /// demanding `extension == ".tsv"` declines it.
    pub extension: Option<&'a str>,
    /// The merged sidecar (inheritance already applied), or `Value::Null`.
    pub sidecar: &'a Value,
    /// `dataset_description.json`'s `DatasetType` (`raw`/`derivative`), taken from the
    /// **root** description only — a nested one under `derivatives/` describes a different
    /// dataset and never sets it.
    ///
    /// One rule in BIDS 1.11 reads it, `SegmentationLookup`, and it demands `"derivative"`.
    /// So a `*_dseg.tsv` in a dataset that does not declare that — including one with no
    /// description at all, where this is `None` — does not reach `segmentation_lookup`, and
    /// nothing else in the model notices the difference.
    pub dataset_type: Option<&'a str>,
}

impl Default for FileContext<'_> {
    fn default() -> Self {
        FileContext {
            path: "",
            datatype: None,
            suffix: None,
            extension: None,
            sidecar: &Value::Null,
            dataset_type: None,
        }
    }
}

impl FileContext<'_> {
    /// The `(file, dataset)` selector bindings for the shared expression evaluator. Only the
    /// fields BIDS tabular selectors reference are populated; `schema`/`subject` are left null.
    pub(crate) fn eval_bindings(&self) -> (Value, Value) {
        let file = json!({
            "path": self.path,
            "suffix": self.suffix,
            "extension": self.extension,
            "datatype": self.datatype,
            "sidecar": self.sidecar,
        });
        let dataset = json!({
            "dataset_description": { "DatasetType": self.dataset_type },
        });
        (file, dataset)
    }
}

// --- parsing helpers -------------------------------------------------------

/// Recursively collect every rule (a node with both `selectors` and `columns`),
/// so `derivatives.common_derivatives.*` needs no special case. `known` is what BIDS and the
/// bundled overlays have in the same place, in order of [`Origin`]. The rule comes from the
/// first of them, or from the caller where none of them has anything.
fn collect_rules(
    prefix: &str,
    node: &Value,
    known: &[(Origin, &Value)],
    columns_obj: &Value,
    out: &mut Vec<TabularRule>,
) {
    let Some(obj) = node.as_object() else { return };
    if obj.contains_key("selectors") && obj.contains_key("columns") {
        let origin = known.first().map_or(Origin::Caller, |&(origin, _)| origin);
        out.push(parse_rule(prefix, obj, origin, columns_obj));
        return;
    }
    for (k, v) in obj {
        let id = format!("{prefix}.{k}");
        collect_rules(&id, v, &under(known, k), columns_obj, out);
    }
}

/// What each of `known` has under `key`, leaving out those that have nothing there.
fn under<'a>(known: &[(Origin, &'a Value)], key: &str) -> Vec<(Origin, &'a Value)> {
    known
        .iter()
        .filter_map(|&(origin, node)| Some((origin, node.get(key)?)))
        .collect()
}

fn parse_rule(
    id: &str,
    rule: &serde_json::Map<String, Value>,
    origin: Origin,
    columns_obj: &Value,
) -> TabularRule {
    let selectors = rule
        .get("selectors")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(Selector::parse)
                .collect()
        })
        .unwrap_or_default();

    // The raw selector strings, kept verbatim for the shared expression evaluator (matching).
    let selectors_raw: Vec<String> = rule
        .get("selectors")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    // Column keys in a stable order: initial_columns first, then the rest sorted.
    let colmap = rule.get("columns").and_then(|v| v.as_object());
    let mut ordered: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    if let Some(inits) = rule.get("initial_columns").and_then(|v| v.as_array()) {
        for k in inits.iter().filter_map(|v| v.as_str()) {
            if colmap.is_some_and(|m| m.contains_key(k)) && seen.insert(k) {
                ordered.push(k.to_string());
            }
        }
    }
    if let Some(m) = colmap {
        let mut keys: Vec<&str> = m.keys().map(|s| s.as_str()).collect();
        keys.sort();
        for k in keys {
            if seen.insert(k) {
                ordered.push(k.to_string());
            }
        }
    }

    let columns = ordered
        .iter()
        .map(|key| column_spec(key, columns_obj))
        .collect();
    let index_columns = rule
        .get("index_columns")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(|key| column_spec(key, columns_obj))
        .collect();

    TabularRule {
        id: id.to_string(),
        origin,
        selectors,
        selectors_raw,
        columns,
        index_columns,
    }
}

/// Resolve a column key against `objects.columns`.
fn column_spec(key: &str, columns_obj: &Value) -> ColumnSpec {
    let def = columns_obj.get(key);
    let text = |field: &str| def.and_then(|d| d.get(field)).and_then(|v| v.as_str());
    ColumnSpec {
        key: key.to_string(),
        name: text("name").unwrap_or(key).to_string(),
        sql_type: def
            .map(json_type_to_sql)
            .unwrap_or_else(|| "TEXT".to_string()),
        id_prefix: text("pattern").and_then(id_prefix),
    }
}

/// The entity prefix a column's `pattern` starts with: `sub-` for `^sub-[0-9a-zA-Z+]+$`.
fn id_prefix(pattern: &str) -> Option<String> {
    let (entity, _label) = pattern.strip_prefix('^')?.split_once('-')?;
    let is_name = !entity.is_empty() && entity.chars().all(|c| c.is_ascii_alphanumeric());
    is_name.then(|| format!("{entity}-"))
}

/// Group rules into tables, unioning columns across each group.
///
/// Rules belong together when they select the same files, and also when they name the same table:
/// an overlay's `Participants` rule may select `participants.tsv` in another way than BIDS's.
///
/// `without_columns` are the recordings BIDS has no column rule for. The tables of the rules that
/// describe just one of them get its name, because BIDS has no column rule to give it.
fn build_tables(
    rules: &[TabularRule],
    without_columns: &[Recording],
) -> (Vec<TableSpec>, HashMap<String, usize>) {
    // Preserve first-seen order of identity keys for stable output.
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, r) in rules.iter().enumerate() {
        let key = r.identity_key();
        groups.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            Vec::new()
        });
        groups.get_mut(&key).unwrap().push(i);
    }

    // Base rule = fewest selectors (i.e. no conditions); it names the table
    // and its columns come first. An overlay's rule is the base only of a table that
    // no earlier origin has a rule for, however few selectors it has.
    let base_rule = |members: &[usize]| {
        *members
            .iter()
            .min_by_key(|&&i| (rules[i].origin, rules[i].selectors.len()))
            .unwrap()
    };
    let mut named: Vec<(String, Vec<usize>)> = Vec::new();
    for key in &order {
        let members = &groups[key];
        let base = &rules[base_rule(members)];
        let table = match without_columns.iter().find(|r| base.describes(r)) {
            Some(recording) => recording.table.clone(),
            None => table_name(&base.id, base.datatype()),
        };
        match named.iter_mut().find(|(name, _)| *name == table) {
            Some((_, all)) => all.extend(members),
            None => named.push((table, members.clone())),
        }
    }

    let mut tables = Vec::new();
    let mut rule_table = HashMap::new();
    for (table, members) in named {
        let base = base_rule(&members);
        let ordered_members: Vec<usize> = std::iter::once(base)
            .chain(members.iter().copied().filter(|&i| i != base))
            .collect();

        // `index_columns` identify a row within one file, so they can key the table only if their
        // rule's file is the one that fills it. That is for the rules of the first origin to say:
        // an overlay's rule for a file of its own may join, by its name, a table that BIDS fills
        // from every run. The table of a recording is filled that way too, but BIDS has no column
        // rule that says so. The base need not be the rule that declares them: BIDS leaves them out
        // of some rules, where an overlay may state them.
        let is_recording = without_columns.iter().any(|r| r.table == table);
        let fills_the_table = |file: Option<&str>| {
            let mut first = members
                .iter()
                .map(|&i| &rules[i])
                .filter(|r| r.origin == rules[base].origin);
            !is_recording && first.all(|r| r.pinned_file() == file)
        };
        let keyed_by = ordered_members
            .iter()
            .map(|&i| &rules[i])
            .find(|r| !r.index_columns.is_empty() && fills_the_table(r.pinned_file()));
        let identity = row_identity(&table, keyed_by);
        let file_based = !matches!(identity, RowIdentity::PerEntity { .. });

        // Union columns: base first, then overlays, deduped by resolved name.
        let mut columns: Vec<ColumnSpec> = Vec::new();
        let mut by_name: HashMap<String, usize> = HashMap::new();
        let mut rule_ids = Vec::new();
        for i in ordered_members {
            rule_ids.push(rules[i].id.clone());
            rule_table.insert(rules[i].id.clone(), tables.len());
            for c in &rules[i].columns {
                if let Some(&pos) = by_name.get(&c.name) {
                    // Same header from two rules with different types → widen to
                    // TEXT. (Does not occur in the current schema; defensive.)
                    if columns[pos].sql_type != c.sql_type {
                        columns[pos].sql_type = "TEXT".to_string();
                    }
                } else {
                    by_name.insert(c.name.clone(), columns.len());
                    columns.push(c.clone());
                }
            }
        }

        tables.push(TableSpec {
            table,
            columns,
            identity,
            file_based,
            rule_ids,
        });
    }
    (tables, rule_table)
}

/// Table name from the base rule's name, snake-cased.
///
/// A rule named `XColumns` describes the columns of table `X`, so a trailing
/// `_columns` is dropped (`PhysioColumns` → `physio`, `PhysioEventsColumns` →
/// `physio_events`). BIDS spells intracranial EEG `iEEG`, which snake-cases to the
/// split token `i_eeg`; the datatype directory carries the canonical `ieeg`, so we
/// prefer it there (`iEEGChannels` → `ieeg_channels`).
fn table_name(rule_id: &str, datatype: Option<&str>) -> String {
    let leaf = rule_id.rsplit('.').next().unwrap_or(rule_id);
    let mut name = to_snake_case(leaf);
    if let Some(stripped) = name.strip_suffix("_columns") {
        name = stripped.to_string();
    }
    if name.starts_with("i_eeg")
        && let Some(dt) = datatype
    {
        name = name.replacen("i_eeg", dt, 1);
    }
    name
}

/// How `table` is keyed, given the rule that declares its `index_columns` (see [`RowIdentity`]).
///
/// The two tables named here are BIDS structural knowledge that `rules.tabular_data` does not
/// state: a `sessions.tsv` lists one subject's sessions, and a `scans.tsv` lists data files.
fn row_identity(table: &str, keyed_by: Option<&TabularRule>) -> RowIdentity {
    let key = keyed_by
        .map(|r| r.index_columns.clone())
        .unwrap_or_default();
    if keyed_by.is_some_and(|r| r.pinned_file().is_some()) {
        return RowIdentity::PerEntity {
            key,
            per_subject: false,
        };
    }
    match table {
        "sessions" => RowIdentity::PerEntity {
            key,
            per_subject: true,
        },
        "scans" => RowIdentity::PerFile,
        _ => RowIdentity::PerRow,
    }
}

/// `opt(Some(x), Ctor, orig)` → `Ctor(x)`; `opt(None, …)` → `Unsupported(orig)`.
fn opt(v: Option<String>, ctor: fn(String) -> Selector, orig: &str) -> Selector {
    match v {
        Some(x) => ctor(x),
        None => Selector::Unsupported(orig.to_string()),
    }
}

/// Parse a scalar literal: quoted string, `true`/`false`, number, else raw string.
fn parse_literal(s: &str) -> Value {
    let s = s.trim();
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        return Value::String(s[1..s.len() - 1].to_string());
    }
    match s {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        _ => {}
    }
    if let Ok(n) = s.parse::<i64>() {
        return Value::Number(n.into());
    }
    if let Ok(f) = s.parse::<f64>()
        && let Some(n) = serde_json::Number::from_f64(f)
    {
        return Value::Number(n);
    }
    Value::String(s.to_string())
}

/// Parse `["a", "b"]` into `["a", "b"]`.
fn parse_str_array(s: &str) -> Vec<String> {
    let inner = s.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .map(|x| match parse_literal(x) {
            Value::String(s) => s,
            other => other.to_string(),
        })
        .collect()
}

/// Split `a, b` on the top-level comma (not inside brackets). Used for the two
/// args of `intersects(...)`.
fn split_top_comma(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    for (i, ch) in s.char_indices() {
        match ch {
            '[' | '(' => depth += 1,
            ']' | ')' => depth -= 1,
            ',' if depth == 0 => return Some((&s[..i], &s[i + 1..])),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        serde_json::from_str(bids_schema::SCHEMA_JSON).unwrap()
    }

    /// The model of the bundled schema and the `fmriprep` adapter, with one more rule from a
    /// caller's overlay. By id, that rule comes before all the others.
    fn with_overlay_rule(selectors: &[&str]) -> Tabular {
        let base = schema();
        let adapter = bids_schema::overlay::bundled_overlay("fmriprep").unwrap();
        let mut merged = base.clone();
        bids_schema::overlay::merge_into(&mut merged, &adapter).unwrap();
        merged["rules"]["tabular_data"]["a_lab"]["Lab"] =
            json!({"selectors": selectors, "columns": {}});
        Tabular::load_with_overlays(&base, &[&adapter], &merged)
    }

    /// A schema with one rule, which gives the files of suffix `lab` the column `a`.
    fn lab_schema() -> Value {
        json!({
            "objects": {"columns": {"a": {"name": "a"}, "b": {"name": "b"}}},
            "rules": {"tabular_data": {"lab": {"Lab": {
                "selectors": ["suffix == \"lab\"", "sidecar.Lab == true"],
                "columns": {"a": "required"},
            }}}},
        })
    }

    /// [`lab_schema`] with a rule from a caller's overlay, which adds the column `b`.
    fn lab_schema_with(group: &str, selectors: &[&str]) -> Value {
        let mut merged = lab_schema();
        merged["rules"]["tabular_data"][group]["ALab"] =
            json!({"selectors": selectors, "columns": {"b": "optional"}});
        merged
    }

    /// Every table with the names of its columns.
    fn columns_by_table(tabular: &Tabular) -> Vec<(&str, Vec<&str>)> {
        tabular
            .tables()
            .iter()
            .map(|t| {
                (
                    t.table.as_str(),
                    t.columns.iter().map(|c| c.name.as_str()).collect(),
                )
            })
            .collect()
    }

    /// The columns that key the first table, or `None` if it has a row per line.
    fn key_of(tabular: &Tabular) -> Option<Vec<&str>> {
        match &tabular.tables()[0].identity {
            RowIdentity::PerEntity { key, .. } => {
                Some(key.iter().map(|c| c.name.as_str()).collect())
            }
            _ => None,
        }
    }

    #[test]
    fn selector_parses_every_form() {
        assert_eq!(
            Selector::parse("path == \"/participants.tsv\""),
            Selector::Path("/participants.tsv".into())
        );
        assert_eq!(
            Selector::parse("suffix == \"events\""),
            Selector::Suffix("events".into())
        );
        assert_eq!(
            Selector::parse("extension == \".tsv\""),
            Selector::Extension(".tsv".into())
        );
        // single-quoted datatype
        assert_eq!(
            Selector::parse("datatype == 'phenotype'"),
            Selector::Datatype("phenotype".into())
        );
        assert_eq!(
            Selector::parse("sidecar.PlasmaAvail == true"),
            Selector::Sidecar {
                key: "PlasmaAvail".into(),
                value: Value::Bool(true)
            }
        );
        assert_eq!(
            Selector::parse("sidecar.PhysioType == \"eyetrack\""),
            Selector::Sidecar {
                key: "PhysioType".into(),
                value: Value::String("eyetrack".into())
            }
        );
        assert_eq!(
            Selector::parse("dataset.dataset_description.DatasetType == \"derivative\""),
            Selector::DatasetType("derivative".into())
        );
        assert_eq!(
            Selector::parse("intersects([suffix], [\"dseg\", \"probseg\"])"),
            Selector::SuffixIn(vec!["dseg".into(), "probseg".into()])
        );
    }

    #[test]
    fn unknown_selector_is_unsupported() {
        // Unsupported forms parse to `Unsupported` so they never count as an *identity*
        // selector (grouping); matching itself is delegated to the shared expression evaluator.
        assert!(matches!(
            Selector::parse("entities.subject == \"01\""),
            Selector::Unsupported(_)
        ));
    }

    /// `index_columns` identify a row within one file, so they key a table only where the rule
    /// pins that file. Without any, a pinned file's rows have nothing to be keyed by but their
    /// line.
    #[rstest::rstest]
    #[case::pins_one_file("path == \"/lab.tsv\"", &["b", "a"], Some(vec!["b", "a"]))]
    #[case::matches_many_files("suffix == \"lab\"", &["b", "a"], None)]
    #[case::declares_no_index("path == \"/lab.tsv\"", &[], None)]
    fn index_columns_key_the_table_of_one_file(
        #[case] selector: &str,
        #[case] index_columns: &[&str],
        #[case] expected: Option<Vec<&str>>,
    ) {
        let schema = json!({
            "objects": {"columns": {"a": {"name": "a"}, "b": {"name": "b"}}},
            "rules": {"tabular_data": {"lab": {"Lab": {
                "selectors": [selector],
                "columns": {"a": "required", "b": "required"},
                "index_columns": index_columns,
            }}}},
        });

        let tabular = Tabular::load(&schema);

        assert_eq!(key_of(&tabular), expected);
    }

    /// BIDS leaves `index_columns` out of some rules, and an overlay may state them. They key the
    /// table if the overlay means the one file that BIDS has there. An overlay's rule for another
    /// file joins the table by its name alone, and what identifies a row of that file may not
    /// identify one of BIDS's: as the key, it would make one row of several.
    #[rstest::rstest]
    #[case::the_same_file("path == \"/lab.tsv\"", "path == \"/lab.tsv\"", Some(vec!["b"]))]
    #[case::one_of_many_files("suffix == \"lab\"", "path == \"/lab.tsv\"", None)]
    #[case::another_file("path == \"/lab.tsv\"", "path == \"/other.tsv\"", None)]
    #[case::many_files("path == \"/lab.tsv\"", "suffix == \"lab\"", None)]
    fn an_overlay_may_key_the_one_file_bids_describes(
        #[case] bids: &str,
        #[case] overlay: &str,
        #[case] expected: Option<Vec<&str>>,
    ) {
        let base = json!({
            "objects": {"columns": {"a": {"name": "a"}, "b": {"name": "b"}}},
            "rules": {"tabular_data": {"lab": {"Lab": {
                "selectors": [bids], "columns": {"a": "required"},
            }}}},
        });
        let mut merged = base.clone();
        merged["rules"]["tabular_data"]["overlay"]["Lab"] = json!({
            "selectors": [overlay], "columns": {"b": "required"}, "index_columns": ["b"],
        });

        let tabular = Tabular::load_with_overlays(&base, &[], &merged);

        assert_eq!(key_of(&tabular), expected);
    }

    /// Two rules of the same origin may name one table as well. Neither comes before the other,
    /// so the key that one of them states for its file has to leave room for the other's rows.
    #[rstest::rstest]
    #[case::many_files("suffix == \"lab\"")]
    #[case::another_file("path == \"/other.tsv\"")]
    fn a_table_of_more_than_one_file_has_no_key(#[case] selector: &str) {
        let schema = json!({
            "objects": {"columns": {"a": {"name": "a"}}},
            "rules": {"tabular_data": {
                "first": {"Lab": {
                    "selectors": ["path == \"/lab.tsv\""],
                    "columns": {"a": "required"},
                    "index_columns": ["a"],
                }},
                "second": {"Lab": {
                    "selectors": [selector],
                    "columns": {"a": "required"},
                    "index_columns": ["a"],
                }},
            }},
        });

        let tabular = Tabular::load(&schema);

        assert_eq!(key_of(&tabular), None);
    }

    /// An overlay may select a BIDS file in its own way, here by suffix instead of by path. Both
    /// rules still describe one table. Built separately, the later definition would replace the
    /// earlier one, whose rows then have no columns to go to.
    #[test]
    fn rules_that_name_the_same_table_share_it() {
        let schema = json!({
            "objects": {"columns": {"a": {"name": "a"}, "b": {"name": "b"}}},
            "rules": {"tabular_data": {
                "bids": {"Lab": {
                    "selectors": ["path == \"/lab.tsv\""], "columns": {"a": "required"},
                }},
                "overlay": {"Lab": {
                    "selectors": ["suffix == \"lab\""], "columns": {"b": "optional"},
                }},
            }},
        });

        let tabular = Tabular::load(&schema);

        assert_eq!(columns_by_table(&tabular), [("lab", vec!["a", "b"])]);
    }

    /// An overlay that adds a column to a BIDS file does not rename the file's table, and BIDS's
    /// columns stay first. Among BIDS's own rules each of these would be the base: it comes first
    /// by id, from a group of the overlay's own or from one of BIDS's, or it has the fewest
    /// selectors.
    #[rstest::rstest]
    #[case::first_by_id("a_lab", &["suffix == \"lab\"", "sidecar.Lab == true"])]
    #[case::first_in_a_bids_group("lab", &["suffix == \"lab\"", "sidecar.Lab == true"])]
    #[case::fewest_selectors("z_lab", &["suffix == \"lab\""])]
    fn bids_names_the_table_an_overlay_adds_to(#[case] group: &str, #[case] selectors: &[&str]) {
        let merged = lab_schema_with(group, selectors);

        let tabular = Tabular::load_with_overlays(&lab_schema(), &[], &merged);

        assert_eq!(columns_by_table(&tabular), [("lab", vec!["a", "b"])]);
    }

    /// The same for a file that a bundled adapter describes and BIDS does not. Its columns have to
    /// stay first in particular: FEAT's motion parameters come without a header, so the table's
    /// first column takes whatever is first on the line.
    #[rstest::rstest]
    #[case::first_by_id("a_lab", &["suffix == \"lab\"", "sidecar.Lab == true"])]
    #[case::first_in_the_adapters_group("lab", &["suffix == \"lab\"", "sidecar.Lab == true"])]
    #[case::fewest_selectors("z_lab", &["suffix == \"lab\""])]
    fn an_adapter_names_the_table_a_caller_adds_to(
        #[case] group: &str,
        #[case] selectors: &[&str],
    ) {
        let merged = lab_schema_with(group, selectors);

        let tabular = Tabular::load_with_overlays(&Value::Null, &[&lab_schema()], &merged);

        assert_eq!(columns_by_table(&tabular), [("lab", vec!["a", "b"])]);
    }

    /// A caller's rule that selects a file in another way than BIDS or an adapter does has a table
    /// of its own. The file still goes to theirs.
    #[rstest::rstest]
    #[case::narrower_than_bids(
        &["suffix == \"events\"", "datatype == \"func\""], "events", "events"
    )]
    #[case::broader_than_bids(&["extension == \".tsv\""], "events", "events")]
    #[case::broader_than_an_adapter(
        &["extension == \".tsv\""], "timeseries", "fmriprep_confounds"
    )]
    fn a_file_goes_to_the_table_bids_or_an_adapter_names(
        #[case] selectors: &[&str],
        #[case] suffix: &str,
        #[case] expected: &str,
    ) {
        let tabular = with_overlay_rule(selectors);
        let file = FileContext {
            datatype: Some("func"),
            suffix: Some(suffix),
            extension: Some(".tsv"),
            dataset_type: Some("derivative"),
            ..Default::default()
        };

        let table = tabular.route(&file).map(|t| t.table.as_str());

        assert_eq!(table, Some(expected));
    }

    /// The same for a recording, whose table is looked up by its suffix alone.
    #[test]
    fn a_bids_suffix_has_the_table_bids_names() {
        let tabular = with_overlay_rule(&["suffix == \"physio\"", "datatype == \"func\""]);

        let table = tabular.table_for_suffix("physio").map(|t| t.table.as_str());

        assert_eq!(table, Some("physio"));
    }

    /// BIDS has no column rule for `motion` and `stim`, and so none to name the table after when an
    /// overlay adds one. The table still has the name it has without the overlay, provided that the
    /// rule is about that recording. A rule for other files as well, or for a pipeline's own, has a
    /// table of its own.
    #[rstest::rstest]
    #[case::by_suffix(&["suffix == \"motion\""], "motion")]
    #[case::as_bids_stores_it(
        &["datatype == \"motion\"", "suffix == \"motion\"", "extension == \".tsv\""], "motion"
    )]
    #[case::in_one_of_its_datatypes(&["suffix == \"stim\"", "datatype == \"func\""], "stim")]
    #[case::two_recordings(&["intersects([suffix], [\"motion\", \"stim\"])"], "lab")]
    #[case::another_datatype(&["suffix == \"motion\"", "datatype == \"func\""], "lab")]
    #[case::another_format(&["suffix == \"motion\"", "extension == \".par\""], "lab")]
    #[case::one_file(&["suffix == \"motion\"", "path == \"/group_motion.tsv\""], "lab")]
    fn a_rule_for_a_recording_describes_its_table(
        #[case] selectors: &[&str],
        #[case] expected: &str,
    ) {
        let tabular = with_overlay_rule(selectors);

        let of_overlay = |t: &&TableSpec| t.rule_ids.iter().any(|id| id == "a_lab.Lab");
        let table = tabular.tables().iter().find(of_overlay);
        assert_eq!(table.map(|t| t.table.as_str()), Some(expected));
    }

    /// A `channels.tsv` above the datatype directories belongs to the one BIDS describes channels
    /// under. Other rules match there without saying where the file belongs. An overlay's that
    /// names no datatype decides only about a file that BIDS has no column rule for. One that looks
    /// at neither the file's suffix nor its path never does, because it matches any file: BIDS's
    /// own `Phenotype`, or an overlay's for every TSV of a datatype.
    #[rstest::rstest]
    #[case::overlay_matches_both(
        &["suffix == \"channels\""], "channels", &["anat", "eeg"], Some("eeg")
    )]
    #[case::overlay_matches_the_other(
        &["suffix == \"channels\"", "datatype == \"anat\""], "channels", &["anat", "eeg"],
        Some("eeg")
    )]
    #[case::phenotype_matches_the_other(
        &["suffix == \"lab\""], "channels", &["eeg", "phenotype"], Some("eeg")
    )]
    #[case::an_adapter_describes_it(
        &["suffix == \"timeseries\""], "timeseries", &["anat", "func"], Some("func")
    )]
    #[case::bids_matches_both(&["suffix == \"channels\""], "channels", &["eeg", "meg"], None)]
    #[case::not_bids_in_one(
        &["suffix == \"lab\"", "datatype == \"anat\""], "lab", &["anat", "eeg"], Some("anat")
    )]
    #[case::not_bids_in_any(&["suffix == \"lab\""], "lab", &["anat", "eeg", "phenotype"], None)]
    #[case::only_phenotype_matches(&["suffix == \"lab\""], "groups", &["func", "phenotype"], None)]
    #[case::overlay_matches_any_tsv(
        &["datatype == \"anat\"", "extension == \".tsv\""], "groups", &["anat", "func"], None
    )]
    #[case::overlay_gives_the_path(
        &["path == \"/lab.tsv\"", "datatype == \"anat\""], "lab", &["anat", "func"], Some("anat")
    )]
    #[case::overlay_gives_a_pattern(
        &["match(suffix, \"^lab\")", "datatype == \"anat\""], "lab", &["anat", "func"],
        Some("anat")
    )]
    fn a_file_belongs_to_the_datatype_bids_describes_it_under(
        #[case] selectors: &[&str],
        #[case] suffix: &str,
        #[case] datatypes: &[&str],
        #[case] expected: Option<&str>,
    ) {
        let tabular = with_overlay_rule(selectors);
        let path = format!("/{suffix}.tsv");
        let file = FileContext {
            path: &path,
            suffix: Some(suffix),
            extension: Some(".tsv"),
            dataset_type: Some("derivative"),
            ..Default::default()
        };

        let datatype = tabular.infer_datatype(&file, datatypes);

        assert_eq!(datatype, expected);
    }

    /// Only a leading `<entity>-` is a prefix. A dash further in, or one after a character
    /// class, belongs to the value.
    #[rstest::rstest]
    #[case::entity("^sub-[0-9a-zA-Z+]+$", Some("sub-"))]
    #[case::a_class_comes_first("^[0-9]+-[0-9]+$", None)]
    #[case::not_anchored("sub-[0-9a-zA-Z+]+$", None)]
    #[case::no_dash("^[0-9]+$", None)]
    fn a_pattern_fixes_an_entity_prefix(#[case] pattern: &str, #[case] expected: Option<&str>) {
        let prefix = id_prefix(pattern);

        assert_eq!(prefix.as_deref(), expected);
    }

    /// Every rule name maps to the intended table name.
    #[test]
    fn table_names_are_as_expected() {
        let t = Tabular::load(&schema());
        let names: HashSet<&str> = t.tables().iter().map(|s| s.table.as_str()).collect();
        for expected in [
            "participants",
            "samples",
            "scans",
            "sessions",
            "phenotype",
            "events",
            "behavioral",
            "eeg_channels",
            "eeg_electrodes",
            "emg_channels",
            "emg_electrodes",
            "ieeg_channels",
            "ieeg_electrodes",
            "meg_channels",
            "motion_channels",
            "nirs_channels",
            "nirs_optodes",
            "asl_context",
            "blood",
            "physio",
            "physio_events",
            "descriptions",
            "segmentation_lookup",
        ] {
            assert!(
                names.contains(expected),
                "missing table {expected}; got {names:?}"
            );
        }
        // 23 rules → 23 tables (the 5 conditional rules overlay their bases). This also pins
        // uniqueness: 23 distinct expected names all present in a 23-element list leaves no
        // room for two specs to share a table name.
        assert_eq!(t.tables().len(), 23, "tables: {names:?}");
    }

    #[test]
    fn no_table_has_duplicate_columns() {
        let t = Tabular::load(&schema());
        for spec in t.tables() {
            let mut seen = HashSet::new();
            for c in &spec.columns {
                assert!(
                    seen.insert(&c.name),
                    "table {} has duplicate column {}",
                    spec.table,
                    c.name
                );
            }
        }
    }

    /// Bug #2 fix: the `acq_time__scans` key resolves to header `acq_time`.
    #[test]
    fn scans_has_acq_time_not_the_schema_key() {
        let t = Tabular::load(&schema());
        let scans = t.tables().iter().find(|s| s.table == "scans").unwrap();
        assert!(scans.columns.iter().any(|c| c.name == "acq_time"));
        assert!(!scans.columns.iter().any(|c| c.name.contains("__")));
        assert_eq!(scans.identity, RowIdentity::PerFile);
    }

    /// Bug #1 fix: events gets its real schema columns, not just onset/duration.
    #[test]
    fn events_has_full_columns() {
        let t = Tabular::load(&schema());
        let events = t.tables().iter().find(|s| s.table == "events").unwrap();
        let names: HashSet<&str> = events.columns.iter().map(|c| c.name.as_str()).collect();
        for c in [
            "onset",
            "duration",
            "trial_type",
            "response_time",
            "stim_file",
            "HED",
        ] {
            assert!(names.contains(c), "events missing {c}: {names:?}");
        }
    }

    /// The physio overlay: PhysioColumns ∪ PhysioEyeTracking in one table.
    #[test]
    fn physio_overlay_unions_columns() {
        let t = Tabular::load(&schema());
        let physio = t.tables().iter().find(|s| s.table == "physio").unwrap();
        let names: Vec<&str> = physio.columns.iter().map(|c| c.name.as_str()).collect();
        // base columns come first, overlay after
        assert_eq!(
            names,
            vec![
                "cardiac",
                "respiratory",
                "trigger",
                "timestamp",
                "x_coordinate",
                "y_coordinate",
                "pupil_size",
            ]
        );
        assert!(
            physio.rule_ids.len() >= 2,
            "expected overlay rules: {:?}",
            physio.rule_ids
        );
    }

    /// Blood: base + 4 conditional overlays collapse into one `blood` table.
    #[test]
    fn blood_conditional_rules_overlay_one_table() {
        let t = Tabular::load(&schema());
        let blood = t.tables().iter().find(|s| s.table == "blood").unwrap();
        assert!(blood.rule_ids.len() >= 4, "rule_ids: {:?}", blood.rule_ids);
        let names: HashSet<&str> = blood.columns.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains("time"));
        assert!(names.contains("plasma_radioactivity"));
        assert!(names.contains("whole_blood_radioactivity"));
    }

    /// Column types resolve through anyOf and definition.Format.
    #[test]
    fn column_types_resolve() {
        let t = Tabular::load(&schema());
        let events = t.tables().iter().find(|s| s.table == "events").unwrap();
        let onset = events.columns.iter().find(|c| c.name == "onset").unwrap();
        assert_eq!(onset.sql_type, "DOUBLE");
        // participants.age is a definition.Format=number column.
        let parts = t
            .tables()
            .iter()
            .find(|s| s.table == "participants")
            .unwrap();
        let age = parts.columns.iter().find(|c| c.name == "age").unwrap();
        assert_eq!(age.sql_type, "DOUBLE");
    }

    /// End-to-end routing for representative files.
    #[test]
    fn routing() {
        let t = Tabular::load(&schema());

        let participants = FileContext {
            path: "/participants.tsv",
            suffix: Some("participants"),
            extension: Some(".tsv"),
            ..Default::default()
        };
        assert_eq!(
            t.route(&participants).map(|s| s.table.as_str()),
            Some("participants")
        );

        let eeg_ch = FileContext {
            path: "/sub-01/eeg/sub-01_task-x_channels.tsv",
            datatype: Some("eeg"),
            suffix: Some("channels"),
            extension: Some(".tsv"),
            ..Default::default()
        };
        assert_eq!(
            t.route(&eeg_ch).map(|s| s.table.as_str()),
            Some("eeg_channels")
        );

        // A physio file without the eyetrack sidecar → physio, one matching rule.
        let physio = FileContext {
            path: "/sub-01/func/sub-01_task-x_physio.tsv.gz",
            datatype: Some("func"),
            suffix: Some("physio"),
            extension: Some(".tsv.gz"),
            ..Default::default()
        };
        assert_eq!(t.route(&physio).map(|s| s.table.as_str()), Some("physio"));
        assert_eq!(t.matching_rules(&physio).len(), 1);

        // With the eyetrack sidecar → still physio, now two matching rules.
        let sidecar = serde_json::json!({ "PhysioType": "eyetrack" });
        let eye = FileContext {
            sidecar: &sidecar,
            ..physio
        };
        assert_eq!(t.route(&eye).map(|s| s.table.as_str()), Some("physio"));
        assert_eq!(t.matching_rules(&eye).len(), 2);

        // A motion.tsv has no tabular_data rule → no route (handled specially).
        let motion = FileContext {
            path: "/sub-01/motion/sub-01_task-x_tracksys-y_motion.tsv",
            datatype: Some("motion"),
            suffix: Some("motion"),
            extension: Some(".tsv"),
            ..Default::default()
        };
        assert!(t.route(&motion).is_none());
    }
}
