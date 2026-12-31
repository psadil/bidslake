use super::super::common::{dataset_with, tempdir, validate_dataset};
use bids_validator_rs::config::ValidatorConfig;
use bids_validator_rs::issues::DatasetIssues;
use bids_validator_rs::schema::BidsSchema;
use rstest::rstest;
use std::fs;

// `test_entity_parsing_in_context` lived here, calling `bids_validator_rs::entities` — a bare
// re-export of `bids_core::entities` — on `sub-01_ses-pre_task-rest_run-02_bold.nii.gz`. The
// same filename is case `multiple_entities` of
// `bids_core::entities::tests::read_entities_splits_a_bids_filename`, which asserts the whole
// (suffix, extension, entities) triple at once and so also pins that nothing *extra* parsed.

#[tokio::test]
async fn test_invalid_entity_order() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    )
    .unwrap();

    let func_dir = tmp.join("sub-01").join("func");
    fs::create_dir_all(&func_dir).unwrap();
    // Valid order: sub, ses, task, run.
    // Invalid order: sub, task, ses, run.
    fs::write(
        func_dir.join("sub-01_task-rest_ses-01_run-01_bold.nii.gz"),
        "mock",
    )
    .unwrap();

    let issues = validate_dataset(&tmp).await;

    let bad_order = issues
        .issues
        .iter()
        .any(|i| i.code == "ENTITY_ORDER_INCORRECT" && i.message.contains("appears out of order"));
    assert!(
        bad_order,
        "Expected ENTITY_ORDER_INCORRECT. Issues: {:#?}",
        issues
    );
}

#[tokio::test]
async fn test_invalid_entity_value() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    )
    .unwrap();

    let func_dir = tmp.join("sub-01").join("func");
    fs::create_dir_all(&func_dir).unwrap();
    // 'run' expects index format, which is digits only. We give it '01a'.
    fs::write(
        func_dir.join("sub-01_task-rest_run-01a_bold.nii.gz"),
        "mock",
    )
    .unwrap();

    let issues = validate_dataset(&tmp).await;

    let invalid_val = issues
        .issues
        .iter()
        .any(|i| i.code == "INVALID_ENTITY_VALUE" && i.message.contains("invalid value '01a'"));
    assert!(
        invalid_val,
        "Expected INVALID_ENTITY_VALUE. Issues: {:#?}",
        issues
    );
}

/// The files whose name has a part that is not an entity with a label, and what is wrong with it.
fn without_a_label(issues: &DatasetIssues) -> Vec<(&str, &str)> {
    issues
        .issues
        .iter()
        .filter(|i| i.code == "ENTITY_WITH_NO_LABEL")
        .map(|i| (i.location.as_str(), i.sub_message.as_deref().unwrap_or("")))
        .collect()
}

/// BIDS makes a filename of entities, which are key-value pairs, and a suffix. The parser stores a
/// placeholder for a label that is missing and drops a part that is not an entity, so all of these
/// used to pass.
#[rstest]
#[case::required_label("sub-01/func/sub-01_task-_bold.nii.gz", "'task-' has no label")]
#[case::optional_label("sub-01/func/sub-01_task-rest_acq-_bold.nii.gz", "'acq-' has no label")]
#[case::index("sub-01/func/sub-01_task-rest_run-_bold.nii.gz", "'run-' has no index")]
#[case::entity_without_a_hyphen("sub-01/anat/sub-01_acq_T1w.nii.gz", "'acq' has no label")]
#[case::not_an_entity(
    "sub-01/func/sub-01_task-rest_foo_bold.nii.gz",
    "'foo' is not an entity"
)]
#[case::label_without_an_entity(
    "sub-01/func/sub-01_task-rest_-1_bold.nii.gz",
    "'-1' is not an entity"
)]
#[case::nothing_between_underscores(
    "sub-01/func/sub-01_task-rest__bold.nii.gz",
    "there is an extra underscore"
)]
// One error for the file, whatever the number of parts.
#[case::several(
    "sub-01/func/sub-01_task-_run-_foo_bold.nii.gz",
    "'task-' has no label, 'run-' has no index, 'foo' is not an entity"
)]
#[case::metadata("sub-01/func/sub-01_task-_bold.json", "'task-' has no label")]
#[case::no_entity_at_all("foo_bold.json", "'foo' is not an entity")]
#[tokio::test]
async fn a_part_of_a_name_that_is_not_an_entity_with_a_label_is_reported(
    #[case] path: &str,
    #[case] expected: &str,
) {
    let tmp = dataset_with("raw", &[path]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(
        without_a_label(&issues),
        [(format!("/{path}").as_str(), expected)]
    );
}

/// Names whose entities all have a label, and names that BIDS does not make of entities.
#[rstest]
// What the parser stores for a label that is missing, but a valid label too.
#[case::label_like_the_placeholder("sub-01/func/sub-01_task-NOENTITY_bold.nii.gz")]
#[case::suffix_alone("bold.json")]
// Any name will do in `phenotype/`, even one that ends in a suffix.
#[case::any_name("phenotype/my_beh.tsv")]
// `NOT_INCLUDED` says all there is to say about this one.
#[case::unknown_suffix("my_notes.txt")]
#[tokio::test]
async fn a_name_without_such_a_part_is_not_reported(#[case] path: &str) {
    let tmp = dataset_with("raw", &[path]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(without_a_label(&issues), []);
}

/// In a derivative dataset, `description` is also the suffix of `atlas-<label>_description.json`.
/// The rule for that file then matches `dataset_description.json` too.
#[tokio::test]
async fn the_description_of_a_derivative_dataset_is_not_reported() {
    let tmp = dataset_with("derivative", &[]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(without_a_label(&issues), []);
}

/// HCP's `nodif_brain_mask.nii.gz` has the suffix of a BIDS mask, so a file rule matches it. The
/// `hcp` adapter knows the file, and HCP puts no entities in its names.
#[rstest]
#[case::with_the_adapter(&["hcp"], 0)]
#[case::without_it(&[], 1)]
#[tokio::test]
async fn a_name_that_an_adapter_recognizes_is_not_reported(
    #[case] adapters: &[&str],
    #[case] expected: usize,
) {
    let tmp = dataset_with(
        "derivative",
        &["100307/T1w/Diffusion/nodif_brain_mask.nii.gz"],
    );
    let config = ValidatorConfig {
        adapters: adapters.iter().map(|name| name.to_string()).collect(),
        ..Default::default()
    };
    let schema = BidsSchema::bundled().unwrap();

    let issues = bids_validator_rs::validator::validate(&tmp, &schema, Some(&config))
        .await
        .unwrap();

    assert_eq!(without_a_label(&issues).len(), expected);
}
