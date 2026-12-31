//! Whether a file is in the directory of the subject and session in its name.
//!
//! `rules.directories` in the schema says which entities have directories and how these nest:
//! `sub-<label>/ses-<label>/`, and in a derivative dataset also `tpl-<label>/cohort-<label>/`.

use std::collections::HashMap;

use bids_core::entities::read_entities;
use bids_core::inheritance::AssociationIndex;
use bids_schema::associations::{
    can_be_inherited, can_be_target, free_entities, resolve_associations,
};
use bids_schema::context::FileContext;
use bids_schema::term_map::{TermMap, any_recognizes_under};

use crate::context::{BidsContext, DatasetContext};
use crate::filetree::{BidsFile, FileTree};
use crate::issues::{DatasetIssues, Severity};
use crate::rules::directories::matches_rule;
use crate::schema::BidsSchema;

/// Report a file whose name and directory disagree about its subject or session.
///
/// Only for the files that BIDS names, so [`check_file_rules`] has to run first.
///
/// [`check_file_rules`]: crate::rules::files::check_file_rules
pub fn check_location(
    context: &BidsContext,
    dataset: &DatasetContext,
    schema: &BidsSchema,
    term_maps: &[TermMap],
    issues: &mut DatasetIssues,
) {
    if context.filename_rules.is_empty() {
        return;
    }
    let Some(detail) = misplaced(context, dataset, schema) else {
        return;
    };
    // A file rule can match by the suffix alone, so it also matches FEAT's `mask.nii.gz`.
    if any_recognizes_under(term_maps, &context.path) {
        return;
    }
    issues.add_issue(
        "INVALID_LOCATION",
        "The file's name does not match the directory it is in.",
        Severity::Error,
        &context.path,
        None,
        Some(&detail),
    );
}

/// What is wrong with the place of a file, if anything.
fn misplaced(
    context: &BidsContext,
    dataset: &DatasetContext,
    schema: &BidsSchema,
) -> Option<String> {
    let rules = schema.directory_rules.get(&dataset.dataset_type)?;
    let labels = labels(context, schema);

    // The directories that the name asks for, one inside the other.
    let mut expected = String::from("/");
    let mut rule = rules.get("root")?;
    while let Some((child, location)) = rule
        .children(rules)
        .filter_map(|child| {
            let entity = child.entity.as_deref()?;
            let name = schema.entity_key_to_name.get(entity)?;
            let label = labels.get(entity)?;
            Some((child, format!("{expected}{name}-{label}/")))
        })
        // The file rules let a name have both `sub` and `tpl`. Either directory will do then.
        .min_by_key(|(_, location)| !context.path.starts_with(location.as_str()))
    {
        expected = location;
        rule = child;
    }
    if !context.path.starts_with(&expected) {
        return Some(format!("Expected location: {expected}"));
    }

    // The next directory can be one of an entity too, which the name then leaves out.
    let (directory, _) = context.path[expected.len()..].split_once('/')?;
    let entity = rule
        .children(rules)
        .filter(|child| matches_rule(directory, child, schema))
        .find_map(|child| child.entity.as_deref())?;
    let name = schema.entity_key_to_name.get(entity)?;
    let location = format!("{expected}{directory}/");

    // A file in the directory of a subject always needs the `sub`. In that of a session, a metadata
    // file can do without the `ses`, unless its name then fits data of another session too (rule 3
    // of the Inheritance Principle). A `sessions.tsv` cannot: it is about all the sessions, so its
    // file rule has no `ses` to leave out.
    let may_leave_out = expected != "/"
        && can_be_inherited(schema.associations(), &context.extension)
        && in_file_rules(context, schema, &format!("entities.{entity}"));
    if !may_leave_out {
        return Some(format!(
            "The file is in {location}, but its name has no {name}-<label>"
        ));
    }
    let elsewhere = dataset
        .tree
        .subtree(&expected)?
        .walk_files()
        .filter(|file| !file.path.starts_with(&location));
    let other = find_data(context, elsewhere, schema)?;
    Some(format!(
        "Without {name}-<label>, the name also fits {}, which is not in {location}",
        other.path
    ))
}

/// The labels in the name of a file, by the key of their entity.
///
/// There are none if the file rules say nothing about entities. `phenotype/sub-01_measure.tsv` is
/// allowed because any name is, and not because it is about a subject.
fn labels<'c>(context: &'c BidsContext, schema: &BidsSchema) -> HashMap<&'c str, &'c str> {
    if !in_file_rules(context, schema, "entities") {
        return HashMap::new();
    }
    context
        .entities
        .iter()
        .filter(|(_, label)| *label != "NOENTITY")
        .map(|(entity, label)| (entity.as_str(), label.as_str()))
        .collect()
}

/// Whether one of the file rules that matched has `field`, such as `entities.session`.
fn in_file_rules(context: &BidsContext, schema: &BidsSchema, field: &str) -> bool {
    context
        .filename_rules
        .iter()
        .any(|rule| !schema.resolve_path(&format!("{rule}.{field}")).is_null())
}

/// The first of `files` that the name of a metadata file fits, so that it would apply to that file
/// from a directory that they are both in.
///
/// A name fits a data file that has the same suffix and all of its entities (rules 2.b and 2.c of
/// the Inheritance Principle). An `events.tsv` has another suffix than the data that it is about,
/// so for such files the schema's associations decide.
fn find_data<'t>(
    metadata: &BidsContext,
    mut files: impl Iterator<Item = &'t BidsFile>,
    schema: &BidsSchema,
) -> Option<&'t BidsFile> {
    let associations = schema.associations();
    // The entities that metadata may have and its data not, such as the `space` of electrodes.
    let free: Vec<&str> = associations
        .as_object()?
        .keys()
        .flat_map(|name| free_entities(associations, name))
        .collect();
    let (_, name) = metadata.path.rsplit_once('/')?;
    let is_target = can_be_target(associations, name);
    // From the root, a metadata file applies to everything that its name fits.
    let at_the_root = FileTree::from_paths("", [name]);
    let index = AssociationIndex::new(&at_the_root);

    files.find(|data| {
        let parts = read_entities(&data.name);
        if parts.extension == ".json" {
            return false; // metadata itself
        }
        let lacks: Vec<&str> = metadata
            .raw_entities
            .iter()
            .filter(|(entity, label)| parts.entities.get(*entity) != Some(label))
            .map(|(entity, _)| entity.as_str())
            .collect();
        if lacks.is_empty() && parts.suffix == metadata.suffix {
            return true;
        }
        // An association would not accept these either, but it takes much longer to ask.
        if !is_target || !lacks.iter().all(|entity| free.contains(entity)) {
            return false;
        }
        let selectors = FileContext::derive(data, &schema.index).to_selector_value();
        !resolve_associations(associations, data, &index, &selectors).is_empty()
    })
}
