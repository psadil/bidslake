//! BIDS schema deserialization and access.
//!
//! The BIDS specification is defined by a machine-readable JSON schema.
//! This module deserializes that schema into typed Rust structs and provides
//! access to its components: objects (entities, suffixes, datatypes, metadata, etc.),
//! rules (file rules, checks, sidecars, tabular data), and metadata.

use crate::issues::{Issue, Severity};
use crate::rules::checks::CheckNode;
use crate::rules::dataset_metadata::DatasetMetadataRuleDef;
use crate::rules::directories::DirectoryRule;
use crate::rules::errors::ErrorRule;
use crate::rules::files::FilesRules;
use crate::rules::json::JsonNode;
use crate::rules::sidecars::SidecarNode;
use crate::rules::tabular_data::TabularNode;
use bids_schema::context::SchemaIndex;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

/// The BIDS schema, parsed from JSON into strongly typed rules and definitions.
///
/// This struct holds all of the definitions and rules needed to validate a BIDS dataset,
/// including file rules, sidecar rules, entities, datatypes, and checks.
/// TODO: that entities/modality portion of BidsSchema is messy. It may
/// be best to figure out how to work from the metaschema directly.
#[derive(Debug, Clone)]
pub struct BidsSchema {
    /// The raw parsed JSON of the schema.
    pub raw: Value,
    /// The version of the BIDS specification this schema represents.
    pub bids_version: String,
    /// The version of the schema language itself.
    pub schema_version: String,
    /// Rules governing directories.
    pub directory_rules: HashMap<String, HashMap<String, DirectoryRule>>,
    /// Rules for validating file names, paths, and extensions.
    pub file_rules: FilesRules,
    /// Pre-parsed expressions and rules for general validation checks.
    pub check_rules: HashMap<String, CheckNode>,
    /// Rules for sidecar metadata files (JSON).
    pub sidecar_rules: HashMap<String, SidecarNode>,
    /// Generic JSON schema rules.
    pub json_rules: HashMap<String, JsonNode>,
    /// Rules for dataset_description.json. Empty from schema 2.0.0 on, which moved them into
    /// `rules.json` (see [`Self::dataset_metadata_rules_from_raw`]).
    pub dataset_metadata_rules: HashMap<String, DatasetMetadataRuleDef>,
    /// Rules for tabular data files (TSV).
    pub tabular_data_rules: HashMap<String, TabularNode>,
    /// Definitions for errors/warnings.
    pub error_rules: HashMap<String, ErrorRule>,

    /// Entity definitions from `schema.objects.entities`, keyed by entity name.
    pub entities: HashMap<String, EntityDef>,
    /// Map from entity schema key to literal name, e.g. `"subject" -> "sub"`.
    pub entity_key_to_name: HashMap<String, String>,
    /// Entity ordering from `schema.rules.entities`.
    pub entity_order: Vec<String>,
    /// The schema-derived lookups the per-file derivation needs — entity abbreviation → key,
    /// the datatype set, and datatype → modality. Built once here so `BidsContext::new` never
    /// re-walks the schema JSON per file.
    pub index: SchemaIndex,
}

impl BidsSchema {
    /// Load the bundled schema — the workspace's single source of truth, owned by the
    /// `bids-schema` crate (vendored in-tree via the `third_party/bids-schema` subtree).
    pub fn bundled() -> Result<Self, SchemaError> {
        let mut raw: Value = serde_json::from_str(bids_schema::SCHEMA_JSON)?;
        // The same always-applied overlay `bidslake::schema::Schema` merges, and for the same
        // reason: the vendored render declares no cortical-surface vocabulary, so every
        // `_hemi-L_thickness.shape.gii` an fMRIPrep tree holds matches no `rules.files` entry
        // and is reported `NotIncluded`. This crate shares no schema loading with the indexer —
        // it reads `SCHEMA_JSON` directly — so the merge has to happen on both sides or the
        // overlay's `rules.files.deriv.structural_mri` block has no reader at all.
        //
        // Only `bundled()`. `from_spec`/`from_file`/`from_url` are a caller naming their own
        // schema, and a mirror of one draft merged onto a render that may already carry it is
        // their run aborting over vocabulary they did not ask for.
        bids_schema::overlay::merge_into(&mut raw, &bids_schema::overlay::always_applied_overlay())
            .map_err(|e| SchemaError::Overlay(e.to_string()))?;
        Self::from_value(raw)
    }

