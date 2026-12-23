//! Which fields BIDS declares for a dataset's own `dataset_description.json`, derived from the
//! schema's rules rather than listed.
//!
//! The schema declares a JSON file's fields in rules, each with `selectors` that say which files
//! it is about and `fields` that name entries of `objects.metadata`. Several rules cover this one
//! file (BIDS 1.11.2 has `dataset_description`, `dataset_authors`, `derivative_description` and
//! `dataset_description_with_genetics`), and schema 2.0.0 moved them, from
//! `rules.dataset_metadata` to `rules.json`. So nothing here names a rule or a section:
//!
//! - **Where to look** is for the schema's release metaschema to say. It lists the `rules`
//!   sections a schema of that version must have, and those are the ones searched (see
//!   [`rule_sections`]).
//! - **Which rules count** are the ones that select the file by its path (see
//!   [`describes_dataset`]).

use super::dynamic::json_type_to_sql;
use super::tabular::Selector;
use anyhow::{Result, ensure};
use bids_schema::metaschema::metaschema_for;
use serde_json::{Map, Value};
use std::collections::HashMap;

/// The file the rules are about, as their `path` selectors spell it: relative to the dataset
/// root, with a leading slash.
const DESCRIPTION_PATH: &str = "/dataset_description.json";

/// The fields BIDS declares for `dataset_description.json`: the name the file gives each one, and
/// the DuckDB type of its column.
///
/// A rule lists fields by their key in `objects.metadata`, and the entry's `name` is what a file
/// calls it (`AtlasName` is a second `Name`). A key with no entry has neither a name nor a type,
/// so it gets no column and its value stays in `other_data`. BIDS 1.8.0 lists two such keys,
/// `GeneratedBy[]` and `Genetics{}`.
///
/// # Errors
///
/// When no rule declares a field for the file. Code that reads the table selects some of these
/// columns by name, so a table without them would only fail later and say less.
pub(super) fn description_fields(schema: &Value) -> Result<HashMap<String, String>> {
    let sections = rule_sections(schema);
    let metadata = &schema["objects"]["metadata"];
    let mut fields = HashMap::new();
    for rule in sections
        .iter()
        .flat_map(|(_, section)| field_rules(section))
        .filter(|rule| describes_dataset(rule))
    {
        for key in rule["fields"].as_object().into_iter().flat_map(Map::keys) {
            let Some(definition) = metadata.get(key) else {
                continue;
            };
            let name = definition["name"].as_str().unwrap_or(key);
            fields.insert(name.to_string(), json_type_to_sql(definition));
        }
    }
    ensure!(
        !fields.is_empty(),
        "schema {} (BIDS {}) declares no fields for `{DESCRIPTION_PATH}`: no rule in \
         rules.{{{}}} selects that path",
        schema["schema_version"].as_str().unwrap_or("unknown"),
        schema["bids_version"].as_str().unwrap_or("unknown"),
        sections
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", "),
    );
    Ok(fields)
}

/// The sections of `rules` to search, by name: the ones the schema's release metaschema requires.
///
/// Every section, when no vendored metaschema speaks for the schema's version (BIDS 1.9.0 and
/// earlier, or a major newer than the vendored ones). Such a schema still loads here, where the
/// validator refuses it: an index makes no claim about whether the dataset is valid.
fn rule_sections(schema: &Value) -> Vec<(&str, &Value)> {
    let version = schema["schema_version"].as_str().unwrap_or_default();
    let required = metaschema_for(version).map(|metaschema| metaschema.rules_required);
    schema["rules"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, section)| (name.as_str(), section))
        .filter(|(name, _)| required.is_none_or(|required| required.contains(name)))
        .collect()
}

/// Every rule under `node` that declares `fields`, however deep the groups above it nest.
pub(super) fn field_rules(node: &Value) -> Vec<&Map<String, Value>> {
    let Some(object) = node.as_object() else {
        return Vec::new();
    };
    if object.get("fields").is_some_and(Value::is_object) {
        return vec![object];
    }
    object.values().flat_map(field_rules).collect()
}

