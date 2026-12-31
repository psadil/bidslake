use crate::context::BidsContext;
use crate::issues::{BidsIssue, DatasetIssues, Severity};
use crate::schema::BidsSchema;
use bids_schema::term_map::{TermMap, any_recognizes_under};
use regex::Regex;
use std::sync::OnceLock;

fn alphanumeric_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9+]+$").unwrap())
}

fn index_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9]+$").unwrap())
}

pub fn check_entity_rules(context: &BidsContext, schema: &BidsSchema, issues: &mut DatasetIssues) {
    let entity_keys = &context.entity_keys;

    if entity_keys.is_empty() {
        return;
    }
    let entities_map = &context.raw_entities;
    let file_path = &context.path;

    let schema_entities = &schema.entities;
    let name_to_key = schema.index.entity_name_to_key();
    let rules_entities = &schema.entity_order;

    let mut last_schema_index: Option<usize> = None;

    for short_name in entity_keys {
        // Find the schema key for this short name (e.g., "sub" -> "subject")
        let schema_key = match name_to_key.get(short_name) {
            Some(key) => key,
            None => {
                issues.add(BidsIssue {
                    code: "UNKNOWN_ENTITY".to_string(),
                    sub_code: None,
                    message: format!("Unknown entity '{}' found in filename.", short_name),
                    severity: Severity::Error,
                    location: file_path.clone(),
                    rule: None,
                    sub_message: None,
                });
                continue;
            }
        };

        // 1. Check order
        if let Some(expected_index) = rules_entities.iter().position(|e| e == schema_key) {
            if let Some(last_idx) = last_schema_index
                && expected_index < last_idx
            {
                issues.add(BidsIssue {
                    code: "ENTITY_ORDER_INCORRECT".to_string(),
                    sub_code: None,
                    message: format!(
                        "Entity '{}' appears out of order in the filename according to the schema.",
                        short_name
                    ),
                    severity: Severity::Error,
                    location: file_path.clone(),
                    rule: None,
                    sub_message: None,
                });
            }
            last_schema_index = Some(expected_index);
        }

        // 2. Check format
        if let Some(entity_def) = schema_entities.get(schema_key)
            && let Some(value) = entities_map.get(short_name)
        {
            if value == "NOENTITY" {
                continue;
            }

            if let Some(format) = &entity_def.format {
                let is_valid = match format.as_str() {
                    "label" => alphanumeric_regex().is_match(value),
                    "index" => index_regex().is_match(value),
                    _ => true, // Unknown formats are assumed valid
                };

                if !is_valid {
                    issues.add(BidsIssue {
                        code: "INVALID_ENTITY_VALUE".to_string(),
                        sub_code: None,
                        message: format!(
                            "Entity '{}' has invalid value '{}'. Expected format: {}",
                            short_name, value, format
                        ),
                        severity: Severity::Error,
                        location: file_path.clone(),
                        rule: None,
                        sub_message: None,
                    });
                }
            }
        }
    }
}

/// Report a file whose name has a part that is not an entity with a label, like `task-` or `foo`.
///
/// BIDS makes a filename of entities, which are key-value pairs, and a suffix, all separated by
/// underscores. [`check_entity_rules`] does not see such a part: the parser drops it, or stores a
/// placeholder for the label.
///
/// Only for the files that BIDS names by their suffix, so [`check_file_rules`] has to run first.
///
/// [`check_file_rules`]: crate::rules::files::check_file_rules
pub fn check_entity_labels(
    context: &BidsContext,
    schema: &BidsSchema,
    term_maps: &[TermMap],
    issues: &mut DatasetIssues,
) {
    // The part after the last underscore is the suffix.
    let Some((entities, _)) = context.stem.rsplit_once('_') else {
        return;
    };
    let problems: Vec<String> = entities
        .split('_')
        .filter_map(|part| label_problem(part, schema))
        .collect();
    if problems.is_empty() || !is_made_of_entities(context, schema, term_maps) {
        return;
    }
    issues.add_issue(
        "ENTITY_WITH_NO_LABEL",
        "Each part of a filename before the suffix must be an entity with a label or index, \
         such as 'task-rest'.",
        Severity::Error,
        &context.path,
        None,
        Some(&problems.join(", ")),
    );
}

