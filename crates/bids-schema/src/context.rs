//! The per-file selector context used to evaluate BIDS schema expressions.
//!
//! [`FileContext`] is everything about a file that follows from its name, its path and the
//! schema — no I/O. Both the validator and bidslake derive one per file and then read the
//! fields they need, rather than each re-deriving the same facts; and
//! [`FileContext::to_selector_value`] renders the single `{ path, extension, suffix, datatype,
//! modality, entities }` object they feed to
//! [`expression::do_selectors_select`](crate::expression::do_selectors_select).
//!
//! The lookups that derivation needs depend only on the schema, so they live in
//! [`SchemaIndex`], built once and passed in.

use crate::term_map::FileFacts;
use bids_core::entities::{BidsFileParts, read_entities, resolve_entities};
use bids_core::filetree::BidsFile;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// Map each entity's abbreviation (`entity`, falling back to `name`) → its schema object-key,
/// from `schema.objects.entities`. e.g. `"sub" → "subject"`. Used to lift a filename's raw
/// entity keys into the schema's namespace.
pub fn entity_name_to_key(schema: &Value) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(ents) = schema
        .get("objects")
        .and_then(|o| o.get("entities"))
        .and_then(|e| e.as_object())
    {
        for (key, def) in ents {
            let abbr = def
                .get("entity")
                .and_then(|v| v.as_str())
                .or_else(|| def.get("name").and_then(|v| v.as_str()));
            if let Some(abbr) = abbr {
                map.insert(abbr.to_string(), key.clone());
            }
        }
    }
    map
}

/// The `entities` that an expression sees: every label under the entity's short name and under its
/// key in `objects.entities`. The schema's rules use either, as in `"res" in entities` and
/// `entities.resolution`.
pub fn entities_value(short: &HashMap<String, String>, keyed: &HashMap<String, String>) -> Value {
    let both = short.iter().chain(keyed);
    both.map(|(name, label)| (name, label.as_str())).collect()
}

/// The schema-derived lookups [`FileContext::derive`] needs, in a form that answers in one hash
/// probe.
///
/// Every field depends only on the schema, never on the file, so callers build this **once**
/// and pass it in for every file rather than re-walking the schema JSON per file. Without it,
/// each file costs two B-tree descents for its datatype and a linear scan of `rules.modalities`
/// for its modality.
#[derive(Debug, Clone)]
pub struct SchemaIndex {
    entity_name_to_key: HashMap<String, String>,
    datatypes: HashSet<String>,
    datatype_to_modality: HashMap<String, String>,
}

impl SchemaIndex {
    /// Derive the lookups from the raw schema JSON.
    pub fn new(schema: &Value) -> Self {
        let datatypes: HashSet<String> = crate::datatypes::datatypes(schema).into_iter().collect();

        // `rules.modalities` is modality → datatypes, so this inverts it; nothing in the schema
        // forbids a datatype appearing under two modalities, and the inversion has to answer
        // deterministically if one ever does. `or_insert` keeps the first in iteration order,
        // and `serde_json::Map` is a `BTreeMap` here (the workspace does not enable
        // `preserve_order`), so that means the alphabetically-first modality name.
        let mut datatype_to_modality = HashMap::new();
        if let Some(mods) = schema
            .get("rules")
            .and_then(|r| r.get("modalities"))
            .and_then(|m| m.as_object())
        {
            for (mod_name, def) in mods {
                let Some(dts) = def.get("datatypes").and_then(|d| d.as_array()) else {
                    continue;
                };
                for dt in dts.iter().filter_map(|d| d.as_str()) {
                    datatype_to_modality
                        .entry(dt.to_string())
                        .or_insert_with(|| mod_name.clone());
                }
            }
        }

        Self {
            entity_name_to_key: entity_name_to_key(schema),
            datatypes,
            datatype_to_modality,
        }
    }

    /// The entity abbreviation → schema-key map, e.g. `"sub" → "subject"`.
    pub fn entity_name_to_key(&self) -> &HashMap<String, String> {
        &self.entity_name_to_key
    }

    /// The schema's datatype directory names (`anat`, `func`, `eeg`, …).
    pub fn datatypes(&self) -> &HashSet<String> {
        &self.datatypes
    }

    /// The datatype `path` sits in, if its immediate parent directory names one. Borrowed from
    /// `path`, so a per-file loop pays no allocation; the rule itself is
    /// [`bids_core::datatype::parent_datatype`].
    pub fn datatype<'a>(&self, path: &'a str) -> Option<&'a str> {
        bids_core::datatype::parent_datatype(path, &self.datatypes)
    }

    /// The modality owning `datatype` — the reverse of `rules.modalities`, as one hash lookup.
    pub fn modality(&self, datatype: &str) -> Option<&str> {
        self.datatype_to_modality.get(datatype).map(String::as_str)
    }
}