/// Whether `rule` is about a dataset's own description: one of its selectors pins the path.
///
/// The path, because the suffix is ambiguous: `dataset_description.json` and an atlas's
/// `atlas-<label>_description.json` both have the suffix `description`, and BIDS declares fields
/// for the atlas (`Description`, `Species`) that it does not declare for a dataset.
///
/// A rule's other selectors are conditions on the dataset (`json.DatasetType == "derivative"`,
/// `exists('genetic_info.json', 'dataset')`) and are ignored. The table holds every dataset in the
/// catalog, so it needs a column for each field any of them may carry.
fn describes_dataset(rule: &Map<String, Value>) -> bool {
    rule.get("selectors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|selector| {
            matches!(Selector::parse(selector), Selector::Path(path) if path == DESCRIPTION_PATH)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bids_schema::metaschema::METASCHEMAS;
    use rstest::rstest;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn bundled() -> Value {
        serde_json::from_str(bids_schema::SCHEMA_JSON).unwrap()
    }

    /// The bundled schema with its `rules.json.dataset` and `rules.json.genetics` rules back in
    /// `rules.dataset_metadata`, where every schema before 2.0.0 keeps them, stamped
    /// `schema_version`. Moving the rules keeps each one identical, so where they are is all that
    /// differs from [`bundled`].
    fn before_schema_2(schema_version: &str) -> Value {
        let mut schema = bundled();
        let json = schema["rules"]["json"].as_object_mut().unwrap();
        let mut moved = Map::new();
        for group in ["dataset", "genetics"] {
            let Some(Value::Object(rules)) = json.remove(group) else {
                panic!("the bundled schema has no rules.json.{group} to move");
            };
            moved.extend(rules);
        }
        schema["rules"]["dataset_metadata"] = Value::Object(moved);
        schema["schema_version"] = json!(schema_version);
        schema
    }

    /// A schema with one rule about `dataset_description.json`, which lists `fields`, and these
    /// `metadata` definitions.
    fn declaring(fields: Value, metadata: Value) -> Value {
        json!({
            "schema_version": "2.0.0",
            "bids_version": "1.11.2",
            "objects": {"metadata": metadata},
            "rules": {"json": {"dataset": {"dataset_description": {
                "selectors": ["path == \"/dataset_description.json\""],
                "fields": fields,
            }}}},
        })
    }

    /// Pins what the derivation yields for the bundled schema, so a schema bump that changes the
    /// table's columns shows up here rather than in someone's catalog. `Keywords` and `Genetics`
    /// are the two that the list this replaced had missed. `Description` is an atlas's field, so
    /// it must not appear, though datasets do put one in this file.
    #[test]
    fn the_bundled_schema_declares_these_fields() {
        let fields: BTreeMap<_, _> = description_fields(&bundled())
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            fields,
            BTreeMap::from(
                [
                    ("Acknowledgements", "TEXT"),
                    ("Authors", "TEXT"),
                    ("BIDSVersion", "TEXT"),
                    ("DatasetDOI", "TEXT"),
                    ("DatasetLinks", "JSON"),
                    ("DatasetType", "TEXT"),
                    ("EthicsApprovals", "TEXT"),
                    ("Funding", "TEXT"),
                    ("GeneratedBy", "TEXT"),
                    ("Genetics", "JSON"),
                    ("HEDVersion", "TEXT"),
                    ("HowToAcknowledge", "TEXT"),
                    ("Keywords", "TEXT"),
                    ("License", "TEXT"),
                    ("Name", "TEXT"),
                    ("ReferencesAndLinks", "TEXT"),
                    ("SourceDatasets", "TEXT"),
                ]
                .map(|(name, sql_type)| (name.to_string(), sql_type.to_string()))
            )
        );
    }

    /// The rules yield the same fields from where they were before schema 2.0.0, whether a
    /// metaschema says to look there (1.x) or none speaks for the version at all (BIDS 1.8.0).
    #[rstest]
    #[case::a_1x_schema("1.2.1")]
    #[case::a_schema_older_than_the_metaschemas("0.6.0")]
    fn the_rules_are_found_where_an_older_schema_keeps_them(#[case] schema_version: &str) {
        assert_eq!(
            description_fields(&before_schema_2(schema_version)).unwrap(),
            description_fields(&bundled()).unwrap()
        );
    }

    /// The metaschema decides where to look, not the presence of a familiar section. A 2.x schema
    /// has no `rules.dataset_metadata`, so rules left there are not found, and finding none is an
    /// error rather than a table with no fields.
    #[test]
    fn rules_outside_the_sections_the_metaschema_requires_are_not_found() {
        let error = description_fields(&before_schema_2("2.0.0"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("declares no fields for `/dataset_description.json`"),
            "{error}"
        );
    }

    /// A field is named as the file spells it, not by its schema key, and a key nothing defines
    /// is left out rather than guessed at.
    #[test]
    fn a_field_takes_its_definitions_name() {
        let schema = declaring(
            json!({"Name__dataset": "required", "Undefined[]": "optional"}),
            json!({"Name__dataset": {"name": "Name", "type": "string"}}),
        );
        assert_eq!(
            description_fields(&schema).unwrap(),
            HashMap::from([("Name".to_string(), "TEXT".to_string())])
        );
    }

    /// What [`field_rules`] and [`description_fields`] take for granted about the shape of a
    /// schema is what every release metaschema requires of one: a `rules.json` rule has
    /// `selectors` and `fields`, and an `objects.metadata` entry has a `name`.
    #[test]
    fn every_vendored_metaschema_requires_the_shape_read_here() {
        for metaschema in METASCHEMAS {
            let json: Value = serde_json::from_str(metaschema.json).unwrap();
            let required = |pointer: &str| json.pointer(pointer).cloned().unwrap_or_default();
            assert_eq!(
                [
                    required("/definitions/json/patternProperties/^[a-zA-Z0-9_]+$/required"),
                    required("/definitions/termTypes/nameValue/required"),
                ],
                [json!(["selectors", "fields"]), json!(["name"])],
                "BIDS {}",
                metaschema.bids_version
            );
        }
    }
}
