//! Generating the DuckDB schema from the BIDS schema.
//!
//! bidslake does not hardcode its tables — it derives them from the vendored
//! BIDS `schema.json` (embedded via `SCHEMA_JSON`). That file is an *instance*
//! of the BIDS **metaschema**, which defines the structure of concepts like
//! entities, datatypes, suffixes, and modalities. Reading those `objects.*` and
//! `rules.*` sections is how [`Schema`] stays faithful to whatever BIDS version
//! is vendored.
//!
//! ## The column model
//!
//! For each generated table, [`Schema`] stores three things:
//! - `table_definitions`: the `CREATE TABLE` text.
//! - `table_columns`: a `Vec<(col_name, col_type, json_key)>` — the ordered
//!   columns that ingestion writes to. `json_key` is the key looked up in the
//!   input JSON row for that column (see [`Schema::insert`]).
//! - `primary_keys`: the PK columns, used to build the idempotency guard and to replace rows.
//!
//! ### Insert-by-`json_key`, with `other_data` overflow
//!
//! [`Schema::insert`] takes a `serde_json` object (one row) and fills each column from
//! the key spelled exactly as its `json_key` (or `col_name`). BIDS names are
//! case-sensitive, so `taskname` is not `TaskName`. The one exception is a pair of
//! BIDS names DuckDB cannot tell apart, which share a column (see `ColumnClaims`).
//! Any input key that is *not* claimed by a column, or that lost its column to a
//! better spelling in the same row, lands in the table's `other_data JSON` column, so
//! nothing is dropped — unless the ingestion policy declares the table's undeclared
//! columns `catalog`, in which case there is no `other_data` column and the file on
//! disk is the record of them. The INSERT SQL is built once per table
//! (`build_insert_statements`) and executed via `prepare_cached`, so
//! DuckDB reuses one compiled plan across every row of that table.
//!
//! ## The BIDS-concept columns
//!
//! `generated_bids_columns` builds the concept select items — one per BIDS entity
//! (`sub`, `ses`, `task`, `run`, …) plus `datatype`, `suffix`, `extension`, `modality`
//! and `pseudofile` — as regexes over `file_path`, again out of `objects.entities` /
//! `objects.datatypes` / `rules.modalities`. They land on the `all_files` view over
//! `file_registry`, computed on read and never written, so a caller filters by BIDS
//! concept (`WHERE task = 'rest'`) instead of by path regex. A table keyed by `file_id`
//! carries none of them and joins the view to reach them (ADR 0006).
//!
//! Where a term map can project a concept, its select item is wrapped
//! `COALESCE(<the projection>, <the regex>)` over the physical `projected JSON` column
//! (ADR 0002), since a term-mapped path (`sub-01/mri/wmparc.mgz`) carries almost none of
//! its concepts in its name. With no term map the wrapping is absent and the DDL is byte
//! for byte what a plain-BIDS run emits.
//!
//! An adapter *data* table is the third case: it holds ingested rows with no path to
//! regex, so the concepts its ingestion policy lists are physical `TEXT` columns the ingest
//! writes ([`Ingestion::materialized_concepts`]) — from `seed_row` on the reader path, and as
//! literals in the generated SELECT on the `matrix` engine's.
//!
//! The static tables `bvals`/`bvecs` and `file_associations` live in the parent
//! [`crate::schema`] module, not here.

use super::described;
use super::description::{description_fields, field_rules};
use super::formats;
use super::ingestion::{Ingestion, Undeclared};
use super::recording::Recordings;
use super::senses::Senses;
use super::tabular::{ColumnSpec, RowIdentity, TableSpec, Tabular};
use crate::db::duck;
use anyhow::{Context as _, Result, anyhow};
use duckdb::Connection;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

/// The vendored BIDS schema, embedded at compile time. An instance of the BIDS
/// metaschema; its `objects.*` and `rules.*` sections drive table generation.
const SCHEMA_JSON: &str = bids_schema::SCHEMA_JSON;

/// The key of the row's own `file_id` in a row of `sidecars`. Its other keys are those of JSON
/// files, and a `file_id` can be among them. That one goes to `other_data`, because this key ranks
/// first for the column (see [`ColumnClaims`]).
pub(crate) const SIDECARS_FILE_ID: &str = "sidecars.file_id";

/// One overlay applied to the base schema. Its provenance is stamped into
/// `bidslake_overlays` (see [`crate::db::BidsDb`]).
#[derive(Clone, Debug)]
pub struct AppliedOverlay {
    /// How the overlay was named: a bundled pipeline name (`fmriprep`) or a file path.
    pub source: String,
    /// The overlay's parsed JSON content, kept verbatim for reproducibility.
    pub content: Value,
}

/// The DuckDB table model generated from one BIDS schema document, plus the policy that
/// shaped it.
///
/// Built by [`Schema::load`] and its wider forms, which merge any overlays, validate what
/// those overlays add against the BIDS metaschema, and then compile everything the write path
/// needs **once**: the `CREATE TABLE` text per table, the ordered write columns with the JSON
/// key each is filled from, the primary keys, and the INSERT statement built from those. An
/// instance is immutable afterwards — nothing here is recomputed per row, which is the whole
/// reason the ingest holds one for the run rather than consulting the schema JSON.
///
/// The policy is part of the object, not a later argument: the [`Ingestion`] policy decides
/// which tables materialize concept columns and which get an `other_data` column at all, and
/// the term maps decide which concept expressions consult a stored projection. Both are read
/// during generation, so a `Schema` cannot be re-pointed at a different policy — load another
/// one instead.
#[derive(Clone, Debug)]
pub struct Schema {
    schema: Value,
    /// The schema-driven tabular model (which tables exist, their columns). Drives
    /// generation of every table that comes from `rules.tabular_data`.
    tabular: Tabular,
    /// The headerless continuous recordings, derived from `rules.sidecars` and
    /// `meta.associations` (see [`super::recording`]).
    recordings: Recordings,
    /// Which files use a further sense of a metadata field (see [`super::senses`]).
    senses: Senses,
    table_definitions: HashMap<String, String>,
    /// Views over the generated tables, emitted after every table so their bases exist.
    /// Keyed by view name; `CREATE OR REPLACE`, so a later, wider run redefines rather than
    /// being refused (docs/adr/0006).
    view_definitions: HashMap<String, String>,
    /// The views that list rows by the images they describe, and the tables that feed each one
    /// (docs/adr/0003). Kept apart from `view_definitions` because their text depends on the
    /// catalog as well: see [`Self::create_views_sql`].
    described_views: BTreeMap<String, Vec<described::Source>>,
    table_columns: HashMap<String, Vec<(String, String, String)>>, // table -> [(col_name, col_type, json_key)]
    /// Which source keys fill which of [`Self::table_columns`], per table: see
    /// [`ColumnClaims`].
    ///
    /// Derived, never set directly — see [`Schema::set_table_columns`]. Precomputed because
    /// the alternative is rebuilding it — one entry per column, and `sidecars` has a column
    /// per BIDS metadata field — for every row on the bulk-insert path.
    table_claims: HashMap<String, ColumnClaims>,
    primary_keys: HashMap<String, Vec<String>>, // table -> [pk_col_names]
    insert_sql: HashMap<String, String>,        // table -> prebuilt INSERT statement
    // table -> the same statement as `INSERT OR REPLACE`, for the writers that must
    // refresh a row rather than defer to whatever wrote it first.
    replace_sql: HashMap<String, String>,
    /// The overlays merged into this schema, in application order (empty if none).
    overlays: Vec<AppliedOverlay>,
    /// Ingestion policy (read/catalog/ignore + per-table materialized concepts). Empty for a
    /// plain BIDS ingest, in which case every table uses the virtual regex concept columns.
    ingestion: Ingestion,
    /// BIDS concepts some configured term map is capable of projecting, unioned across
    /// them (see [`bids_schema::term_map::TermMap::projectable_concepts`]). Empty for a
    /// plain BIDS ingest.
    ///
    /// Derived from the term maps rather than declared: a term map already states what
    /// it projects, so a second declaration would be a second source of truth. It is
    /// needed at *generation* time — it decides which concept columns consult the
    /// stored projection — which is why it is threaded in alongside the ingestion
    /// policy rather than set later.
    projected_concepts: std::collections::BTreeSet<String>,
}

impl Schema {
    /// Load the schema and generate the table model. `Some(path)` reads a
    /// user-supplied schema.json — fallible, so a missing or malformed file is an
    /// `Err` rather than a panic. `None` uses the embedded schema, a build
    /// invariant that is `.expect()`ed.
    pub fn load(schema_path: Option<&str>) -> anyhow::Result<Self> {
        Self::load_with_overlays(schema_path, &[])
    }

    /// Load the schema, deep-merging any additive `overlays` (see
    /// [`bids_schema::overlay`]) onto the base before generating the table model, then
    /// validating the merged schema against the BIDS metaschema. A conflicting or
    /// non-conformant overlay is an `Err`. Merged fragments need no further handling
    /// here: the generators below all read the schema `Value`.
    pub fn load_with_overlays(
        schema_path: Option<&str>,
        overlays: &[AppliedOverlay],
    ) -> anyhow::Result<Self> {
        Self::load_full(schema_path, overlays, Ingestion::base(), &[])
    }

    /// Like [`Self::load_with_overlays`], but also attaches an [`Ingestion`] policy and the
    /// `term_maps` that will be used for the ingest. Tables whose ingestion policy declares
    /// materialized `concepts` get physical concept columns (adapter data tables); all other
    /// tables keep the virtual regex columns. Both must be set before table generation, so
    /// they are threaded in here.
    ///
    /// `term_maps` are consulted only for
    /// [`projectable_concepts`](bids_schema::term_map::TermMap::projectable_concepts) — which
    /// generated columns on the file registry must consult a stored projection. Pass `&[]`
    /// for a plain BIDS ingest, which then produces byte-identical DDL to before this
    /// existed.
    pub fn load_full(
        schema_path: Option<&str>,
        overlays: &[AppliedOverlay],
        ingestion: Ingestion,
        term_maps: &[bids_schema::term_map::TermMap],
    ) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let mut schema: Value = match schema_path {
            Some(path) => {
                let content = std::fs::read_to_string(path)
                    .with_context(|| format!("reading schema file {path}"))?;
                serde_json::from_str(&content)
                    .with_context(|| format!("parsing schema file {path}"))?
            }
            None => serde_json::from_str(SCHEMA_JSON).expect("embedded schema.json must parse"),
        };

        // The always-applied overlay rides with the *embedded* schema only: it mirrors one
        // upstream draft against one pinned base, and a caller who supplied their own
        // `--schema` has opted out of that base (see `overlay::always_applied_overlay`). It is
        // merged as an overlay rather than folded into the base so that what it adds is
        // metaschema-checked like any other overlay's additions.
        //
        // It is deliberately *not* carried in `self.overlays`. That list is what
        // `db::stamp_schema` writes to `bidslake_overlays`, and what sets `overlay_digest`
        // non-NULL — it answers "what did the caller augment this catalog with", and folding in
        // something every catalog gets would make the answer never "nothing". Reproducibility
        // does not depend on it: `stamp_schema` also stores the whole merged document as
        // `effective_schema`, so the surface vocabulary is on the catalog either way.
        let mut applied: Vec<AppliedOverlay> = Vec::with_capacity(overlays.len() + 1);
        if schema_path.is_none() {
            applied.push(AppliedOverlay {
                source: bids_schema::overlay::ALWAYS_APPLIED_OVERLAY_NAME.to_string(),
                content: bids_schema::overlay::always_applied_overlay(),
            });
        }
        applied.extend(overlays.iter().cloned());