    /// Resolve a schema from an optional `--schema` spec:
    ///   - the `BIDS_SCHEMA` environment variable overrides everything (URL or file path);
    ///   - `vX.Y.Z`, `stable`, or `latest` → fetched from the BIDS specification site;
    ///   - an `http(s)://` URL → fetched directly;
    ///   - anything else → treated as a local file path;
    ///   - `None` (and no env override) → the bundled schema.
    pub fn resolve(spec: Option<&str>) -> Result<Self, SchemaError> {
        if let Ok(env_spec) = std::env::var("BIDS_SCHEMA") {
            let env_spec = env_spec.trim();
            if !env_spec.is_empty() {
                return Self::from_spec(env_spec);
            }
        }
        match spec {
            None => Self::bundled(),
            Some(s) => Self::from_spec(s),
        }
    }

    fn from_spec(spec: &str) -> Result<Self, SchemaError> {
        static VERSION_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"^(v\d+\.\d+\.\d+|stable|latest)$").unwrap()
        });
        if VERSION_RE.is_match(spec) {
            let url = format!("https://bids-specification.readthedocs.io/en/{spec}/schema.json");
            Self::from_url(&url)
        } else if spec.starts_with("http://") || spec.starts_with("https://") {
            Self::from_url(spec)
        } else {
            Self::from_file(Path::new(spec))
        }
    }

    /// Fetch and parse a schema from a URL.
    pub fn from_url(url: &str) -> Result<Self, SchemaError> {
        let body = ureq::get(url)
            .call()
            .map_err(|e| SchemaError::Fetch {
                url: url.to_string(),
                source: Box::new(e),
            })?
            .into_string()?;
        Self::from_json_str(&body)
    }

    /// Load a schema from a file path.
    pub fn from_file(path: &Path) -> Result<Self, SchemaError> {
        let content = std::fs::read_to_string(path)?;
        let raw: Value = serde_json::from_str(&content)?;
        Self::from_value(raw)
    }

    /// Load a schema from a JSON string.
    pub fn from_json_str(json: &str) -> Result<Self, SchemaError> {
        let raw: Value = serde_json::from_str(json)?;
        Self::from_value(raw)
    }

    fn from_value(raw: Value) -> Result<Self, SchemaError> {
        let bids_version = version_field(&raw, "bids_version");
        let schema_version = version_field(&raw, "schema_version");

        // Parse all rule types once, before the per-file loop
        let directory_rules = Self::directory_rules_from_raw(&raw)?;
        let file_rules = Self::file_rules_from_raw(&raw)?;
        let check_rules = Self::check_rules_from_raw(&raw)?;
        let sidecar_rules = Self::sidecar_rules_from_raw(&raw)?;
        let json_rules = Self::json_rules_from_raw(&raw)?;
        let dataset_metadata_rules = Self::dataset_metadata_rules_from_raw(&raw)?;
        let tabular_data_rules = Self::tabular_data_rules_from_raw(&raw)?;
        let error_rules = Self::error_rules_from_raw(&raw)?;

        // Derive the object lookups the per-file checks reference repeatedly.
        let entities = Self::get_entities_from_raw(&raw);
        let entity_key_to_name = entities
            .iter()
            .map(|(k, v)| (k.clone(), v.name.clone()))
            .collect();
        // Reuse the shared derivations in bids-schema (single source of truth) rather than
        // re-deriving the abbreviation→key, datatype and modality tables here.
        let index = SchemaIndex::new(&raw);
        let entity_order = Self::get_entity_order_from_raw(&raw);

        Ok(Self {
            raw,
            bids_version,
            schema_version,
            directory_rules,
            file_rules,
            check_rules,
            sidecar_rules,
            json_rules,
            dataset_metadata_rules,
            tabular_data_rules,
            error_rules,
            entities,
            entity_key_to_name,
            entity_order,
            index,
        })
    }

    /// Deserialize the rule section `rules.<section>`.
    ///
    /// Whether a schema must have the section is for its metaschema to say, not this code:
    /// [`metaschema_for`] picks the vendored BIDS metaschema of the schema's `schema_version`
    /// series, and its `properties.rules.required` lists the sections a schema of that version
    /// must have. A required section that is absent is a [`SchemaError::MissingSection`]. One
    /// that is not required is empty when absent: `rules.checks` in every version so far, and
    /// `rules.dataset_metadata` from schema 2.0.0 on (see
    /// [`Self::dataset_metadata_rules_from_raw`]).
    ///
    /// A schema whose version no vendored metaschema speaks for is a
    /// [`SchemaError::UnsupportedSchemaVersion`] even with every section present, so a new major
    /// (`--schema stable` follows whatever the BIDS site serves) fails loudly until this validator
    /// has been checked against it. A section in a shape the typed rules cannot hold is a
    /// [`SchemaError::InvalidSection`].
    ///
    /// [`metaschema_for`]: bids_schema::metaschema::metaschema_for
    fn rules_section<T: DeserializeOwned + Default>(
        raw: &Value,
        section: &'static str,
    ) -> Result<T, SchemaError> {
        let schema_version = version_field(raw, "schema_version");
        let Some(metaschema) = bids_schema::metaschema::metaschema_for(&schema_version) else {
            return Err(SchemaError::UnsupportedSchemaVersion {
                schema_version,
                bids_version: version_field(raw, "bids_version"),
                supported: bids_schema::metaschema::supported_series().join(", "),
            });
        };
        match raw.get("rules").and_then(|rules| rules.get(section)) {
            Some(value) => T::deserialize(value).map_err(|source| SchemaError::InvalidSection {
                section,
                schema_version,
                bids_version: version_field(raw, "bids_version"),
                source,
            }),
            None if metaschema.rules_required.contains(&section) => {
                Err(SchemaError::MissingSection {
                    section,
                    schema_version,
                    bids_version: version_field(raw, "bids_version"),
                    metaschema: metaschema.bids_version,
                })
            }
            None => Ok(T::default()),
        }
    }

    /// Access `schema.rules.directories`.
    pub fn directory_rules_from_raw(
        raw: &Value,
    ) -> Result<HashMap<String, HashMap<String, DirectoryRule>>, SchemaError> {
        Self::rules_section(raw, "directories")
    }

    /// Access `schema.rules.files`.
    pub fn file_rules_from_raw(raw: &Value) -> Result<FilesRules, SchemaError> {
        Self::rules_section(raw, "files")
    }

    /// Access `schema.rules.checks`.
    pub fn check_rules_from_raw(raw: &Value) -> Result<HashMap<String, CheckNode>, SchemaError> {
        Self::rules_section(raw, "checks")
    }

    /// Access `schema.rules.sidecars`.
    pub fn sidecar_rules_from_raw(
        raw: &Value,
    ) -> Result<HashMap<String, SidecarNode>, SchemaError> {
        Self::rules_section(raw, "sidecars")
    }

    /// Access `schema.rules.json`.
    pub fn json_rules_from_raw(raw: &Value) -> Result<HashMap<String, JsonNode>, SchemaError> {
        Self::rules_section(raw, "json")
    }

    /// Access `schema.rules.dataset_metadata`.
    ///
    /// Schema 2.0.0 (BIDS 1.11.2) moved this section's six rules, unchanged, into
    /// `rules.json.dataset`, `rules.json.genetics` and `rules.json.atlas`
    /// (bids-standard/bids-specification#2348), and the 2.x metaschema no longer requires the
    /// section, so a 2.x schema loads with this empty. Nothing is lost: [`check_json_rules`]
    /// walks all of `rules.json` and runs the same presence check on each field that
    /// [`check_dataset_metadata_rules`] runs here.
    ///
    /// [`check_json_rules`]: crate::rules::json::check_json_rules
    /// [`check_dataset_metadata_rules`]: crate::rules::dataset_metadata::check_dataset_metadata_rules
    pub fn dataset_metadata_rules_from_raw(
        raw: &Value,
    ) -> Result<HashMap<String, DatasetMetadataRuleDef>, SchemaError> {
        Self::rules_section(raw, "dataset_metadata")
    }

    /// Access `schema.rules.tabular_data`.
    pub fn tabular_data_rules_from_raw(
        raw: &Value,
    ) -> Result<HashMap<String, TabularNode>, SchemaError> {
        Self::rules_section(raw, "tabular_data")
    }

    /// Access `schema.rules.errors`.
    fn error_rules_from_raw(raw: &Value) -> Result<HashMap<String, ErrorRule>, SchemaError> {
        Self::rules_section(raw, "errors")
    }

    // ---- Accessors for top-level sections ----

    /// Access `schema.meta`.
    pub fn meta(&self) -> &Value {
        self.raw.get("meta").unwrap_or(&Value::Null)
    }

    /// Access `schema.objects`.
    pub fn objects(&self) -> &Value {
        self.raw.get("objects").unwrap_or(&Value::Null)
    }

    /// Access `schema.rules`.
    pub fn rules(&self) -> &Value {
        self.raw.get("rules").unwrap_or(&Value::Null)
    }

    // ---- Convenience accessors (return owned types) ----

    /// Parse `schema.objects.entities` into typed entity definitions.
    fn get_entities_from_raw(raw: &Value) -> HashMap<String, EntityDef> {
        raw.get("objects")
            .and_then(|o| o.get("entities"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Access `schema.objects.suffixes`.
    pub fn suffix_objects(&self) -> &Value {
        self.objects().get("suffixes").unwrap_or(&Value::Null)
    }

    /// Access `schema.objects.extensions`.
    pub fn extensions(&self) -> HashMap<String, ExtensionDef> {
        self.objects()
            .get("extensions")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Access `schema.objects.datatypes`.
    pub fn datatype_objects(&self) -> &Value {
        self.objects().get("datatypes").unwrap_or(&Value::Null)
    }

    /// Access `schema.objects.metadata`.
    pub fn metadata_objects(&self) -> &Value {
        self.objects().get("metadata").unwrap_or(&Value::Null)
    }

    /// Resolve a schema metadata key (e.g. `"AtlasName"`) to the actual
    /// JSON field name (e.g. `"Name"`).
    ///
    /// The schema stores metadata definitions with a `"name"` property that
    /// may differ from the key. If the key has no explicit name mapping,
    /// the key itself is returned unchanged.
    pub fn metadata_field_name<'a>(&'a self, key: &'a str) -> &'a str {
        self.metadata_objects()
            .get(key)
            .and_then(|def| def.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or(key)
    }

    /// Access `schema.objects.columns`.
    pub fn column_objects(&self) -> &Value {
        self.objects().get("columns").unwrap_or(&Value::Null)
    }

    /// Parse the entity ordering list from `schema.rules.entities`.
    fn get_entity_order_from_raw(raw: &Value) -> Vec<String> {
        raw.get("rules")
            .and_then(|r| r.get("entities"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Access `schema.rules.metaentities`.
    pub fn metaentities(&self) -> Vec<String> {
        self.rules()
            .get("metaentities")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Access `schema.rules.common_principles`.
    pub fn common_principles(&self) -> Vec<String> {
        self.rules()
            .get("common_principles")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Access `schema.meta.associations`.
    pub fn associations(&self) -> &Value {
        self.meta().get("associations").unwrap_or(&Value::Null)
    }

    /// Get the set of pseudo-file extensions (extensions ending with `/`).
    /// Delegates to the shared owner in `bids-schema` (single source of truth)
    /// rather than re-deriving from the parsed `ExtensionDef` list.
    pub fn pseudo_file_extensions(&self) -> Vec<String> {
        bids_schema::pseudo_file_extensions(&self.raw)
    }

    /// Resolve a dot-separated schema path (e.g. "rules.files.raw.anat.nonparametric")
    /// into a reference to the schema value at that path.
    pub fn resolve_path(&self, path: &str) -> &Value {
        let parts: Vec<&str> = path.split('.').collect();
        let mut current = &self.raw;
        for part in &parts {
            current = current.get(*part).unwrap_or(&Value::Null);
            if current.is_null() {
                return &Value::Null;
            }
        }
        current
    }

    /// Retrieve an issue definition from the schema.
    /// This first searches `rules.errors` for a matching key, then searches
    /// `rules.checks` for an embedded `issue` object with the matching code.
    pub fn get_issue(&self, code: &str) -> Option<Issue> {
        // Check rules.errors
        if let Some(errors) = self.rules().get("errors").and_then(|e| e.as_object()) {
            // Check if passed string is the key
            if let Some(err_val) = errors.get(code) {
                return Some(Issue {
                    code: err_val
                        .get("code")
                        .and_then(|c| c.as_str())
                        .unwrap_or(code)
                        .to_string(),
                    message: err_val
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("")
                        .to_string(),
                    level: Some(Severity::from(
                        err_val
                            .get("level")
                            .and_then(|l| l.as_str())
                            .unwrap_or("error"),
                    )),
                });
            }
            // Check if passed string is the code
            for (_key, err_val) in errors {
                if let Some(c) = err_val.get("code").and_then(|c| c.as_str())
                    && c == code
                {
                    return Some(Issue {
                        code: c.to_string(),
                        message: err_val
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("")
                            .to_string(),
                        level: Some(Severity::from(
                            err_val
                                .get("level")
                                .and_then(|l| l.as_str())
                                .unwrap_or("error"),
                        )),
                    });
                }
            }
        }

        // Check rules.checks
        if let Some(checks) = self.rules().get("checks").and_then(|c| c.as_object()) {
            for (_category, category_checks) in checks {
                if let Some(cat_obj) = category_checks.as_object() {
                    for (_check_key, check_val) in cat_obj {
                        if let Some(issue_val) = check_val.get("issue") {
                            let issue_code =
                                issue_val.get("code").and_then(|c| c.as_str()).unwrap_or("");
                            if issue_code == code {
                                return Some(Issue {
                                    code: issue_code.to_string(),
                                    message: issue_val
                                        .get("message")
                                        .and_then(|m| m.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    level: Some(Severity::from(
                                        issue_val
                                            .get("level")
                                            .and_then(|l| l.as_str())
                                            .unwrap_or("error"),
                                    )),
                                });
                            }
                        }
                    }
                }
            }
        }

        None
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SchemaError {
    #[error("Failed to parse schema JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Failed to read schema file: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to fetch schema from {url}: {source}")]
    Fetch {
        url: String,
        source: Box<ureq::Error>,
    },
    /// The always-applied overlay disagreed with the vendored schema. Reachable only once
    /// `third_party/bids-schema` is bumped past BEP-011 — at which point the fix is to delete
    /// `data/overlays/bep011.json`, not to reconcile it.
    #[error("Failed to merge the always-applied overlay: {0}")]
    Overlay(String),
    /// No vendored BIDS metaschema speaks for the schema's version, so which rule sections it
    /// must have is unknown.
    #[error(
        "No vendored BIDS metaschema speaks for schema {schema_version} (BIDS {bids_version}), so \
         which rule sections it must have is unknown; this validator has metaschemas for schema \
         series {supported}"
    )]
    UnsupportedSchemaVersion {
        schema_version: String,
        bids_version: String,
        /// The series it has metaschemas for, e.g. `0.11.x, 1.x, 2.x`.
        supported: String,
    },
    /// A rule section the schema's metaschema requires is absent.
    #[error(
        "Schema {schema_version} (BIDS {bids_version}) has no `rules.{section}` section, which \
         the BIDS {metaschema} metaschema requires"
    )]
    MissingSection {
        section: &'static str,
        schema_version: String,
        bids_version: String,
        /// The BIDS release whose metaschema requires the section.
        metaschema: &'static str,
    },
    /// A rule section is present but not in the shape this validator reads.
    #[error(
        "`rules.{section}` in schema {schema_version} (BIDS {bids_version}) is not in a shape \
         this validator reads: {source}"
    )]
    InvalidSection {
        section: &'static str,
        schema_version: String,
        bids_version: String,
        source: serde_json::Error,
    },
}

/// The string at the schema's top-level `key` (`bids_version`, `schema_version`), or
/// `"unknown"` when it is absent.
fn version_field(raw: &Value, key: &str) -> String {
    raw.get(key)
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // `test_load_bundled_schema` lived here, loading the bundled schema and asserting the two
    // version strings are non-empty. `tests/integration_test.rs::test_schema_loads_and_has_rules`
    // makes the same load and the same two assertions plus several more, over the same public
    // API, so there was nothing this reached that it does not.

    #[test]
    fn test_entity_mappings() {
        let schema = BidsSchema::bundled().unwrap();
        let key_to_name = &schema.entity_key_to_name;
        assert_eq!(key_to_name.get("subject").map(|s| s.as_str()), Some("sub"));
        assert_eq!(key_to_name.get("session").map(|s| s.as_str()), Some("ses"));

        let name_to_key = schema.index.entity_name_to_key();
        assert_eq!(name_to_key.get("sub").map(|s| s.as_str()), Some("subject"));
        assert_eq!(name_to_key.get("ses").map(|s| s.as_str()), Some("session"));
    }

    #[test]
    fn test_known_datatypes() {
        let schema = BidsSchema::bundled().unwrap();
        let datatypes = schema.index.datatypes();
        assert!(datatypes.contains("anat"));
        assert!(datatypes.contains("func"));
    }

    #[test]
    fn test_entity_order() {
        let schema = BidsSchema::bundled().unwrap();
        let order = &schema.entity_order;
        assert!(!order.is_empty());
        assert_eq!(order[0], "subject");
    }

    #[test]
    fn test_resolve_path() {
        let schema = BidsSchema::bundled().unwrap();
        let val = schema.resolve_path("rules.files.raw.anat.nonparametric");
        assert!(val.get("suffixes").is_some());
    }

    /// The bundled schema's JSON for a test to break, stamped `schema_version`. The tests stamp
    /// versions no real schema has, in the series whose metaschema they mean to consult, so an
    /// error can only show the version by reading it from this JSON.
    ///
    /// Where that series' metaschema requires `rules.dataset_metadata`, as 0.11.x and 1.x do, the
    /// JSON also gets one: the bundled 2.x schema keeps those rules in `rules.json.{dataset,
    /// genetics,atlas}` (schema 2.0.0 moved them there), so they are copied back. That leaves every
    /// section a test does not remove present, and an error can only name the one it did.
    fn bundled_raw_as(schema_version: &str) -> Value {
        let mut raw = BidsSchema::bundled().unwrap().raw;
        let requires_dataset_metadata = bids_schema::metaschema::metaschema_for(schema_version)
            .is_some_and(|metaschema| metaschema.rules_required.contains(&"dataset_metadata"));
        if requires_dataset_metadata && raw["rules"].get("dataset_metadata").is_none() {
            let mut dataset_metadata = serde_json::Map::new();
            for category in ["dataset", "genetics", "atlas"] {
                dataset_metadata
                    .extend(raw["rules"]["json"][category].as_object().unwrap().clone());
            }
            raw["rules"]["dataset_metadata"] = Value::Object(dataset_metadata);
        }
        raw["schema_version"] = schema_version.into();
        raw
    }

    /// `raw` without a `rules.<section>`, whether or not it had one: the bundled 2.x schema has
    /// no `rules.dataset_metadata` to remove.
    fn without_rules_section(raw: &mut Value, section: &str) {
        raw["rules"].as_object_mut().unwrap().remove(section);
    }

    /// Without a rule section its metaschema requires, loading fails with an error naming the
    /// section, the schema's version and the metaschema. Each of these used to panic in
    /// `from_value(..).unwrap()`.
    #[rstest::rstest]
    #[case::directories("1.99.0", "directories", "1.11.1")]
    #[case::files("1.99.0", "files", "1.11.1")]
    #[case::sidecars("1.99.0", "sidecars", "1.11.1")]
    #[case::json("1.99.0", "json", "1.11.1")]
    #[case::tabular_data("1.99.0", "tabular_data", "1.11.1")]
    #[case::errors("1.99.0", "errors", "1.11.1")]
    #[case::dataset_metadata_in_1_x("1.99.0", "dataset_metadata", "1.11.1")]
    #[case::dataset_metadata_in_0_11_x("0.11.99", "dataset_metadata", "1.10.0")]
    #[case::directories_in_2_x("2.99.0", "directories", "1.11.2")]
    fn an_absent_required_rules_section_is_an_error_naming_it(
        #[case] schema_version: &str,
        #[case] section: &str,
        #[case] metaschema: &str,
    ) {
        let mut raw = bundled_raw_as(schema_version);
        without_rules_section(&mut raw, section);

        let err = BidsSchema::from_value(raw).unwrap_err();

        assert!(
            matches!(&err, SchemaError::MissingSection { section: s, schema_version: v, metaschema: m, .. }
                if *s == section && v == schema_version && *m == metaschema),
            "{err:?}"
        );
        let message = err.to_string();
        assert!(
            message.contains(&format!("`rules.{section}`"))
                && message.contains(schema_version)
                && message.contains(&format!("BIDS {metaschema} metaschema")),
            "{message}"
        );
    }

    /// A rule section its metaschema does not require loads empty when absent: `checks` in every
    /// version, and `dataset_metadata` once 2.x moved its rules into `rules.json`.
    #[rstest::rstest]
    #[case::checks_in_1_x("1.99.0", "checks")]
    #[case::checks_in_2_x("2.99.0", "checks")]
    #[case::dataset_metadata_in_2_x("2.99.0", "dataset_metadata")]
    fn an_absent_optional_rules_section_is_empty(
        #[case] schema_version: &str,
        #[case] section: &str,
    ) {
        let mut raw = bundled_raw_as(schema_version);
        without_rules_section(&mut raw, section);

        let schema = BidsSchema::from_value(raw).unwrap();

        let empty = match section {
            "checks" => schema.check_rules.is_empty(),
            "dataset_metadata" => schema.dataset_metadata_rules.is_empty(),
            _ => unreachable!("no case removes {section}"),
        };
        assert!(empty, "rules.{section} came back non-empty");
    }

    /// A schema no vendored metaschema speaks for fails to load even with every section present,
    /// with an error naming its version and the series this validator has metaschemas for.
    #[rstest::rstest]
    #[case::bids_1_8_0(Some("0.6.0"), "0.6.0")]
    #[case::next_major(Some("3.0.0"), "3.0.0")]
    #[case::absent(None, "unknown")]
    fn a_schema_version_without_a_vendored_metaschema_is_an_error_naming_it(
        #[case] stamp: Option<&str>,
        #[case] shown: &str,
    ) {
        let mut raw = BidsSchema::bundled().unwrap().raw;
        match stamp {
            Some(schema_version) => raw["schema_version"] = schema_version.into(),
            None => {
                raw.as_object_mut()
                    .unwrap()
                    .remove("schema_version")
                    .unwrap();
            }
        }

        let err = BidsSchema::from_value(raw).unwrap_err();

        assert!(
            matches!(&err, SchemaError::UnsupportedSchemaVersion { schema_version, .. }
                if schema_version == shown),
            "{err:?}"
        );
        let message = err.to_string();
        let supported = bids_schema::metaschema::supported_series().join(", ");
        assert!(
            message.contains(&format!("schema {shown} ")) && message.contains(&supported),
            "{message}"
        );
    }

    /// A rule section that is present but in a shape the typed rules cannot hold is an error
    /// naming it, not a panic.
    #[test]
    fn a_rules_section_in_another_shape_is_an_error_naming_it() {
        let mut raw = bundled_raw_as("1.99.0");
        raw["rules"]["checks"] = serde_json::json!(["not", "a", "map"]);

        let err = BidsSchema::from_value(raw).unwrap_err();

        assert!(
            matches!(&err, SchemaError::InvalidSection { section: "checks", schema_version, .. }
                if schema_version == "1.99.0"),
            "{err:?}"
        );
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct EntityDef {
    pub name: String,
    pub entity: Option<String>,
    pub display_name: Option<String>,
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub type_: Option<String>,
    pub format: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ExtensionDef {
    pub value: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
}
