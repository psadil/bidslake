//! Which definition of a metadata field a file uses, for the fields BIDS defines more than once.
//!
//! BIDS calls these definitions the *senses* of a field. `DigitizedHeadPoints` says whether an
//! MEG recording contains head points, and in a `coordsystem.json` it names the file that holds
//! them. Each sense has an entry of its own in `objects.metadata`, and so a column of its own in
//! `sidecars`. The first is keyed by the field's name, and a further one by that name plus a
//! context: `DigitizedHeadPoints__coordsystem`.
//!
//! A file spells them all the same, `DigitizedHeadPoints`. What tells them apart is the schema
//! rule that covers the file, because a rule lists the key of the sense it means:
//! `DigitizedHeadPoints` where the suffix is `meg`, `DigitizedHeadPoints__coordsystem` where it is
//! `coordsystem`. [`Senses`] is those rules, ready to ask about a file.

use super::description::field_rules;
use bids_core::filetree::BidsFile;
use bids_schema::context::{FileContext, SchemaIndex};
use bids_schema::expression::{EvalContext, do_selectors_select, identifiers};
use bids_schema::term_map::FileFacts;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The names a selector can use to say which *kind* of file a rule covers.
///
/// Only those selectors decide a sense. The others say when BIDS wants the field, not what it
/// means: `MRIAnatomicalLandmarks` asks for an anatomical image's landmarks, in voxels, only in a
/// dataset that also has MEG data, but they are in voxels in any dataset. `extension` is missing
/// because the rules give the image's, and a sidecar whose image the dataset does not ship is
/// indexed under its own, `.json`.
const FILE_KIND: [&str; 5] = ["datatype", "entities", "modality", "path", "suffix"];

/// The rules that say which files use a further sense of a field.
#[derive(Clone, Debug)]
pub struct Senses {
    index: SchemaIndex,
    /// By the name files give the field, the further senses that a rule lists.
    by_field: BTreeMap<String, Vec<Sense>>,
}

/// A further sense of a field, as one rule lists it.
#[derive(Clone, Debug)]
struct Sense {
    /// Its key in `objects.metadata`, which is also the name of its column.
    key: String,
    /// The rule's [`FILE_KIND`] selectors.
    selectors: Vec<String>,
}

impl Senses {
    /// Read the senses out of a raw BIDS schema. Any section's rules count, because the files
    /// that `sidecars` describes are covered by more than one: `rules.sidecars` has the images
    /// and recordings, `rules.json` the coordinate systems.
    pub fn load(schema: &Value) -> Self {
        let mut by_field: BTreeMap<String, Vec<Sense>> = BTreeMap::new();
        for rule in field_rules(&schema["rules"]) {
            let selectors = file_kind_selectors(rule);
            // A rule with none of these does not say which files use the sense it lists.
            if selectors.is_empty() {
                continue;
            }
            for key in rule["fields"].as_object().into_iter().flat_map(Map::keys) {
                if let Some(field) = further_sense_of(&schema["objects"]["metadata"], key) {
                    by_field.entry(field.to_string()).or_default().push(Sense {
                        key: key.clone(),
                        selectors: selectors.clone(),
                    });
                }
            }
        }
        Self {
            index: SchemaIndex::new(schema),
            by_field,
        }
    }

    /// Rename each field in `metadata`, the merged sidecar of the file at `file_path`, to the key
    /// of the sense that file uses it in. `projected` is what a term map said of the file, for one
    /// that it named. The name of any other says it.
    ///
    /// A field keeps its name unless a rule that covers the file lists a further sense of it. A
    /// file may be covered by a rule for the plain field as well, as a `phase1` image is for
    /// `EchoTime`. The further sense wins, being the more specific of the two.
    pub fn rekey(
        &self,
        file_path: &str,
        projected: Option<&FileFacts>,
        metadata: &mut Map<String, Value>,
    ) {
        // Most files have none of these fields or one of them, and parsing the path is most of the
        // work, so it waits until there is something to look up.
        let present: Vec<_> = self
            .by_field
            .iter()
            .filter(|(field, _)| metadata.contains_key(*field))
            .collect();
        if present.is_empty() {
            return;
        }
        let facts = match projected {
            Some(facts) => FileContext::projected(file_path, facts, &self.index),
            None => {
                let file = BidsFile {
                    name: file_path
                        .rsplit('/')
                        .next()
                        .unwrap_or(file_path)
                        .to_string(),
                    // A selector's path is relative to the dataset root, with a leading slash.
                    path: format!("/{file_path}"),
                    absolute_path: PathBuf::new(),
                };
                FileContext::derive(&file, &self.index)
            }
        }
        .to_selector_value();
        let null = Value::Null;
        let context = EvalContext::file_only(&facts, &null);
        for (field, senses) in present {
            let used = senses
                .iter()
                .find(|sense| do_selectors_select(Some(&sense.selectors), &context));
            if let Some(sense) = used
                && let Some(value) = metadata.remove(field)
            {
                metadata.insert(sense.key.clone(), value);
            }
        }
    }
}