/// Everything about a file that follows from its name, its path and the schema — no I/O.
///
/// Derived **once** per file. The caller reads the typed fields it needs and renders the
/// selector subset with [`to_selector_value`](Self::to_selector_value); deriving the facts a
/// second time to build that JSON is the bug this type exists to prevent.
#[derive(Debug, Clone)]
pub struct FileContext {
    /// The file's path relative to the dataset root.
    pub path: String,
    /// The parsed filename: stem, suffix, extension, raw entities, and their order.
    pub parts: BidsFileParts,
    /// `parts.entities` lifted into the schema's key namespace (`subject`, not `sub`).
    pub entities: HashMap<String, String>,
    /// The datatype directory the file sits in, if it names a known datatype.
    pub datatype: Option<String>,
    /// The modality owning `datatype`.
    pub modality: Option<String>,
}

impl FileContext {
    /// Derive the facts for `file` against a pre-built [`SchemaIndex`].
    pub fn derive(file: &BidsFile, index: &SchemaIndex) -> Self {
        let datatype = index.datatype(&file.path).map(str::to_string);
        let modality = datatype
            .as_deref()
            .and_then(|dt| index.modality(dt))
            .map(str::to_string);
        let parts = read_entities(&file.name);
        let entities = resolve_entities(&parts.entities, index.entity_name_to_key());

        Self {
            path: file.path.clone(),
            parts,
            entities,
            datatype,
            modality,
        }
    }

    /// The facts for a file whose name states none of them, from the concepts a term map
    /// projected onto its path.
    ///
    /// A selector sees no difference: this renders what [`derive`](Self::derive) renders for a
    /// BIDS-named file with the same concepts, `path` aside. That is what lets a rule of the
    /// schema be asked about a file from a layout that is not BIDS. A concept the term map left
    /// out reads as it does for a name that lacks it, an empty suffix or extension and a null
    /// datatype.
    pub fn projected(rel_path: &str, facts: &FileFacts, index: &SchemaIndex) -> Self {
        let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
        let extension = facts.extension.clone().unwrap_or_default();
        let parts = BidsFileParts {
            stem: name
                .strip_suffix(extension.as_str())
                .unwrap_or(name)
                .to_string(),
            suffix: facts.suffix.clone().unwrap_or_default(),
            extension,
            entities: facts.entities.clone().into_iter().collect(),
            entity_keys: facts.entities.keys().cloned().collect(),
        };
        let modality = facts
            .datatype
            .as_deref()
            .and_then(|dt| index.modality(dt))
            .map(str::to_string);

        Self {
            // A selector's path is relative to the dataset root, with a leading slash.
            path: format!("/{rel_path}"),
            entities: resolve_entities(&parts.entities, index.entity_name_to_key()),
            parts,
            datatype: facts.datatype.clone(),
            modality,
        }
    }