/// Report a file whose name has the same entity more than once, like `task-rest_task-nback`.
///
/// BIDS forbids that in any filename. [`check_entity_rules`] does not see it, as the parser keeps
/// only the last label of an entity.
///
/// Only for the files that BIDS names by their suffix, so [`check_file_rules`] has to run first.
///
/// [`check_file_rules`]: crate::rules::files::check_file_rules
pub fn check_repeated_entities(
    context: &BidsContext,
    schema: &BidsSchema,
    term_maps: &[TermMap],
    issues: &mut DatasetIssues,
) {
    let names = &context.entity_keys;
    // Each one only the second time that it appears, so that a third does not list it again.
    let repeated: Vec<String> = names
        .iter()
        .enumerate()
        .filter(|(index, name)| names[..*index].iter().filter(|n| n == name).count() == 1)
        .map(|(_, name)| format!("'{name}' is repeated"))
        .collect();
    if repeated.is_empty() || !is_made_of_entities(context, schema, term_maps) {
        return;
    }
    issues.add_issue(
        "FILENAME_MISMATCH",
        "An entity must not appear more than once in a filename.",
        Severity::Error,
        &context.path,
        None,
        Some(&repeated.join(", ")),
    );
}

/// Whether BIDS makes the name of a file of entities and a suffix.
fn is_made_of_entities(context: &BidsContext, schema: &BidsSchema, term_maps: &[TermMap]) -> bool {
    // Other rules go by the whole name, and one of them is enough to allow it. In a derivative
    // dataset, `dataset_description.json` also has the suffix of `atlas-<label>_description.json`.
    let rules = &context.filename_rules;
    let named_by_suffix = !rules.is_empty()
        && rules
            .iter()
            .all(|rule| !schema.resolve_path(&format!("{rule}.suffixes")).is_null());
    // Such a rule matches by the suffix alone, so one also matches HCP's `nodif_brain_mask.nii.gz`.
    named_by_suffix && !any_recognizes_under(term_maps, &context.path)
}

/// What keeps a part of a filename from being an entity with a label, if anything.
fn label_problem(part: &str, schema: &BidsSchema) -> Option<String> {
    let (name, label) = part.split_once('-').unwrap_or((part, ""));
    if !name.is_empty() && !label.is_empty() {
        return None;
    }
    // What the schema wants after the name of the entity, `label` or `index`.
    let format = schema
        .index
        .entity_name_to_key()
        .get(name)
        .and_then(|key| schema.entities.get(key)?.format.as_deref());
    Some(match format {
        Some(format) => format!("'{part}' has no {format}"),
        None if part.is_empty() => "there is an extra underscore".to_string(),
        None => format!("'{part}' is not an entity"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{BidsContext, DatasetContext};
    use crate::filetree::{BidsFile, FileTree};
    use crate::schema::BidsSchema;

    async fn build_context(filename: &str, schema: &BidsSchema) -> BidsContext {
        let file = BidsFile {
            name: filename.to_string(),
            path: format!("/{}", filename),
            absolute_path: format!("/dummy/{}", filename).into(),
        };
        let mut tree = FileTree {
            name: String::new(),
            path: "/".to_string(),
            directories: vec![],
            files: vec![],
        };
        tree.files.push(file.clone());
        let mut issues = DatasetIssues::default();
        let ds_ctx = DatasetContext::new(tree, schema, None, &mut issues).await;
        let assoc_index = bids_core::inheritance::AssociationIndex::new(&ds_ctx.tree);
        BidsContext::new(&file, &ds_ctx, &assoc_index, schema).await
    }

    #[tokio::test]
    async fn test_valid_entity_order_and_format() {
        let schema = BidsSchema::bundled().unwrap();
        let ctx = build_context("sub-01_ses-pre_task-rest_run-01_bold.nii.gz", &schema).await;
        let mut issues = DatasetIssues::default();

        check_entity_rules(&ctx, &schema, &mut issues);

        assert!(
            issues.all().is_empty(),
            "Expected no issues, found {:?}",
            issues.all()
        );
    }

    #[tokio::test]
    async fn test_invalid_entity_order() {
        let schema = BidsSchema::bundled().unwrap();
        // session before subject
        let ctx = build_context("ses-pre_sub-01_task-rest_run-01_bold.nii.gz", &schema).await;
        let mut issues = DatasetIssues::default();

        check_entity_rules(&ctx, &schema, &mut issues);

        let errors = issues.all();
        assert!(!errors.is_empty());
        assert!(errors.iter().any(|i| i.code == "ENTITY_ORDER_INCORRECT"));
    }

    #[tokio::test]
    async fn test_invalid_index_format() {
        let schema = BidsSchema::bundled().unwrap();
        // run is an index, 'ab' is invalid
        let ctx = build_context("sub-01_run-ab_bold.nii.gz", &schema).await;
        let mut issues = DatasetIssues::default();

        check_entity_rules(&ctx, &schema, &mut issues);

        let errors = issues.all();
        assert!(!errors.is_empty());
        assert!(errors.iter().any(|i| i.code == "INVALID_ENTITY_VALUE"));
    }
}