/// The selectors of `rule` that say which kind of file it covers (see [`FILE_KIND`]).
fn file_kind_selectors(rule: &Map<String, Value>) -> Vec<String> {
    rule.get("selectors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|selector| {
            // One that does not parse is kept: evaluating it then turns the rule off, which
            // leaves the field under its own name.
            identifiers(selector).ok().is_none_or(|names| {
                !names.is_empty() && names.iter().all(|name| FILE_KIND.contains(&name.as_str()))
            })
        })
        .map(str::to_string)
        .collect()
}

/// The field that `key` is a further sense of, if it is one: `EchoTime` for `EchoTime__fmap`.
///
/// BIDS forms such a key as `<name>_<context>`, usually with a second underscore ("On reused
/// objects with different definitions", in the README of its schema). `AtlasName` is not one,
/// though files do spell it `Name`: BIDS lists it as a term of its own.
fn further_sense_of<'a>(metadata: &'a Value, key: &str) -> Option<&'a str> {
    let name = metadata[key]["name"].as_str()?;
    key.strip_prefix(name)?.starts_with('_').then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use serde_json::json;

    fn bundled() -> Value {
        serde_json::from_str(bids_schema::SCHEMA_JSON).unwrap()
    }

    /// What `field` is called in the row of the file at `path`.
    fn key_for(schema: &Value, path: &str, field: &str) -> String {
        let mut metadata = Map::from_iter([(field.to_string(), json!(1))]);
        Senses::load(schema).rekey(path, None, &mut metadata);
        assert_eq!(metadata.len(), 1, "one field in, one field out");
        metadata.keys().next().unwrap().clone()
    }

    /// Every field of the bundled schema (BIDS 1.11.2) that a rule lists a further sense of, on a
    /// file that uses it and on one that does not.
    #[rstest]
    #[case::phase_image("sub-01/fmap/sub-01_phase1.nii.gz", "EchoTime", "EchoTime__fmap")]
    #[case::phase_difference("sub-01/fmap/sub-01_phasediff.nii.gz", "EchoTime", "EchoTime")]
    #[case::bold("sub-01/func/sub-01_task-rest_bold.nii.gz", "EchoTime", "EchoTime")]
    #[case::nirs(
        "sub-01/nirs/sub-01_task-rest_nirs.snirf",
        "SamplingFrequency",
        "SamplingFrequency__nirs"
    )]
    #[case::eeg(
        "sub-01/eeg/sub-01_task-rest_eeg.edf",
        "SamplingFrequency",
        "SamplingFrequency"
    )]
    #[case::spectroscopy(
        "sub-01/mrs/sub-01_svs.nii.gz",
        "ScanningSequence",
        "ScanningSequence__mrs"
    )]
    #[case::anatomical(
        "sub-01/anat/sub-01_T1w.nii.gz",
        "ScanningSequence",
        "ScanningSequence"
    )]
    #[case::landmarks_in_an_image(
        "sub-01/anat/sub-01_T1w.nii.gz",
        "AnatomicalLandmarkCoordinates",
        "AnatomicalLandmarkCoordinates__mri"
    )]
    #[case::landmarks_in_space(
        "sub-01/meg/sub-01_coordsystem.json",
        "AnatomicalLandmarkCoordinates",
        "AnatomicalLandmarkCoordinates"
    )]
    #[case::head_points_file(
        "sub-01/ses-1/meg/sub-01_ses-1_coordsystem.json",
        "DigitizedHeadPoints",
        "DigitizedHeadPoints__coordsystem"
    )]
    #[case::head_points_flag(
        "sub-01/ses-1/meg/sub-01_ses-1_task-rest_meg.fif",
        "DigitizedHeadPoints",
        "DigitizedHeadPoints"
    )]
    #[case::ieeg_coordinates(
        "sub-01/ieeg/sub-01_coordsystem.json",
        "IntendedFor",
        "IntendedFor__ds_relative"
    )]
    #[case::eeg_coordinates("sub-01/eeg/sub-01_coordsystem.json", "IntendedFor", "IntendedFor")]
    // A sidecar whose image the dataset does not ship stands in for it.
    #[case::phase_image_not_shipped("sub-01/fmap/sub-01_phase1.json", "EchoTime", "EchoTime__fmap")]
    // A field with one sense, on a file whose rules list further senses of others.
    #[case::one_sense("sub-01/fmap/sub-01_phase1.nii.gz", "RepetitionTime", "RepetitionTime")]
    fn a_field_takes_the_key_of_the_sense_its_file_uses(
        #[case] path: &str,
        #[case] field: &str,
        #[case] key: &str,
    ) {
        assert_eq!(key_for(&bundled(), path, field), key);
    }

    /// Pins the further senses of the bundled schema (BIDS 1.11.2), and whether a rule lists each
    /// one, so a schema bump that changes either shows up here. The four that no rule lists define
    /// the fields of an entry in `GeneratedBy` or `SourceDatasets`. No file has those at its top
    /// level, so their columns of `sidecars` stay NULL.
    #[test]
    fn the_further_senses_of_the_bundled_schema() {
        let schema = bundled();
        let metadata = &schema["objects"]["metadata"];
        let senses = Senses::load(&schema);
        let is_listed = |key: &str| {
            let mut listed = senses.by_field.values().flatten();
            listed.any(|sense| sense.key == key)
        };

        let got: Vec<(&str, bool)> = metadata
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| further_sense_of(metadata, key).is_some())
            .map(|key| (key.as_str(), is_listed(key)))
            .collect();

        assert_eq!(
            got,
            [
                ("AnatomicalLandmarkCoordinates__mri", true),
                ("Description__GeneratedBy", false),
                ("DigitizedHeadPoints__coordsystem", true),
                ("EchoTime__fmap", true),
                ("IntendedFor__ds_relative", true),
                ("Name__GeneratedBy", false),
                ("SamplingFrequency__nirs", true),
                ("ScanningSequence__mrs", true),
                ("Version__Dataset", false),
                ("Version__GeneratedBy", false),
            ]
        );
    }

    /// Which files a rule covers comes from its selectors about the file. Those about the dataset
    /// are ignored, and a rule with no others says nothing about which files use the sense.
    #[rstest]
    #[case::about_the_file_too(
        json!([r#"suffix == "bold""#, r#"intersects(dataset.datatypes, ["meg"])"#]),
        "Field__bold"
    )]
    #[case::another_kind_of_file(
        json!([r#"suffix == "T1w""#, r#"intersects(dataset.datatypes, ["meg"])"#]),
        "Field"
    )]
    #[case::about_the_dataset_alone(json!([r#"intersects(dataset.datatypes, ["meg"])"#]), "Field")]
    #[case::unreadable(json!([r#"suffix == "bold""#, "datatype =="]), "Field")]
    #[case::none(json!([]), "Field")]
    fn only_a_rule_about_the_file_picks_a_sense(#[case] selectors: Value, #[case] key: &str) {
        let schema = json!({
            "objects": {"metadata": {
                "Field": {"name": "Field"},
                "Field__bold": {"name": "Field"},
            }},
            "rules": {"sidecars": {"func": {"Rule": {
                "selectors": selectors,
                "fields": {"Field__bold": "recommended"},
            }}}},
        });
        assert_eq!(
            key_for(&schema, "sub-01/func/sub-01_task-rest_bold.nii.gz", "Field"),
            key
        );
    }
}