    /// The `{ path, extension, suffix, datatype, modality, entities }` object fed to
    /// [`do_selectors_select`](crate::expression::do_selectors_select) — the *selector subset*
    /// of these facts.
    ///
    /// Contrast the validator's `BidsContext::to_file_value`, which renders the full `file`
    /// scope (sidecar, columns, headers, associations) once those have been read. The shared
    /// `dataset`/`schema`/`subject` scopes are left to the caller's
    /// [`EvalContext`](crate::expression::EvalContext).
    pub fn to_selector_value(&self) -> Value {
        json!({
            "path": self.path,
            "extension": self.parts.extension,
            "suffix": self.parts.suffix,
            "datatype": self.datatype,
            "modality": self.modality,
            "entities": entities_value(&self.parts.entities, &self.entities),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term_map::TermMap;
    use rstest::rstest;
    use std::path::PathBuf;

    fn schema() -> Value {
        serde_json::from_str(crate::SCHEMA_JSON).unwrap()
    }

    fn file(path: &str) -> BidsFile {
        BidsFile {
            name: path.rsplit('/').next().unwrap().to_string(),
            path: path.to_string(),
            absolute_path: PathBuf::new(),
        }
    }

    /// The selector context's shape is a contract with every `meta.associations` and
    /// `rules.checks` selector in the schema: the key names, the fact that an entity arrives under
    /// both of its names (`sub` and `subject`), and — for a file outside a datatype
    /// directory — that `datatype`/`modality` are present and **null** rather than absent.
    /// `EvalContext::get` distinguishes those two (`Some(&Null)` vs `None`), and selectors such
    /// as `datatype == "func"` see different things, so the null case is pinned deliberately.
    #[test]
    fn selector_value_shape_is_pinned() {
        let index = SchemaIndex::new(&schema());

        let bold = file("/sub-01/func/sub-01_task-rest_run-01_bold.nii.gz");
        assert_eq!(
            FileContext::derive(&bold, &index).to_selector_value(),
            json!({
                "path": "/sub-01/func/sub-01_task-rest_run-01_bold.nii.gz",
                "extension": ".nii.gz",
                "suffix": "bold",
                "datatype": "func",
                "modality": "mri",
                "entities": { "sub": "01", "subject": "01", "task": "rest", "run": "01" },
            })
        );

        let desc = file("/dataset_description.json");
        assert_eq!(
            FileContext::derive(&desc, &index).to_selector_value(),
            json!({
                "path": "/dataset_description.json",
                "extension": ".json",
                "suffix": "description",
                "datatype": null,
                "modality": null,
                "entities": {},
            })
        );

        // `.bval` must survive as the extension intact — association resolution keys on it.
        let bval = file("/sub-01/dwi/sub-01_dwi.bval");
        assert_eq!(
            FileContext::derive(&bval, &index).to_selector_value(),
            json!({
                "path": "/sub-01/dwi/sub-01_dwi.bval",
                "extension": ".bval",
                "suffix": "dwi",
                "datatype": "dwi",
                "modality": "mri",
                "entities": { "sub": "01", "subject": "01" },
            })
        );
    }

    /// What a one-mapping term map says about `rel_path`, rendered for a selector.
    fn projected(rel_path: &str, entities: Value, concepts: Value) -> Value {
        let document = json!({
            "Mappings": [{ "Template": ".+", "Entities": entities, "Concepts": concepts }]
        });
        let map = TermMap::from_file(serde_json::from_value(document).unwrap()).unwrap();
        let facts = map
            .classify(rel_path)
            .expect("the template matches any path");
        FileContext::projected(rel_path, &facts, &SchemaIndex::new(&schema())).to_selector_value()
    }

    /// A rule cannot tell where a file's concepts came from. A term-mapped file renders the
    /// object that a BIDS name with the same concepts does, apart from the path itself.
    #[test]
    fn a_projected_file_reads_like_a_bids_named_one() {
        let bids_named = file("/sub-01/func/sub-01_task-rest_run-1_bold.nii.gz");
        let mut expected =
            FileContext::derive(&bids_named, &SchemaIndex::new(&schema())).to_selector_value();
        expected["path"] = json!("/01/Results/rfMRI_REST1_LR/rfMRI_REST1_LR.nii.gz");

        let actual = projected(
            "01/Results/rfMRI_REST1_LR/rfMRI_REST1_LR.nii.gz",
            json!({ "sub": "01", "task": "rest", "run": "1" }),
            json!({ "datatype": "func", "suffix": "bold" }),
        );

        assert_eq!(actual, expected);
    }

    /// A concept that the term map leaves out reads as it does for a name that lacks it.
    #[test]
    fn a_concept_that_is_not_projected_reads_as_absent() {
        assert_eq!(
            projected("01/T1w/xfms/log", json!({ "sub": "01" }), json!({})),
            json!({
                "path": "/01/T1w/xfms/log",
                "extension": "",
                "suffix": "",
                "datatype": null,
                "modality": null,
                "entities": { "sub": "01", "subject": "01" },
            })
        );
    }

    // `the_index_resolves_datatype` lived here, restating the eight corpus shapes that
    // `bids_core::datatype::tests::parent_datatype_over_the_corpus_shapes` already covers —
    // `SchemaIndex::datatype` is a one-line delegation to it. What is specific to this crate
    // is that the *real* schema fills `SchemaIndex.datatypes`, and that is pinned by
    // `datatypes::tests::the_schema_declares_the_expected_vocabulary` plus the end-to-end
    // `selector_value_shape_is_pinned` below.

    #[rstest]
    #[case("anat", Some("mri"))]
    #[case("func", Some("mri"))]
    #[case("dwi", Some("mri"))]
    #[case("fmap", Some("mri"))]
    #[case("eeg", Some("eeg"))]
    #[case("meg", Some("meg"))]
    #[case::not_a_datatype("not-a-datatype", None)]
    fn the_index_resolves_modality(#[case] datatype: &str, #[case] expected: Option<&str>) {
        let index = SchemaIndex::new(&schema());

        assert_eq!(index.modality(datatype), expected, "modality of {datatype}");
    }

    /// `objects.datatypes` and `rules.modalities` do not cover the same set: `phenotype` is
    /// a datatype that belongs to no modality, so `modality()` answers `None` for a file
    /// that has a perfectly good datatype. Pinned because it is easy to assume otherwise,
    /// and because a *second* uncovered datatype appearing should be a decision, not a
    /// silent `None` reaching `dataset.modalities` and the rules gated on it.
    #[test]
    fn phenotype_is_the_only_datatype_with_no_modality() {
        let schema = schema();
        let index = SchemaIndex::new(&schema);

        let uncovered: Vec<String> = crate::datatypes::datatypes(&schema)
            .into_iter()
            .filter(|dt| index.modality(dt).is_none())
            .collect();

        assert_eq!(uncovered, ["phenotype"]);
    }
}