        // The schema without the overlays. It is kept to validate only what they *add* (a
        // caller's `--schema` base may deviate from the bundled release's metaschema), and to
        // tell BIDS's own rules from theirs.
        let base = schema.clone();
        if !applied.is_empty() {
            // `merge_all`, not a fold of `merge_into`: applying the overlays as a *set* is what
            // makes `--adapter fmriprep --adapter freesurfer` and the reverse produce the same
            // schema. A fold appends array elements in the order the overlays arrive, so any
            // two that extend one array — `rules.entities` above all, the BIDS entity ordering
            // — would order it by argv. It also names the failing overlay itself, which is why
            // the per-overlay context is gone from here.
            bids_schema::overlay::merge_all(
                &mut schema,
                applied
                    .iter()
                    .map(|overlay| (overlay.source.as_str(), &overlay.content)),
            )
            .context("merging schema overlays")?;
            bids_schema::overlay::validate_effective(&base, &schema)
                .context("validating augmented schema against the BIDS metaschema")?;
        }

        // Of the overlays, the tabular model has to know the ones bidslake ships, because their
        // rules come before the caller's.
        let bundled: Vec<&Value> = applied
            .iter()
            .map(|overlay| &overlay.content)
            .filter(|content| bids_schema::overlay::is_bundled(content))
            .collect();
        let tabular = Tabular::load_with_overlays(&base, &bundled, &schema);
        let recordings = Recordings::load_with_overlays(&base, &schema, &tabular);
        let senses = Senses::load(&schema);
        let mut instance = Schema {
            schema,
            tabular,
            recordings,
            senses,
            table_definitions: HashMap::new(),
            table_columns: HashMap::new(),
            table_claims: HashMap::new(),
            primary_keys: HashMap::new(),
            view_definitions: HashMap::new(),
            described_views: BTreeMap::new(),
            insert_sql: HashMap::new(),
            replace_sql: HashMap::new(),
            overlays: overlays.to_vec(),
            ingestion,
            projected_concepts: term_maps
                .iter()
                .flat_map(|tm| tm.projectable_concepts())
                .collect(),
        };
        instance.generate_definitions()?;
        instance.build_insert_statements();
        Ok(instance)
    }

    /// The overlays merged into this schema, in application order (empty if none).
    pub fn overlays(&self) -> &[AppliedOverlay] {
        &self.overlays
    }

    /// The ingestion policy attached to this schema (empty for a plain BIDS ingest).
    pub fn ingestion(&self) -> &Ingestion {
        &self.ingestion
    }

    /// The BIDS concepts this schema's term maps can project, sorted. Empty for a
    /// plain BIDS ingest, in which case the registry stores no projection at all.
    pub fn projected_concepts(&self) -> Vec<String> {
        self.projected_concepts.iter().cloned().collect()
    }

    /// Every column this schema would put on the file registry: the generated
    /// concept columns (entity names, `datatype`, `suffix`, `extension`, `modality`,
    /// `pseudofile`) plus `projected` when a term map supplies one.
    ///
    /// Exists so an *existing* catalog can be checked against what this run expects.
    /// Tables are created `IF NOT EXISTS`, so a catalog's registry keeps the shape
    /// the first run gave it while datasets accumulate across runs (ADR 0002) —
    /// and a later run whose overlays or term maps are wider has nowhere to put the
    /// difference. Derived from the same call that emits the DDL, so the two cannot
    /// drift.
    pub fn registry_concept_columns(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .generated_bids_columns(true)
            .into_iter()
            .map(|c| c.name)
            .collect();
        if !self.projected_concepts.is_empty() {
            names.push("projected".to_string());
        }
        names
    }

    /// The schema-driven tabular model — which tables exist and their columns,
    /// plus selector-based routing. Used by the ingest pipeline.
    pub fn tabular(&self) -> &Tabular {
        &self.tabular
    }

    /// The headerless continuous recordings this schema declares, derived from
    /// `rules.sidecars` and `meta.associations` (see [`super::recording`]). The
    /// ingest consults this to defer a recording to the recordings flush, where its
    /// column names are resolved from the sidecar or its channels file.
    pub fn recordings(&self) -> &Recordings {
        &self.recordings
    }

    /// Which files use a further sense of a metadata field (see [`super::senses`]). The ingest
    /// consults this to store a sidecar's field in the column of the sense it has there.
    pub fn senses(&self) -> &Senses {
        &self.senses
    }

    /// The BIDS datatype directory names (`func`, `anat`, `eeg`, `phenotype`, …)
    /// from `objects.datatypes`. Ingestion uses these to derive a file's datatype
    /// from its path for selector evaluation. Delegates to the shared owner in
    /// `bids-schema` (single source of truth).
    pub fn datatypes(&self) -> Vec<String> {
        bids_schema::datatypes::datatypes(&self.schema)
    }

    /// The raw parsed BIDS schema JSON — for the shared `bids_schema` helpers
    /// (`SchemaIndex`, `FileContext`, association resolution).
    pub fn raw(&self) -> &Value {
        &self.schema
    }

    /// The schema's `meta.associations` object (the schema-driven association definitions).
    pub fn associations(&self) -> &Value {
        &self.schema["meta"]["associations"]
    }

    /// Precompute the INSERT statement for every table once, so ingestion never
    /// rebuilds the (identical, per-table) SQL string per row. Combined with
    /// `prepare_cached` at execution time, this reuses the compiled plan across
    /// all rows of a table.
    fn build_insert_statements(&mut self) {
        let tables: Vec<String> = self.table_columns.keys().cloned().collect();
        for table in tables {
            if let Some(sql) = self.build_insert_sql(&table, true) {
                self.insert_sql.insert(table.clone(), sql);
            }
            if let Some(sql) = self.build_insert_sql(&table, false) {
                self.replace_sql.insert(table, sql);
            }
        }
    }

    /// Record a table's write columns, keeping the derived key index in step. The only
    /// way `table_columns` is populated, so the two cannot drift.
    fn set_table_columns(&mut self, table: &str, fields: Vec<(String, String, String)>) {
        self.set_table_columns_with_aliases(table, fields, &HashMap::new());
    }

    /// [`Self::set_table_columns`] for a table some of whose columns stand for more than one
    /// source spelling: `aliases` maps a column's `json_key` to the other keys that fill it,
    /// best first (see [`ColumnClaims`]).
    fn set_table_columns_with_aliases(
        &mut self,
        table: &str,
        fields: Vec<(String, String, String)>,
        aliases: &HashMap<String, Vec<String>>,
    ) {
        self.table_claims
            .insert(table.to_string(), ColumnClaims::new(&fields, aliases));
        self.table_columns.insert(table.to_string(), fields);
    }

    /// The write-path column names of `table`, in the order [`Self::row_values`] returns
    /// them. Positional, so a caller can line a shaped row up with the columns it fills.
    ///
    /// `None` — not an empty list — for a table this schema did not generate, which includes
    /// every static table and every view.
    pub fn write_columns(&self, table: &str) -> Option<Vec<String>> {
        self.table_columns
            .get(table)
            .map(|fields| fields.iter().map(|(name, _, _)| name.clone()).collect())
    }

    /// The columns of `table`'s primary key. Empty for a table that has none.
    pub fn primary_key(&self, table: &str) -> &[String] {
        self.primary_keys.get(table).map_or(&[], Vec::as_slice)
    }

    /// Whether `table` has a dedicated column for the source field `key` — equivalently,
    /// whether a value under `key` can reach a column of its own rather than the
    /// `other_data` overflow. Matched exactly, as BIDS names are: the only other spellings
    /// a column takes are the aliases `ColumnClaims` records.
    ///
    /// `false` for a table this schema did not generate, so an unknown name reads as
    /// "declares nothing" rather than erroring. Worth knowing at the one call site: the
    /// sidecar path uses this to *drop* keys under an `undeclared: catalog` policy, where a
    /// mistyped table name would empty the row instead of failing.
    pub fn declares(&self, table: &str, key: &str) -> bool {
        self.table_claims
            .get(table)
            .is_some_and(|claims| claims.column_of(key).is_some())
    }

    /// Build the row-at-a-time write statement for a table from its column and
    /// primary-key metadata.
    ///
    /// `guard` picks which of the two a table needs. With it, `INSERT … WHERE NOT EXISTS
    /// (<pk>)` — first writer wins, which is what makes a walk's stub rows safe to issue
    /// repeatedly. Without it, `INSERT OR REPLACE` — last writer wins, for a row a
    /// re-index is meant to *refresh* from its source file rather than leave stale.
    fn build_insert_sql(&self, table_name: &str, guard: bool) -> Option<String> {
        let fields = self.table_columns.get(table_name)?;
        // Quote every column identifier: tabular headers include DuckDB reserved
        // words (`type`, `index`, `group`, `time`) and case-sensitive names (`HED`).
        let col_names: Vec<String> = fields.iter().map(|(n, _, _)| quote_ident(n)).collect();
        // No casts: `row_values` has already read each value as its column's type.
        let selects: Vec<String> = (1..=fields.len()).map(|i| format!("${i}")).collect();

        let verb = if guard { "INSERT" } else { "INSERT OR REPLACE" };
        let mut sql = format!(
            "{verb} INTO {} ({}) SELECT {}",
            table_name,
            col_names.join(", "),
            selects.join(", ")
        );

        // Idempotency guard: skip the row if a matching primary key already
        // exists (safe re-indexing). Kept for correctness; made cheap by caching.
        if guard
            && let Some(pks) = self.primary_keys.get(table_name)
            && !pks.is_empty()
        {
            let where_clauses: Vec<String> = pks
                .iter()
                .map(|pk| {
                    let idx = fields
                        .iter()
                        .position(|(name, _, _)| name == pk)
                        .expect("Primary key column not found in fields");
                    format!("{} = ${}", quote_ident(pk), idx + 1)
                })
                .collect();

            sql.push_str(&format!(
                " WHERE NOT EXISTS (SELECT 1 FROM {} WHERE {})",
                table_name,
                where_clauses.join(" AND ")
            ));
        }

        Some(sql)
    }

    fn generate_definitions(&mut self) -> Result<()> {
        // Every table that comes from `rules.tabular_data` is generated by one
        // generic path from the schema-driven [`Tabular`] model. This is what makes
        // `participants`, `sessions`, `scans`, `events`, and the per-modality tables
        // correct: their columns (and the true TSV header for each, e.g. `acq_time`
        // not the schema key `acq_time__scans`) are resolved from the schema rather
        // than hand-listed.
        let specs: Vec<TableSpec> = self.tabular.tables().to_vec();
        for spec in &specs {
            self.generate_tabular_table(spec);
        }

        // A headerless continuous recording the schema gives no `tabular_data` column
        // rule (`motion`, `stim`) has data-defined columns — from the sidecar `Columns`
        // array, or the associated `_channels.tsv` — so it becomes a bare row table:
        // everything lands in `other_data`, untyped. (The concept columns are not here;
        // they moved to the `all_files` view, docs/adr/0006.)
        //
        // Which recordings those are is *derived*, never listed. A recording whose
        // columns the schema does declare (`physio`, `physio_events`) was generated by
        // the loop above, and generating it again here would silently replace that
        // definition with a bare one — `table_definitions` is keyed by table name and
        // the last writer wins. That is reachable: an overlay may declare columns for a
        // recording, and BIDS may grow a `motionColumns` rule beside `motionChannels`.
        let recordings: Vec<_> = self.recordings.iter().cloned().collect();
        for rec in &recordings {
            if specs.iter().any(|s| s.table == rec.table) {
                continue;
            }
            self.generate_tabular_table(&TableSpec {
                table: rec.table.clone(),
                columns: Vec::new(),
                identity: RowIdentity::PerRow,
                file_based: true,
                rule_ids: Vec::new(),
            });
        }

        // `sidecars` is not a tabular file — it is the merged JSON-sidecar
        // metadata, generated from `objects.metadata`.
        self.generate_sidecars_table();

        // Dataset Description (JSON, not tabular).
        self.generate_dataset_description_def()?;

        // The file registry and its data-file view (docs/adr/0006). Generated rather than
        // static DDL because both depend on the schema: the view carries the BIDS-concept
        // columns, and the `projected` column exists only when a term map is configured.
        self.generate_file_registry_def();

        // Views that re-key a table's rows onto the data files they describe (docs/adr/0003).
        self.described_views = self.find_described_views()?;
        Ok(())
    }

    /// The views that the ingestion policy asks for ([`describes`] with a `view`), each with the
    /// tables that feed it.
    ///
    /// A view answers "these rows, but keyed by the file they are *about*": a confounds
    /// table's rows keyed by the BOLD image, a gradient file's rows keyed by the diffusion
    /// image. The many-to-many lives in `file_associations` and is resolved there at query
    /// time, rather than being flattened at ingest by storing the rows once per described
    /// file — one inherited `dwi.bval` covers 20 images in `ds114`, and duplicating is both
    /// wasteful and a second copy to keep true.
    ///
    /// One template covers every case, because a `describes` block names exactly one
    /// association: the join is one-to-one, so there is nothing to aggregate. `t.* EXCLUDE`
    /// carries the payload columns through without the generator needing to know them,
    /// which is what lets it serve static tables (`bvals`) and schema-generated ones
    /// (`fmriprep_confounds`) with the same code.
    ///
    /// Fails if two tables that share a view do not agree on what its rows and columns mean
    /// (see [`described::disagreement`]).
    ///
    /// [`describes`]: super::ingestion::Describes
    fn find_described_views(&self) -> Result<BTreeMap<String, Vec<described::Source>>> {
        let mut views = described::views(&self.ingestion);
        for (view, sources) in &mut views {
            // An adapter can declare a policy for a table its overlay does not create — a
            // fragment applied without its overlay, or a rule the schema no longer carries.
            // Emitting a view over a missing table would fail `create_tables` for everyone.
            sources.retain(|source| self.has_table(&source.table));
            for (i, b) in sources.iter().enumerate() {
                for a in &sources[..i] {
                    let spec = |table: &str| self.tabular.table(table);
                    if let Some(why) = described::disagreement(a, b, self.associations(), spec) {
                        return Err(anyhow!(
                            "tables `{}` and `{}` both feed the view `{view}`, but {why}. The \
                             view lists the rows of both under the same column names. Give one \
                             of them a view of its own, or make them agree.",
                            a.table,
                            b.table
                        ));
                    }
                }
            }
        }
        views.retain(|_, sources| !sources.is_empty());
        Ok(views)
    }

    /// Generate `file_registry` — one row per file the walk saw — and the `all_files` view
    /// over it (docs/adr/0006).
    ///
    /// The registry holds identity only. The BIDS-concept columns live on the **view**, not
    /// here, which is what makes widening the concept set a `CREATE OR REPLACE VIEW` rather
    /// than a table rebuild.
    fn generate_file_registry_def(&mut self) {
        let table = "file_registry";
        // `file_id` is a hash of the three identity columns (see `bids::file_id`), so it is
        // stable across runs and machines and needs no second UNIQUE constraint — which DuckDB
        // would anyway refuse to upsert against (ADR 0006).
        let mut columns = vec![
            "file_id UUID PRIMARY KEY".to_string(),
            "dataset_id TEXT".to_string(),
            "root_uri TEXT".to_string(),
            "file_path TEXT".to_string(),
            // The fate of a file bidslake tried to *read*, absorbed from the former
            // `tabular_files` table: `ingested` (its rows are in a data table), `on_disk` (a
            // compressed recording deliberately left as a file), `skipped` (a tabular file
            // the schema does not describe) or `failed` (it could not be read or inserted, so
            // this run stored none of its rows). NULL for a file there was never any reading to
            // report on — an image, say, has no reading to record.
            "status TEXT".to_string(),
            // What the walk observed about the file itself, as opposed to what its name or
            // contents say. Both NULL when the run was given `--no-stat`, and on a backend
            // that could not stat a particular file — a walk and a stat are two moments,
            // and a dataset can change between them.
            //
            // Deliberately not a checksum: hashing means *reading* every file, which is a
            // different order of cost from stat-ing it. Size and mtime answer "has this
            // changed since I looked", which is what a content-addressed workflow engine
            // and `verify` both actually ask.
            "size_bytes UBIGINT".to_string(),
            // Nanoseconds since the epoch, signed because a pre-1970 mtime is legal.
            "mtime_ns BIGINT".to_string(),
        ];
        let mut fields: Vec<(String, String, String)> = [
            ("file_id", "UUID"),
            ("dataset_id", "TEXT"),
            ("root_uri", "TEXT"),
            ("file_path", "TEXT"),
            ("status", "TEXT"),
            ("size_bytes", "UBIGINT"),
            ("mtime_ns", "BIGINT"),
        ]
        .iter()
        .map(|(n, t)| (n.to_string(), t.to_string(), n.to_string()))
        .collect();

        // Same condition as the per-file tables': the stored projection exists only when
        // some term map can supply a concept, so a plain BIDS catalog keeps a registry with
        // no `projected` column at all.
        let project = !self.projected_concepts.is_empty();
        if project {
            columns.push("projected JSON".to_string());
            fields.push((
                "projected".to_string(),
                "JSON".to_string(),
                "projected".to_string(),
            ));
        }

        self.table_definitions.insert(
            table.to_string(),
            format!(
                "CREATE TABLE IF NOT EXISTS {table} (\n    {}\n);",
                columns.join(",\n    ")
            ),
        );
        self.set_table_columns(table, fields);
        self.primary_keys
            .insert(table.to_string(), vec!["file_id".to_string()]);

        // `all_files`: the whole registry, widened with the BIDS-concept columns.
        //
        // Every walked file, not just data files, because the concepts are computed from
        // `file_path` and are just as meaningful for a `*_events.tsv` or a sidecar as for the
        // image they sit beside — and because the per-row data tables key on *tabular* files,
        // so this is the relation they join through to answer "which subject/task is this row
        // from?". Filtering to data files here would leave that question unanswerable for them.
        //
        let concepts: Vec<String> = self
            .generated_bids_columns(project)
            .iter()
            .map(ConceptColumn::as_select_item)
            .collect();
        self.view_definitions.insert(
            "all_files".to_string(),
            format!(
                "CREATE OR REPLACE VIEW all_files AS\n  SELECT *,\n         {}\n  FROM {table};",
                concepts.join(",\n         ")
            ),
        );
        // The one view. "Just the data files" is an `extension` predicate spelled by the
        // caller (`datatype` does not discriminate: a sidecar sits in its image's datatype
        // directory) — short enough not to earn a second view that could drift from this
        // one's concept expressions.
    }

    /// Generate one table from a schema-derived [`TableSpec`]: DDL, the write-path
    /// column list, and the primary key. This single path replaces the former
    /// hand-written `participants`/`sessions`/`scans` generators.
    ///
    /// Structural (base) columns depend on the row identity: `PerFile` (scans) and
    /// `PerRow` carry `file_id`, and `PerEntity` (participants/samples/sessions) are keyed
    /// by `dataset_id` and their ids. The rule's own columns follow, each written under its
    /// true TSV header, with any header already represented by a base column skipped.
    fn generate_tabular_table(&mut self, spec: &TableSpec) {
        let mut columns: Vec<String> = Vec::new();
        let mut fields: Vec<(String, String, String)> = Vec::new();
        let mut pk: Vec<String> = Vec::new();
        let mut trailing: Vec<String> = Vec::new();
        // Rule-column headers already represented by a structural base column.
        let mut skip: std::collections::HashSet<&str> = std::collections::HashSet::new();

        let base =
            |columns: &mut Vec<String>, fields: &mut Vec<(String, String, String)>, name: &str| {
                columns.push(format!("{} TEXT", name));
                fields.push((name.to_string(), "TEXT".to_string(), name.to_string()));
            };
        // The surrogate key every file-keyed table points at (docs/adr/0006). `UUID`
        // rather than `TEXT`, matching `file_registry.file_id` — and the difference is not
        // cosmetic: `UUID` is `PhysicalType::INT128`, so it keeps the integer join width and
        // the integer compression schemes a `TEXT` spelling of the same bits would forfeit.
        let file_key = |columns: &mut Vec<String>, fields: &mut Vec<(String, String, String)>| {
            columns.push("file_id UUID".to_string());
            fields.push((
                "file_id".to_string(),
                "UUID".to_string(),
                "file_id".to_string(),
            ));
        };
        // A column of the rule, under its true TSV header. Quoted because BIDS headers include
        // DuckDB reserved words (`type`, `index`, `group`, `time`, …) and case-sensitive names
        // (`HED`).
        let declared = |columns: &mut Vec<String>,
                        fields: &mut Vec<(String, String, String)>,
                        c: &ColumnSpec| {
            columns.push(format!("{} {}", quote_ident(&c.name), c.sql_type));
            fields.push((c.name.clone(), c.sql_type.clone(), c.name.clone()));
        };

        match &spec.identity {
            // `scans` — the BIDS `scans.tsv` table. One row per data file, keyed by the file
            // rather than by `(dataset_id, file_path)`: identity lives in `file_registry`, and
            // this table holds only what the TSV says *about* that file (`acq_time`, plus
            // whatever the schema and overlays declare).
            RowIdentity::PerFile => {
                file_key(&mut columns, &mut fields);
                pk = vec!["file_id".to_string()];
                trailing
                    .push("FOREIGN KEY (file_id) REFERENCES file_registry(file_id)".to_string());
                skip.insert("filename"); // the `filename` column IS the registry's file_path
            }
            // `participants`, `samples`, `sessions`. The key names the entity and not the file
            // that described it, so a second root's copy of the file lands on the same rows.
            RowIdentity::PerEntity { key, per_subject } => {
                base(&mut columns, &mut fields, "dataset_id");
                pk.push("dataset_id".to_string());
                if *per_subject {
                    base(&mut columns, &mut fields, "participant_id");
                    pk.push("participant_id".to_string());
                    skip.insert("participant_id");
                    trailing.push(
                        "FOREIGN KEY (dataset_id, participant_id) REFERENCES participants(dataset_id, participant_id)"
                            .to_string(),
                    );
                }
                for c in key {
                    declared(&mut columns, &mut fields, c);
                    pk.push(c.name.clone());
                    skip.insert(&c.name);
                }
            }
            RowIdentity::PerRow => {
                // The source file, by key. These tables key on *tabular* files (an
                // `*_events.tsv`, a `*_channels.tsv`), which are registry rows like any
                // other — so "which subject/task is this row from?" is answered by joining
                // `all_files`, not by concept columns of their own.
                file_key(&mut columns, &mut fields);
                // `row_idx` exists only where it means something. It carries the one thing a
                // SQL table cannot hold implicitly — the source file's line order — so a table
                // whose order is declared not load-bearing has nothing to put in it, and a
                // column of arbitrary labels would only invite `ORDER BY row_idx`.
                if self.ingestion.ordered(&spec.table) {
                    columns.push("row_idx BIGINT".to_string());
                    fields.push((
                        "row_idx".to_string(),
                        "BIGINT".to_string(),
                        "row_idx".to_string(),
                    ));
                }
            }
        }

        for c in &spec.columns {
            if !skip.contains(c.name.as_str()) {
                declared(&mut columns, &mut fields, c);
            }
        }

        // Overflow for any header without a dedicated column — unless the ingestion
        // policy declares this table's undeclared columns cataloged, in which case the
        // column is omitted outright. Omitting it (rather than leaving it NULL) is what
        // makes `row_values` drop those keys for free: it iterates `table_columns`, so
        // with no `other_data` field there is no branch to populate.
        if self.ingestion.undeclared(&spec.table) == Undeclared::Store {
            columns.push("other_data JSON".to_string());
            fields.push((
                "other_data".to_string(),
                "JSON".to_string(),
                "other_data".to_string(),
            ));
        }

        // Where a table's BIDS-concept columns come from — two cases here:
        //
        // - MATERIALIZED (physical `TEXT`, written by a reader) for adapter *data* tables,
        //   whose paths encode no BIDS entities. Marked by the ingestion policy's per-table
        //   `concepts` list. These tables hold reader output only, so there is nothing to
        //   regex out of a path even if they still carried one.
        // - NOWHERE, for every other table here. The virtual-regex columns live on the
        //   `all_files` view over `file_registry` instead: a table keyed by `file_id` has no
        //   `file_path` to compute them from, and one relation holding every file computes
        //   them once rather than per table (ADR 0006). "Which subject is this row from?" is
        //   a join. `projected` is a registry column for the same reason, so
        //   `ingest_projected` writes it in exactly one place.
        let concepts: Vec<String> = self.ingestion.materialized_concepts(&spec.table).to_vec();
        if !concepts.is_empty() {
            let existing: std::collections::HashSet<String> =
                fields.iter().map(|(n, _, _)| n.clone()).collect();
            for c in concepts {
                if existing.contains(&c) {
                    continue; // already a base/rule column (e.g. row_idx, a data column)
                }
                columns.push(format!("{} TEXT", quote_ident(&c)));
                fields.push((c.clone(), "TEXT".to_string(), c));
            }
        }

        // Which dataset a description is about. Every other per-row table leaves that to the
        // file its rows came from, but a `desc` label may have been explained by an adapter, and
        // those rows come from no file of the dataset. Last, where `ALTER TABLE` puts it in a
        // catalog that is older than the column (see `BidsDb::create_tables`).
        if spec.table == super::DESCRIPTIONS_TABLE && spec.identity == RowIdentity::PerRow {
            base(&mut columns, &mut fields, "dataset_id");
        }
        push_timezone_columns(&mut columns, &mut fields);

        if !pk.is_empty() {
            let quoted: Vec<String> = pk.iter().map(|name| quote_ident(name)).collect();
            columns.push(format!("PRIMARY KEY ({})", quoted.join(", ")));
        }
        columns.extend(trailing);

        let sql = format!(
            "CREATE TABLE IF NOT EXISTS {} (\n    {}\n);",
            spec.table,
            columns.join(",\n    ")
        );
        self.table_definitions.insert(spec.table.clone(), sql);
        let table = spec.table.clone();
        self.set_table_columns(&table, fields);
        if !pk.is_empty() {
            self.primary_keys.insert(spec.table.clone(), pk);
        }
    }

    /// Extract all metadata field definitions (`field name -> SQL type`) from
    /// schema.json.
    fn extract_metadata_fields(&self) -> HashMap<String, String> {
        let mut fields = HashMap::new();

        if let Some(metadata) = self.schema["objects"]["metadata"].as_object() {
            for (field_name, field_def) in metadata {
                fields.insert(field_name.clone(), json_type_to_sql(field_def));
            }
        }

        fields
    }

    // Type mapping lives in the module-level free functions `json_type_to_sql`
    // and `map_simple_type` (below), so `schema::tabular` can share them.

    /// Generate scans and sidecars tables
    /// Build the `GENERATED ALWAYS AS (…) VIRTUAL` column definitions that expose
    /// BIDS concepts on the `scans` table, derived from `file_path`.
    ///
    /// The column set is generated from the vendored BIDS schema (whose structure
    /// the BIDS *metaschema* defines), so it tracks the spec rather than being
    /// hardcoded:
    ///
    /// - **one column per entity** in `objects.entities`, named by the entity's
    ///   `name` (`task`, `sub`, `ses`, `run`, …). The value pattern follows the
    ///   entity's `format`. A `label` ends at the next `_`, `/` or `.`, as in
    ///   `read_entities`, whether BIDS allows it or not: a part of it could be the
    ///   label of another file. An `index` matches `[0-9]+`: a run `all`, read from
    ///   `code/run-all.sh`, would stop every query with `run = 1`. The match is
    ///   boundary-anchored (`(?:^|[_/])name-(value)`) so e.g. `rec-` never matches
    ///   inside `recording-…`, and `NULLIF(…, '')` yields SQL `NULL` when the entity is
    ///   absent (e.g. `ses` for a dataset without sessions — which is what lets one
    ///   query span a mixed pool).
    /// - **`datatype`** — the BIDS datatype directory (`func`, `anat`, …) from
    ///   `objects.datatypes`.
    /// - **`suffix`** — the trailing `_<suffix>` before the extension.
    /// - **`extension`** — the file extension (`.nii.gz`, `.tsv`).
    /// - **`modality`** — the broad modality (`mri`, `eeg`, …) mapped from the
    ///   datatype directory via `rules.modalities`, emitted as a `CASE`.
    ///
    /// Example emitted column (for the `task` entity):
    /// ```sql
    /// "task" VARCHAR GENERATED ALWAYS AS (
    ///     NULLIF(regexp_extract(file_path, '(?:^|[_/])task-([^_/.]+)', 1), '')
    /// ) VIRTUAL
    /// ```
    ///
    /// These are intentionally left out of `table_columns`, so [`Schema::insert`]
    /// neither lists nor binds them; DuckDB computes each from `file_path` at
    /// query time. Adding or changing entities is therefore a schema-file change
    /// with no impact on the write path.
    /// Wrap a generated concept expression so a stored term-map projection wins over
    /// the path regex, for the concepts some active term map can actually project.
    ///
    /// A BIDS filename *contains* its entities, so the regex is right for it and the
    /// projection is NULL. A term-mapped path (`sub-01/mri/wmparc.mgz`) contains
    /// almost none of them, so without this the projection a term map computed is
    /// discarded and the row reads as `seg`/`datatype`/`suffix` NULL.
    ///
    /// Only the projectable set is wrapped, because every wrapped column pays its COALESCE on
    /// every read — so the set is kept to the concepts some configured term map can actually
    /// supply rather than every concept column. With no term maps configured the set is empty
    /// and the DDL is byte-identical to a plain BIDS catalog's, so BIDS-only ingests pay
    /// nothing at all.
    fn project_expr(&self, name: &str, expr: &str, project: bool) -> String {
        if !project || !self.projected_concepts.contains(name) {
            return expr.to_string();
        }
        format!("COALESCE(json_extract_string(projected, '$.{name}'), {expr})")
    }

    /// The BIDS-concept columns derived from `file_path`, as name/type/expression triples.
    ///
    /// Returned as expressions rather than finished DDL because they are emitted two ways: as
    /// `GENERATED ALWAYS AS (…) VIRTUAL` columns on a base table that holds `file_path`, and as
    /// plain `… AS name` select items in the `all_files` view over `file_registry`. One producer,
    /// so the two renderings cannot drift.
    fn generated_bids_columns(&self, project: bool) -> Vec<ConceptColumn> {
        let mut cols: Vec<ConceptColumn> = Vec::new();

        // One column per BIDS entity, keyed by its short `name`. Entity set comes
        // from the shared `bids-schema` owner (already sorted for deterministic
        // DDL), so it can't diverge from the Python-generated `Entity` Literal.
        for e in bids_schema::datatypes::entities(&self.schema) {
            let valpat = if e.format.as_deref() == Some("index") {
                "[0-9]+"
            } else {
                "[^_/.]+"
            };
            let name = &e.name;
            let expr = self.project_expr(
                name,
                &format!("NULLIF(regexp_extract(file_path, '(?:^|[_/]){name}-({valpat})', 1), '')"),
                project,
            );
            cols.push(ConceptColumn::varchar(name, expr));
        }

        // datatype directory (func/anat/dwi/...), from the shared owner.
        let datatypes = bids_schema::datatypes::datatypes(&self.schema);
        if !datatypes.is_empty() {
            let alt = datatypes.join("|");
            let expr = self.project_expr(
                "datatype",
                &format!("NULLIF(regexp_extract(file_path, '/({alt})/', 1), '')"),
                project,
            );
            cols.push(ConceptColumn::varchar("datatype", expr));
        }

        // suffix (trailing _<suffix> before the extension) and extension. A projection has an
        // `extension` only where it differs from this one, so the fallback answers for the rest.
        let suffix_expr = self.project_expr(
            "suffix",
            "NULLIF(regexp_extract(file_path, '_([A-Za-z0-9]+)\\.[^/]+$', 1), '')",
            project,
        );
        cols.push(ConceptColumn::varchar("suffix", suffix_expr));
        let extension_expr = self.project_expr(
            "extension",
            "NULLIF(regexp_extract(file_path, '(\\.[^/]+)$', 1), '')",
            project,
        );
        cols.push(ConceptColumn::varchar("extension", extension_expr));

        // pseudofile: TRUE when the file is a BIDS "pseudo-file" — an opaque directory (`.ds`,
        // `.mefd`, `.ome.zarr`, …) that tools treat as a single file. Derived from the schema's
        // pseudo-file extensions. (Components inside such a directory are never indexed: the walk
        // emits the directory as one file and does not descend into it.)
        let pseudo_alt: Vec<String> = bids_schema::pseudo_file_extensions(&self.schema)
            .iter()
            .filter_map(|e| e.strip_suffix('/'))
            .filter(|e| !e.is_empty())
            .map(|e| e.replace('.', "\\."))
            .collect();
        if !pseudo_alt.is_empty() {
            cols.push(ConceptColumn::varchar(
                "pseudofile",
                format!("regexp_matches(file_path, '({})$')", pseudo_alt.join("|")),
            ));
        }

        // modality (mri/eeg/...) mapped from the datatype dir via rules.modalities.
        // Modality set (sorted) comes from the shared owner; the per-modality
        // datatype list is still read from the schema for the CASE arms.
        //
        // When `datatype` is projectable this keys off the `datatype` column rather
        // than re-matching the path: a term-mapped file has no `/anat/` component, so
        // matching the path directly would leave `modality` NULL on exactly the rows
        // whose datatype the projection just supplied. DuckDB permits a generated
        // column to reference another, so this composes with the COALESCE above.
        let by_datatype = project && self.projected_concepts.contains("datatype");
        let mut whens = Vec::new();
        for m in bids_schema::datatypes::modalities(&self.schema) {
            if let Some(dts) = self.schema["rules"]["modalities"][&m]["datatypes"].as_array() {
                let alt: Vec<&str> = dts.iter().filter_map(|d| d.as_str()).collect();
                if !alt.is_empty() {
                    whens.push(if by_datatype {
                        let list = alt
                            .iter()
                            .map(|d| format!("'{d}'"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("WHEN datatype IN ({list}) THEN '{m}'")
                    } else {
                        format!(
                            "WHEN regexp_matches(file_path, '/({})/') THEN '{}'",
                            alt.join("|"),
                            m
                        )
                    });
                }
            }
        }
        if !whens.is_empty() {
            cols.push(ConceptColumn::varchar(
                "modality",
                format!("CASE {} ELSE NULL END", whens.join(" ")),
            ));
        }

        cols
    }

    /// Generate the `sidecars` table — the merged JSON-sidecar metadata for each
    /// imaging file. This is *not* a tabular file: its (very wide) column set comes
    /// from `objects.metadata`, and it is keyed to `scans` by `(dataset_id,
    /// file_path)`. The `scans` table itself is generated by
    /// [`Schema::generate_tabular_table`].
    fn generate_sidecars_table(&mut self) {
        // Generate 'sidecars' table (wide, all metadata)
        let mut sidecar_columns = Vec::new();
        let mut sidecar_fields = Vec::new();

        // Keyed by the file its metadata describes. Note *which* file: a sidecar row is the
        // merged metadata for a **data** file, not for the `.json` it was read from — the
        // JSON has its own registry row, under its own path (docs/adr/0006).
        sidecar_columns.push("file_id UUID".to_string());
        sidecar_fields.push((
            "file_id".to_string(),
            "UUID".to_string(),
            SIDECARS_FILE_ID.to_string(),
        ));

        // One column per entry of `objects.metadata`, so a field BIDS defines in two senses has
        // two. `Senses` says which of them a file fills.
        let aliases = push_metadata_columns(
            self.extract_metadata_fields(),
            &deprecated_sidecar_fields(&self.schema),
            &mut sidecar_columns,
            &mut sidecar_fields,
        );

        // Constraints for sidecars. The foreign key targets the registry rather than `scans`
        // because DuckDB refuses one against a view, and because the registry is the one
        // relation that holds every file.
        sidecar_columns.push("PRIMARY KEY (file_id)".to_string());
        sidecar_columns.push("FOREIGN KEY (file_id) REFERENCES file_registry(file_id)".to_string());

        let sidecar_sql = format!(
            "CREATE TABLE IF NOT EXISTS sidecars (\n    {}\n);",
            sidecar_columns.join(",\n    ")
        );
        self.table_definitions
            .insert("sidecars".to_string(), sidecar_sql);
        self.set_table_columns_with_aliases("sidecars", sidecar_fields, &aliases);
        self.primary_keys
            .insert("sidecars".to_string(), vec!["file_id".to_string()]);
    }

    /// Generate the `dataset_description` table: one row per dataset, with a column for each
    /// field BIDS declares for `dataset_description.json` (see [`super::description`]).
    fn generate_dataset_description_def(&mut self) -> Result<()> {
        let table_name = "dataset_description";
        // No `root_uri` here: a dataset may have been built from several ingest roots, and
        // one column cannot hold them. `dataset_roots` is the registry, and it is what
        // resolution joins through (docs/adr/0005).
        let mut columns = vec!["dataset_id TEXT PRIMARY KEY".to_string()];
        let mut fields = vec![(
            "dataset_id".to_string(),
            "TEXT".to_string(),
            "dataset_id".to_string(),
        )];

        // No BIDS release deprecates one of these fields, so nothing ranks two spellings of one.
        let aliases = push_metadata_columns(
            description_fields(&self.schema)?,
            &HashSet::new(),
            &mut columns,
            &mut fields,
        );

        let create_sql = format!(
            "CREATE TABLE IF NOT EXISTS {} (\n    {}\n);",
            table_name,
            columns.join(",\n    ")
        );
        self.table_definitions
            .insert(table_name.to_string(), create_sql);
        self.set_table_columns_with_aliases(table_name, fields, &aliases);
        self.primary_keys
            .insert(table_name.to_string(), vec!["dataset_id".to_string()]);
        Ok(())
    }

    /// The `ALTER TABLE` statements that give a catalog the columns for time zones (see
    /// [`formats::timezone_column`]), if it is older than they are.
    pub(crate) fn add_timezone_columns_sql(&self) -> Vec<String> {
        let mut statements = Vec::new();
        for (table, fields) in &self.table_columns {
            for (name, sql_type, _) in fields {
                if let Some(column) = formats::timezone_column(name, sql_type) {
                    let column = quote_ident(&column);
                    statements.push(format!(
                        "ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {column} TEXT"
                    ));
                }
            }
        }
        statements
    }

    /// The `CREATE TABLE` statements only, in foreign-key-safe order.
    ///
    /// Split from [`create_views_sql`](Self::create_views_sql) because the views now sit on
    /// both sides of the static DDL: `all_files` selects from the generated `file_registry`,
    /// while a `describes` view selects from `file_associations` and (for `bvals`/`bvecs`)
    /// from tables `schema.rs` creates. So `BidsDb::create_tables` runs generated tables →
    /// static tables → every view, which one combined list could not express.
    pub fn create_tables_sql(&self) -> Vec<String> {
        // Foreign keys constrain the order: `sessions` references `participants`, and both
        // `scans` and `sidecars` reference `file_registry`. Everything else is order-free, so
        // emit the FK-constrained tables first, then the rest deterministically.
        let mut order: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for t in [
            "participants",
            "sessions",
            "file_registry",
            "scans",
            "sidecars",
        ] {
            if self.table_definitions.contains_key(t) && seen.insert(t.to_string()) {
                order.push(t.to_string());
            }
        }
        let mut rest: Vec<String> = self
            .table_definitions
            .keys()
            .filter(|k| !seen.contains(k.as_str()) && k.as_str() != "dataset_description")
            .cloned()
            .collect();
        rest.sort();
        order.extend(rest);
        if self.table_definitions.contains_key("dataset_description") {
            order.push("dataset_description".to_string());
        }

        order
            .iter()
            .filter_map(|t| self.table_definitions.get(t).cloned())
            .collect()
    }

    /// The `CREATE OR REPLACE VIEW` statements, sorted so the emitted DDL is deterministic.
    ///
    /// Run after **all** tables, generated and static alike: every view selects from at least
    /// one of them.
    ///
    /// `in_catalog` names the tables that the catalog has. A view that adapters share is
    /// redefined by each run that has one of them, and that run may lack another whose rows an
    /// earlier one wrote. Those rows are still there, so the view goes on listing them. It is
    /// only the bundled adapters whose tables can be recognized like this. One that a dataset's
    /// own `.bidslake/ingestion.json` declares is in the view while the run has that file.
    pub fn create_views_sql(&self, in_catalog: &HashSet<String>) -> Vec<String> {
        let mut views: BTreeMap<&str, String> = self
            .view_definitions
            .iter()
            .map(|(view, sql)| (view.as_str(), sql.clone()))
            .collect();
        for (view, sources) in &self.described_views {
            let mut sources = sources.clone();
            for source in described::BUNDLED.get(view).into_iter().flatten() {
                // Whether a table of this run is in the view is up to the run's own policy.
                if in_catalog.contains(&source.table) && !self.has_table(&source.table) {
                    sources.push(source.clone());
                }
            }
            sources.sort_by(|a, b| a.table.cmp(&b.table));
            views.insert(view, described::create_view_sql(view, &sources));
        }
        views.into_values().collect()
    }

    /// The `CREATE TABLE` DDL generated for `table_name`, or `None` if it is not a
    /// generated table. The schema-shape tests use it to assert what the generator emitted.
    pub fn get_create_sql(&self, table_name: &str) -> Option<&str> {
        self.table_definitions.get(table_name).map(String::as_str)
    }

    /// Whether a catalog built with this schema has a table called `table_name`. Static tables
    /// count too: they are absent from `table_definitions`, but every catalog has them.
    pub fn has_table(&self, table_name: &str) -> bool {
        self.table_definitions.contains_key(table_name)
            || super::STATIC_TABLES.contains(&table_name)
    }

    /// Write one row — `data`, a JSON object — into a schema-generated table, through the
    /// statement prebuilt for it at load and executed with `prepare_cached`, so DuckDB reuses
    /// one compiled plan across every row of the table.
    ///
    /// **First writer wins.** For a table with a primary key the statement carries
    /// `WHERE NOT EXISTS (<pk>)`, so a row whose key is already stored is skipped in silence —
    /// not updated, not refused. That is what makes the walk's stub rows and a re-index safe
    /// to issue repeatedly; when a row is meant to be *refreshed* from its source file,
    /// [`Self::insert_or_replace`] is the one that does that.
    ///
    /// Values are shaped by [`Self::row_values`], which keeps the row and stores NULL for any
    /// value its column's type cannot hold, so a single unparseable field does not cost the
    /// other 450. Keys with no column of their own land in `other_data`, unless the ingestion
    /// policy left the table without that column. A table with no generated statement — a
    /// static table, a view, a name that does not exist — is an error, not a no-op.
    pub fn insert(&self, conn: &Connection, table_name: &str, data: &Value) -> Result<()> {
        self.write_row(conn, table_name, data, &self.insert_sql)
    }

    /// Like [`Self::insert`], but the row replaces one already under its primary key
    /// instead of deferring to it.
    ///
    /// For a row whose source is a file the ingest re-reads every run, where first-writer-
    /// wins means a re-index silently keeps a stale copy: `dataset_description`, whose
    /// `dataset_description.json` may have been added or corrected since. It is *not* the
    /// default, because the guarded insert is what lets the walk issue stub rows freely —
    /// an implicit `participants` row must never overwrite one read from `participants.tsv`.
    pub fn insert_or_replace(
        &self,
        conn: &Connection,
        table_name: &str,
        data: &Value,
    ) -> Result<()> {
        self.write_row(conn, table_name, data, &self.replace_sql)
    }

    fn write_row(
        &self,
        conn: &Connection,
        table_name: &str,
        data: &Value,
        statements: &HashMap<String, String>,
    ) -> Result<()> {
        // Use the statement built once at load time.
        // Was a `duckdb::Error::ToSqlConversionFailure` wrapping a fabricated
        // `io::Error(NotFound)` -- an I/O error for a table that is missing from an
        // in-memory map, which is neither I/O nor a conversion. It typed as `duckdb::Result`
        // and that was its only reason to exist.
        let sql = statements
            .get(table_name)
            .ok_or_else(|| anyhow!("no insert statement for table {table_name}"))?;
        let params = self.row_values(table_name, data)?;
        // Convert Option<Value> to &dyn ToSql
        let params_refs: Vec<&dyn duckdb::ToSql> =
            params.iter().map(|p| p as &dyn duckdb::ToSql).collect();
        // prepare_cached reuses the compiled plan across every row of this table.
        let mut stmt = conn
            .prepare_cached(sql)
            .map_err(duck)
            .with_context(|| format!("preparing insert into {table_name}"))?;
        // The context a call site cannot supply: it knows it is writing `sidecars`, not
        // which of the row's values DuckDB rejected. Naming the column count and the
        // offending row's keys turns "Conversion Error" into something locatable.
        stmt.execute(params_refs.as_slice())
            .map_err(duck)
            .with_context(|| {
                format!(
                    "inserting a row into {table_name} ({} bound values; keys: {})",
                    params_refs.len(),
                    summarize_keys(data),
                )
            })?;
        Ok(())
    }

    /// Build the ordered bind values for one row of `table_name` — the write columns
    /// in `table_columns` order, each as a value its column can hold.
    /// Shared by the prepared-statement `insert` and the bulk Appender path
    /// ([`crate::db::BidsDb::append_rows`]), so bulk inserts stay identical to
    /// single-row ones.
    ///
    /// What a column cannot hold becomes NULL here rather than in the SQL, because the Appender
    /// has no `TRY_CAST`: it stops the run at the first value it cannot cast. Only a malformed
    /// `UUID` is left for it to refuse, since that is a bug and not something a file said.
    pub fn row_values(
        &self,
        table_name: &str,
        data: &Value,
    ) -> Result<Vec<Option<duckdb::types::Value>>> {
        let fields = self
            .table_columns
            .get(table_name)
            .ok_or_else(|| anyhow!("table {table_name} not found in schema"))?;

        let claims = self
            .table_claims
            .get(table_name)
            .ok_or_else(|| anyhow!("table {table_name} has no key index in schema"))?;
        let empty = serde_json::Map::new();
        let (sources, overflow) = claims.assign(data.as_object().unwrap_or(&empty), fields.len());

        let mut params: Vec<Option<duckdb::types::Value>> = Vec::with_capacity(fields.len());

        for (idx, (col_name, col_type, _)) in fields.iter().enumerate() {
            if claims.other_data == Some(idx) {
                if overflow.is_empty() {
                    params.push(None);
                } else {
                    let json_str = serde_json::to_string(&overflow)
                        .with_context(|| format!("serializing {table_name}.other_data"))?;
                    params.push(Some(duckdb::types::Value::Text(json_str)));
                }
                continue;
            }

            let val = sources[idx];

            if col_type == "JSON" {
                match val.map(|v| v.to_string()) {
                    Some(s_val) => params.push(Some(duckdb::types::Value::Text(s_val))),
                    None => params.push(None),
                }
            } else {
                // A dedicated column has a fixed scalar type, but BIDS metadata is
                // messy: numeric columns receive non-numeric strings (censored ages
                // like "89+", ranges like "35-40") and even lists (ASL
                // PostLabelingDelay, some MRS fields can be scalar OR a list). A list
                // with one number is that number. None of the others fit a numeric
                // column, nor does `n/a` fit a date. Rather than let DuckDB's implicit
                // cast abort the whole row insert — dropping every other field on that
                // row — store NULL for the mismatched value and keep the row.
                let is_numeric_col = matches!(
                    col_type.as_str(),
                    "DOUBLE" | "BIGINT" | "FLOAT" | "REAL" | "INTEGER" | "UBIGINT"
                );
                let is_bool_col = col_type == "BOOLEAN";
                let val = match val {
                    Some(Value::Array(list)) if is_numeric_col && list.len() == 1 => list.first(),
                    _ => val,
                };
                match val {
                    Some(v) if is_temporal_type(col_type) => {
                        let read = v.as_str().and_then(|text| formats::read(text, col_type));
                        params.push(read.map(|(value, _)| value));
                    }
                    // A number can't go into a BOOLEAN column.
                    Some(Value::Number(_)) if is_bool_col => params.push(None),
                    // The registry key, ahead of every generic arm. It travels as the
                    // canonical hyphenated string, which is the only 128-bit-safe
                    // representation `serde_json` has (see [`crate::bids::file_id`]), and
                    // reaches the column as `Value::Text` — the Appender casts it to `UUID`
                    // and *throws* if it cannot, so a malformed id fails the run.
                    Some(Value::String(s)) if col_type == "UUID" => {
                        params.push(Some(duckdb::types::Value::Text(s.clone())));
                    }
                    // A *number* in an id column is a caller bug, not a value to coerce:
                    // every id is 128 bits and no `serde_json::Number` holds one, so this
                    // can only be a stale 64-bit id or a mis-keyed row. Refusing beats the
                    // NULL the generic arms would produce, which the primary key would then
                    // reject with nothing pointing at why.
                    Some(Value::Number(n)) if col_type == "UUID" => {
                        return Err(anyhow!(
                            "`{table_name}.{col_name}` is a UUID column and cannot take the \
                             number {n}: a `file_id` is derived in Rust and travels as its \
                             canonical string (docs/adr/0006)"
                        ));
                    }
                    // `size_bytes` is the remaining `UBIGINT`, and it stays ahead of the
                    // generic numeric arm for the reason the id once did: that arm's
                    // fallback is `parse::<i64>()` then `parse::<f64>()`, and 53 bits of
                    // mantissa silently round anything past 2^53.
                    Some(Value::Number(n)) if col_type == "UBIGINT" => match n.as_u64() {
                        Some(u) => params.push(Some(duckdb::types::Value::UBigInt(u))),
                        None => params.push(None),
                    },
                    Some(Value::Number(n)) => {
                        if n.is_i64() {
                            params.push(Some(duckdb::types::Value::BigInt(n.as_i64().unwrap())));
                        } else if n.is_f64() || is_numeric_col {
                            params.push(n.as_f64().and_then(|f| float(f, col_type)));
                        } else {
                            params.push(Some(duckdb::types::Value::Text(n.to_string())));
                        }
                    }
                    // A `UBIGINT` that arrives as a string, for the same reason.
                    Some(Value::String(s)) if col_type == "UBIGINT" => match s.parse::<u64>() {
                        Ok(u) => params.push(Some(duckdb::types::Value::UBigInt(u))),
                        Err(_) => params.push(None),
                    },
                    Some(Value::String(s)) if is_numeric_col => {
                        if let Ok(i) = s.parse::<i64>() {
                            params.push(Some(duckdb::types::Value::BigInt(i)));
                        } else if let Ok(f) = s.parse::<f64>() {
                            params.push(float(f, col_type));
                        } else {
                            params.push(None);
                        }
                    }
                    Some(Value::String(s)) if is_bool_col => match s.as_str() {
                        "true" | "True" | "TRUE" => {
                            params.push(Some(duckdb::types::Value::Boolean(true)))
                        }
                        "false" | "False" | "FALSE" => {
                            params.push(Some(duckdb::types::Value::Boolean(false)))
                        }
                        _ => params.push(None),
                    },
                    Some(Value::String(s)) => {
                        params.push(Some(duckdb::types::Value::Text(s.clone())));
                    }
                    // Non-scalar (array/object) value in a scalar (numeric or bool)
                    // column: cannot represent it, so store NULL and keep the row.
                    Some(Value::Array(_)) | Some(Value::Object(_))
                        if is_numeric_col || is_bool_col =>
                    {
                        params.push(None);
                    }
                    // A bool can't go into a numeric column.
                    Some(Value::Bool(_)) if is_numeric_col => params.push(None),
                    Some(Value::Bool(b)) => {
                        params.push(Some(duckdb::types::Value::Boolean(*b)));
                    }
                    Some(Value::Null) | None => {
                        params.push(None);
                    }
                    Some(v) => {
                        // Non-numeric column: arrays/objects serialize to JSON text.
                        if v.is_array() || v.is_object() {
                            let json_str = v.to_string();
                            params.push(Some(duckdb::types::Value::Text(json_str)));
                        } else {
                            params.push(Some(duckdb::types::Value::Text(v.to_string())));
                        }
                    }
                }
            }
        }

        // A date's time zone is in the same text as the date.
        for &(zone, date) in &claims.timezones {
            params[zone] = sources[date]
                .and_then(Value::as_str)
                .and_then(|text| formats::read(text, &fields[date].1))
                .and_then(|(_, zone)| zone)
                .map(|zone| duckdb::types::Value::Text(zone.to_string()));
        }

        Ok(params)
    }
}

/// One BIDS-concept column of the `all_files` view: its name and the expression computing it
/// from `file_path` (optionally falling back from a stored term-map projection).
///
/// No SQL type, because these are select items rather than declared columns — DuckDB infers
/// the type from the expression. A file-keyed table has no `file_path` to compute them from,
/// so they are computed once, on the one relation that holds every file (ADR 0006).
struct ConceptColumn {
    name: String,
    expr: String,
}

impl ConceptColumn {
    fn varchar(name: impl Into<String>, expr: String) -> Self {
        Self {
            name: name.into(),
            expr,
        }
    }

    /// As a select item in a view. DuckDB resolves a later expression against an earlier
    /// alias in the same `SELECT`, which is what lets `modality` key off `datatype`.
    fn as_select_item(&self) -> String {
        format!("{} AS {}", self.expr, quote_ident(&self.name))
    }
}

/// Whether a DuckDB column type is temporal, so that its values are text to [`formats::read`].
fn is_temporal_type(col_type: &str) -> bool {
    matches!(col_type, "TIMESTAMP" | "DATE" | "TIME")
}

/// `number` as a value for a numeric column, or `None` if the column cannot hold it.
///
/// DuckDB rounds a fraction to fit a `BIGINT`, but it cannot do that to a NaN, an infinity or a
/// number past 64 bits.
fn float(number: f64, col_type: &str) -> Option<duckdb::types::Value> {
    // The end is excluded, and rightly so: `i64::MAX` rounds up to 2^63 as an `f64`.
    let fits_bigint = (i64::MIN as f64..i64::MAX as f64).contains(&number);
    (fits_bigint || col_type != "BIGINT").then_some(duckdb::types::Value::Double(number))
}

/// Quote a SQL identifier for DuckDB (double quotes, `"` doubled). Tabular column
/// names are BIDS TSV headers, which can be reserved words (`type`, `index`) or
/// case-sensitive (`HED`), so they must be quoted wherever they appear in SQL.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A SQL string literal: single-quoted, with embedded `'` doubled. Lives next to
/// [`quote_ident`] so one place owns SQL literal- and identifier-escaping.
pub(crate) fn sql_lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The file `name`, a path or a URL, for the list of files that `read_csv` or `read_blob` is given.
///
/// DuckDB takes a name that is only text for a pattern, in which `ds00[1]` stands for `ds001`. In
/// this form it opens the file that has exactly this name.
pub(crate) fn sql_file(name: &str) -> String {
    format!("{{'filename': {}}}", sql_lit(name))
}

/// A `file_id` as a SQL literal, with the cast spelled out: `'<uuid>'::UUID`.
///
/// The id is computed in Rust and carried into generated SQL as a literal, DuckDB being
/// unable to reproduce a SHA-256 (see [`crate::bids::file_id`]). A [`Uuid`] renders as 36
/// characters of lowercase hex and hyphens, so unlike [`sql_lit`] there is nothing to escape
/// — the quotes cannot be broken out of.
///
/// The `::UUID` is not strictly required: a bare string literal binds as `STRING_LITERAL`,
/// which implicitly casts to whichever type the other side resolved to. But that is a rule
/// about literals rather than about `VARCHAR` — an actual `VARCHAR` column compares to a
/// `UUID` only under equality, and errors under `<`/`>` — so the cast is written down rather
/// than depended on.
pub(crate) fn sql_uuid_lit(id: Uuid) -> String {
    format!("'{id}'::UUID")
}

/// Map a BIDS schema field/column definition to a DuckDB column type.
///
/// Handles the three shapes a definition takes in `objects.columns` /
/// `objects.metadata`: a direct `type`, an `anyOf` union (first non-null wins),
/// and the `definition.Format` used by phenotype/physio columns (`age`, `sex`,
/// `cardiac`, …). Shared by [`Schema`] and [`crate::schema::tabular`]. What each format
/// becomes is in [`super::formats`].
pub(crate) fn json_type_to_sql(field_def: &Value) -> String {
    // Handle anyOf (union types) - take the first non-null type
    if let Some(any_of) = field_def.get("anyOf").and_then(|v| v.as_array()) {
        for type_def in any_of {
            if let Some(t) = type_def.get("type").and_then(|v| v.as_str())
                && t != "null"
            {
                return map_simple_type(t, type_def);
            }
        }
    }

    // Handle direct type
    if let Some(type_str) = field_def.get("type").and_then(|v| v.as_str()) {
        return map_simple_type(type_str, field_def);
    }

    // Without a type there is the "Format" in the definition (e.g. for age), or nothing
    formats::sql_type(field_def.pointer("/definition/Format")).to_string()
}

/// Map a simple JSON-schema `type` to a DuckDB type.
fn map_simple_type(json_type: &str, field_def: &Value) -> String {
    match json_type {
        "string" => formats::sql_type(field_def.get("format")),
        "number" => "DOUBLE",
        "integer" => "BIGINT",
        "boolean" => "BOOLEAN",
        "array" => "TEXT", // Store as JSON text
        "object" => "JSON",
        _ => "TEXT",
    }
    .to_string()
}

pub(crate) fn to_snake_case(s: &str) -> String {
    let mut result = String::new();
    let chars: Vec<char> = s.chars().collect();

    for (i, c) in chars.iter().enumerate() {
        if c.is_uppercase() {
            // Add underscore before uppercase if:
            // 1. Not at start (i > 0)
            // 2. Previous char was lowercase, OR
            // 3. Next char exists and is lowercase (end of acronym like "XMLParser" -> "xml_parser")
            if i > 0 {
                let prev_is_lower = chars.get(i - 1).is_some_and(|ch| ch.is_lowercase());
                let next_is_lower = chars.get(i + 1).is_some_and(|ch| ch.is_lowercase());

                if prev_is_lower || next_is_lower {
                    result.push('_');
                }
            }
            result.push(c.to_lowercase().next().unwrap());
        } else {
            result.push(*c);
        }
    }

    // Normalize multiple underscores
    let mut normalized = String::new();
    let mut prev_was_underscore = false;
    for c in result.chars() {
        if c == '_' {
            if !prev_was_underscore {
                normalized.push(c);
            }
            prev_was_underscore = true;
        } else {
            normalized.push(c);
            prev_was_underscore = false;
        }
    }
    normalized
}

/// A few of a row's keys, for an error message.
///
/// The row itself is the wrong thing to put in an error: a `sidecars` row is 451 columns
/// wide and a `scans` row can carry an arbitrary `other_data` blob, so printing it buries
/// the message and can leak participant data into a log. The keys are enough to identify
/// which row failed, and are bounded.
fn summarize_keys(data: &Value) -> String {
    const MAX: usize = 8;
    let Some(obj) = data.as_object() else {
        return format!("<{}>", type_name(data));
    };
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let shown = keys.len().min(MAX);
    let mut out = keys[..shown].join(", ");
    if keys.len() > shown {
        out.push_str(&format!(", … {} more", keys.len() - shown));
    }
    out
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Which of a row's keys fill which write column of one table, compiled once from its columns.
///
/// BIDS names are case-sensitive: the specification spells every key exactly, and the
/// reference validator looks fields up by exact name, so a `taskname` does not satisfy a
/// required `TaskName`. A key therefore claims a column only when it is spelled as the
/// column's `json_key` (or `col_name`).
///
/// The one exception is forced by DuckDB, whose identifiers are case-insensitive even when
/// quoted: a table cannot hold two columns whose names differ only in case. Where BIDS declares
/// such a pair, one name becomes the column and the other an *alias* that fills it (see
/// [`fold_metadata_names`]), rather than being stranded. BIDS 1.11.2 declares one such pair and
/// resolves it the same way, as a named alias: `MiscChannelCount` is the field, and
/// `MISCChannelCount` its deprecated spelling.
///
/// A column's spellings are ranked: its `json_key` first, then `col_name` where that differs,
/// then its aliases in order. A row carrying two of them fills the column from the better one,
/// and the other goes to `other_data` with every key no column claims, so nothing is dropped.
#[derive(Clone, Debug, Default)]
struct ColumnClaims {
    /// Source key → (index of the column it fills, its rank among that column's spellings).
    by_key: HashMap<String, (usize, usize)>,
    /// Index of the `other_data` overflow column, if the table has one. No key claims it: it
    /// holds what the claimed keys leave over.
    other_data: Option<usize>,
    /// The index of each column for time zones, with that of the column for their dates. No key
    /// claims it either: a time zone comes from the text of its date.
    timezones: Vec<(usize, usize)>,
}

impl ColumnClaims {
    fn new(fields: &[(String, String, String)], aliases: &HashMap<String, Vec<String>>) -> Self {
        let dates: HashMap<String, usize> = fields
            .iter()
            .enumerate()
            .filter_map(|(idx, (name, sql_type, _))| {
                Some((formats::timezone_column(name, sql_type)?, idx))
            })
            .collect();
        let mut by_key = HashMap::new();
        let mut other_data = None;
        let mut timezones = Vec::new();
        for (idx, (col_name, _, json_key)) in fields.iter().enumerate() {
            if col_name == "other_data" {
                other_data = Some(idx);
                continue;
            }
            if let Some(&date) = dates.get(col_name) {
                timezones.push((idx, date));
                continue;
            }
            let spellings = std::iter::once(json_key)
                .chain((col_name != json_key).then_some(col_name))
                .chain(aliases.get(json_key).into_iter().flatten());
            for (rank, key) in spellings.enumerate() {
                // A key two columns could both take stays with the earlier one.
                by_key.entry(key.clone()).or_insert((idx, rank));
            }
        }
        Self {
            by_key,
            other_data,
            timezones,
        }
    }

    /// The column `key` fills and its rank among that column's spellings, if it fills one.
    fn column_of(&self, key: &str) -> Option<(usize, usize)> {
        self.by_key.get(key).copied()
    }

    /// Split `row` between the `width` columns and the overflow: each column's value, from the
    /// best-ranked of its spellings the row carries, and every key that fills no column. That
    /// is a key no column claims, or one that lost its column to a better spelling in the same
    /// row (an alias beside the name it stands for), so a row carrying both keeps both values.
    /// The overflow is empty for a table with no `other_data` column to hold it.
    ///
    /// One pass over the row, a hash lookup per key, rather than a lookup per column: `sidecars`
    /// has a column per BIDS metadata field, and any one row leaves nearly all of them empty.
    ///
    /// Borrowed, not cloned: serializing a map of references produces the same JSON without
    /// copying the values, and sidecar values are not always small. `BTreeMap<&str, _>` orders
    /// by key exactly as `serde_json::Map` (a `BTreeMap<String, _>` here) does, so the
    /// serialized overflow is byte-identical to serializing the leftover row.
    fn assign<'row>(
        &self,
        row: &'row serde_json::Map<String, Value>,
        width: usize,
    ) -> (Vec<Option<&'row Value>>, BTreeMap<&'row str, &'row Value>) {
        // Per column: the rank and value of the spelling holding it so far.
        let mut held: Vec<Option<(usize, &'row str, &'row Value)>> = vec![None; width];
        let mut overflow = BTreeMap::new();
        for (key, value) in row {
            let loser = match self.column_of(key) {
                None => Some((key.as_str(), value)),
                Some((idx, rank)) => match held[idx] {
                    Some((better, _, _)) if better < rank => Some((key.as_str(), value)),
                    displaced => {
                        held[idx] = Some((rank, key.as_str(), value));
                        displaced.map(|(_, key, value)| (key, value))
                    }
                },
            };
            if let Some((key, value)) = loser
                && self.other_data.is_some()
            {
                overflow.insert(key, value);
            }
        }
        let values = held
            .into_iter()
            .map(|spelling| spelling.map(|(_, _, value)| value))
            .collect();
        (values, overflow)
    }
}

/// Append one column per entry of `declared` (BIDS field name → SQL type) to a table's DDL
/// `columns` and write `fields`, sorted by name, then the `other_data` column that takes every
/// key they leave over. Returns the aliases: for each column that has any, the keys besides its
/// own name that fill it.
///
/// Each column has the verbatim BIDS field name (only bidslake-internal columns are snake_case),
/// so the DB column, the key in the JSON file, and the BIDS spec all agree. Fields whose names
/// differ only in case share a column, because DuckDB cannot hold both: the one a writer is told
/// to use names it, and the other fills it as an alias (see [`fold_metadata_names`]).
fn push_metadata_columns(
    declared: HashMap<String, String>,
    deprecated: &HashSet<String>,
    columns: &mut Vec<String>,
    fields: &mut Vec<(String, String, String)>,
) -> HashMap<String, Vec<String>> {
    // The internal columns' names are taken. No BIDS field has one, so this only keeps the DDL
    // valid against an overlay that declares one.
    let mut internal: Vec<String> = fields.iter().map(|(name, _, _)| name.clone()).collect();
    internal.push("other_data".to_string());

    let mut aliases = HashMap::new();
    for field in fold_metadata_names(declared, deprecated) {
        if internal
            .iter()
            .any(|name| field.name.eq_ignore_ascii_case(name))
        {
            continue;
        }
        columns.push(format!("{} {}", quote_ident(&field.name), field.sql_type));
        fields.push((field.name.clone(), field.sql_type, field.name.clone()));
        if !field.aliases.is_empty() {
            aliases.insert(field.name, field.aliases);
        }
    }

    columns.push("other_data JSON".to_string());
    fields.push((
        "other_data".to_string(),
        "JSON".to_string(),
        "other_data".to_string(),
    ));
    push_timezone_columns(columns, fields);
    aliases
}

/// Append the columns for time zones (see [`formats::timezone_column`]) to a table's DDL `columns`
/// and write `fields`.
///
/// They come last in a table, where `ALTER TABLE` puts them in a catalog that is older than they
/// are (see [`crate::db::BidsDb::create_tables`]).
fn push_timezone_columns(columns: &mut Vec<String>, fields: &mut Vec<(String, String, String)>) {
    let zones: Vec<String> = fields
        .iter()
        .filter_map(|(name, sql_type, _)| formats::timezone_column(name, sql_type))
        .collect();
    for column in zones {
        columns.push(format!("{} TEXT", quote_ident(&column)));
        fields.push((column.clone(), "TEXT".to_string(), column));
    }
}

/// One metadata column and the BIDS names it stands for.
#[derive(Debug, PartialEq)]
struct FoldedField {
    /// The column, under the name a writer is told to use.
    name: String,
    sql_type: String,
    /// The other names DuckDB cannot tell from `name`, best first. Empty except where BIDS
    /// declares two names that differ only in case.
    aliases: Vec<String>,
}

/// Group `fields` (`objects.metadata` name → SQL type) by the identifier DuckDB sees, one
/// column per group, ordered by column name.
///
/// DuckDB folds ASCII case only (`columns={'É': …, 'é': …}` binds two columns, where `'K'` and
/// `'k'` are a duplicate), and BIDS names are ASCII, so this folds the same way. Within a group
/// the column takes the name no `rules.sidecars` rule has deprecated, and the rest become its
/// aliases. Each alias still fills the column when it is the only spelling a row carries. Where
/// deprecation does not decide, byte order does, so the choice never rests on hash order.
fn fold_metadata_names(
    fields: HashMap<String, String>,
    deprecated: &HashSet<String>,
) -> Vec<FoldedField> {
    let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (name, sql_type) in fields {
        groups
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push((name, sql_type));
    }
    let mut folded: Vec<FoldedField> = groups
        .into_values()
        .filter_map(|mut members| {
            members.sort_by(|(a, _), (b, _)| {
                deprecated
                    .contains(a)
                    .cmp(&deprecated.contains(b))
                    .then_with(|| a.cmp(b))
            });
            let mut members = members.into_iter();
            let (name, sql_type) = members.next()?;
            Some(FoldedField {
                name,
                sql_type,
                aliases: members.map(|(alias, _)| alias).collect(),
            })
        })
        .collect();
    folded.sort_by(|a, b| a.name.cmp(&b.name));
    folded
}

/// The `objects.metadata` names that every `rules.sidecars` rule listing them marks
/// `deprecated`.
///
/// A rule's `fields` map a metadata name to its requirement level: the level itself, or an
/// object carrying it under `level`. `deprecated` is one of the levels the metaschema allows
/// (`definitions.enums.requirement_level`). A name some rule still lists at another level is in
/// use there, so it does not count as deprecated however many other rules mark it so.
fn deprecated_sidecar_fields(schema: &Value) -> HashSet<String> {
    // Per name: (some rule marks it deprecated, some rule lists it at another level).
    let mut levels: HashMap<&str, (bool, bool)> = HashMap::new();
    for rule in field_rules(&schema["rules"]["sidecars"]) {
        for (name, requirement) in rule["fields"].as_object().into_iter().flatten() {
            let level = requirement
                .as_str()
                .or_else(|| requirement.get("level").and_then(Value::as_str));
            let seen = levels.entry(name.as_str()).or_default();
            if level == Some("deprecated") {
                seen.0 = true;
            } else {
                seen.1 = true;
            }
        }
    }
    levels
        .into_iter()
        .filter(|(_, (deprecated, in_use))| *deprecated && !*in_use)
        .map(|(name, _)| name.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A few columns have no `type`, and give their format in their `definition` instead. It means
    /// the same there.
    #[rstest::rstest]
    #[case::number("number", "DOUBLE")]
    #[case::date("date", "DATE")]
    #[case::datetime("datetime", "TIMESTAMP")]
    #[case::time("time", "TIME")]
    #[case::index("index", "TEXT")]
    fn a_format_gives_the_same_type_under_either_key(#[case] format: &str, #[case] want: &str) {
        let typed = serde_json::json!({"type": "string", "format": format});
        let untyped = serde_json::json!({"definition": {"Format": format}});

        let got = [&typed, &untyped].map(json_type_to_sql);

        assert_eq!(got, [want, want]);
    }

    /// The parser fills `participants` and `sessions`, and a file joins them by the labels that the
    /// view has. So both have to read any label alike, also one that BIDS does not allow.
    ///
    /// Each entity is in a name once, as BIDS wants it. Of two, the view has the first and the
    /// parser the last.
    #[test]
    fn the_view_has_the_labels_that_the_parser_reads() {
        let schema = Schema::load(None).unwrap();
        let entities: Vec<String> = bids_schema::datatypes::entities(&schema.schema)
            .into_iter()
            .filter(|entity| entity.format.as_deref() == Some("label"))
            .map(|entity| entity.name)
            .collect();
        let columns: Vec<String> = schema
            .generated_bids_columns(false)
            .iter()
            .filter(|column| entities.contains(&column.name))
            .map(ConceptColumn::as_select_item)
            .collect();
        let view = format!("SELECT {} FROM (SELECT ? AS file_path)", columns.join(", "));
        let db = Connection::open_in_memory().unwrap();
        let any_labels = prop::collection::btree_map(
            prop::sample::select(entities.clone()),
            "[^_/.]{0,5}",
            0..5,
        );

        proptest!(|(
            labels in any_labels,
            end in prop::sample::select(&["_bold.nii.gz", ".tsv", ""][..]),
        )| {
            let labels: Vec<String> = labels.iter().map(|(k, v)| format!("{k}-{v}")).collect();
            let name = labels.join("_") + end;

            let in_view: Vec<Option<String>> = db
                .query_row(&view, [&name], |row| (0..entities.len()).map(|i| row.get(i)).collect())
                .unwrap();

            let mut parsed = bids_core::entities::read_entities(&name).entities;
            // For an empty label, the view has NULL.
            parsed.retain(|_, label| label != "NOENTITY");
            let parsed: Vec<_> = entities.iter().map(|entity| parsed.remove(entity)).collect();
            prop_assert_eq!(in_view, parsed, "{}", name);
        });
    }

    fn fields(names: &[&str]) -> HashMap<String, String> {
        names
            .iter()
            .map(|name| (name.to_string(), "BIGINT".to_string()))
            .collect()
    }

    fn deprecated(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn folded(name: &str, aliases: &[&str]) -> FoldedField {
        FoldedField {
            name: name.to_string(),
            sql_type: "BIGINT".to_string(),
            aliases: aliases.iter().map(|alias| alias.to_string()).collect(),
        }
    }

    /// The column takes the spelling no rule has deprecated, wherever it sorts, and the
    /// deprecated one fills it as an alias.
    #[test]
    fn a_case_only_pair_names_its_column_after_the_spelling_in_use() {
        let got = fold_metadata_names(
            fields(&["MISCChannelCount", "MiscChannelCount", "TaskName"]),
            &deprecated(&["MISCChannelCount"]),
        );
        assert_eq!(
            got,
            [
                folded("MiscChannelCount", &["MISCChannelCount"]),
                folded("TaskName", &[]),
            ]
        );
    }

    /// With nothing deprecated, byte order decides, as the DDL always has for this pair.
    #[test]
    fn without_a_deprecation_byte_order_names_the_column() {
        let got = fold_metadata_names(
            fields(&["MiscChannelCount", "MISCChannelCount"]),
            &HashSet::new(),
        );
        assert_eq!(got, [folded("MISCChannelCount", &["MiscChannelCount"])]);
    }

    /// DuckDB folds ASCII only, so names that differ in a non-ASCII letter's case are two
    /// columns to it, and two here.
    #[test]
    fn non_ascii_case_is_not_folded() {
        let got = fold_metadata_names(fields(&["É", "é"]), &HashSet::new());
        assert_eq!(got, [folded("É", &[]), folded("é", &[])]);
    }

    /// A name is deprecated only where no rule still lists it at another level, and the level
    /// may be given bare or under `level`.
    #[test]
    fn a_name_some_rule_still_uses_is_not_deprecated() {
        let schema = serde_json::json!({"rules": {"sidecars": {
            "eeg": {"EEGRecommended": {"fields": {
                "Old": "deprecated",
                "Mixed": {"level": "deprecated", "description_addendum": "…"},
            }}},
            "meg": {"MEGRecommended": {"fields": {"Mixed": "recommended"}}},
        }}});
        assert_eq!(deprecated_sidecar_fields(&schema), deprecated(&["Old"]));
    }

    /// The bundled schema (BIDS 1.11.2) declares one case-only pair and deprecates its
    /// upper-case spelling (bids-standard/bids-specification#2393), so that is the one alias.
    #[test]
    fn the_bundled_schema_has_one_alias_misc_channel_count() {
        let schema = Schema::load(None).unwrap();
        let claims = &schema.table_claims["sidecars"];
        let column = |key: &str| {
            claims
                .column_of(key)
                .map(|(idx, rank)| (schema.table_columns["sidecars"][idx].0.as_str(), rank))
        };

        assert_eq!(column("MiscChannelCount"), Some(("MiscChannelCount", 0)));
        assert_eq!(column("MISCChannelCount"), Some(("MiscChannelCount", 1)));
        assert_eq!(column("miscchannelcount"), None);
        let mut aliased: Vec<&str> = claims
            .by_key
            .values()
            .filter(|(_, rank)| *rank > 0)
            .map(|(idx, _)| schema.table_columns["sidecars"][*idx].0.as_str())
            .collect();
        aliased.sort_unstable();
        // `file_id` is no name of BIDS, but there can be one in a file: see `SIDECARS_FILE_ID`.
        assert_eq!(aliased, ["MiscChannelCount", "file_id"]);
    }

    /// A two-column table, `Name` and `other_data`, where `Name` also answers to `aliases`.
    fn claims(aliases: &[&str]) -> ColumnClaims {
        let fields = [
            ("Name", "BIGINT", "Name"),
            ("other_data", "JSON", "other_data"),
        ]
        .map(|(n, t, k)| (n.to_string(), t.to_string(), k.to_string()));
        let aliases = HashMap::from([(
            "Name".to_string(),
            aliases.iter().map(|alias| alias.to_string()).collect(),
        )]);
        ColumnClaims::new(&fields, &aliases)
    }

    fn row(value: Value) -> serde_json::Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    /// Whichever order the row's keys arrive in, the column's own name fills it and the alias
    /// beside it overflows rather than vanishing. `serde_json` orders keys bytewise, so `NAME`
    /// arrives before `Name` (the name displaces the alias) and `name` after it (the alias is
    /// turned away).
    #[rstest::rstest]
    #[case::alias_first("NAME")]
    #[case::alias_second("name")]
    fn beside_its_name_an_alias_overflows(#[case] alias: &str) {
        let claims = claims(&[alias]);
        let row = row(serde_json::json!({ "Name": 2, alias: 1, "Custom": 3 }));

        let (values, overflow) = claims.assign(&row, 2);

        assert_eq!(values, [Some(&Value::from(2)), None]);
        assert_eq!(
            overflow,
            BTreeMap::from([(alias, &Value::from(1)), ("Custom", &Value::from(3))])
        );
    }

    /// Alone, an alias fills the column it stands for. A spelling that is no alias does not,
    /// however close: BIDS names are case-sensitive.
    #[test]
    fn alone_an_alias_fills_its_column_and_another_case_does_not() {
        let claims = claims(&["NAME"]);
        let row = row(serde_json::json!({"NAME": 1, "name": 4}));

        let (values, overflow) = claims.assign(&row, 2);

        assert_eq!(values, [Some(&Value::from(1)), None]);
        assert_eq!(overflow, BTreeMap::from([("name", &Value::from(4))]));
    }

    /// A table without `other_data` (an `undeclared: catalog` policy) collects no overflow.
    #[test]
    fn without_other_data_nothing_overflows() {
        let fields = [("Name".to_string(), "BIGINT".to_string(), "Name".to_string())];
        let claims = ColumnClaims::new(&fields, &HashMap::new());
        let row = row(serde_json::json!({"Name": 2, "Custom": 3}));

        let (values, overflow) = claims.assign(&row, 1);

        assert_eq!(values, [Some(&Value::from(2))]);
        assert!(overflow.is_empty(), "{overflow:?}");
    }

    /// `deprecated_sidecar_fields` matches a level by name, so that name has to be one the
    /// bundled release's metaschema allows.
    #[test]
    fn deprecated_is_a_requirement_level_of_the_bundled_metaschema() {
        let metaschema: Value = serde_json::from_str(bids_schema::METASCHEMA_JSON).unwrap();
        let levels = metaschema
            .pointer("/definitions/enums/requirement_level/enum")
            .and_then(Value::as_array)
            .expect("the metaschema enumerates requirement levels");
        assert!(
            levels.iter().any(|level| level == "deprecated"),
            "{levels:?}"
        );
    }
}
