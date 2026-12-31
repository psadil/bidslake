//! `INVALID_LOCATION`: a file is in the directory of the subject and session in its name.

use super::super::common::{dataset_with, validate_dataset, validate_dataset_with};
use bids_validator_rs::config::ValidatorConfig;
use bids_validator_rs::issues::DatasetIssues;
use bids_validator_rs::schema::BidsSchema;
use rstest::rstest;

/// The files reported for their location, and what is wrong with it.
fn misplaced(issues: &DatasetIssues) -> Vec<(&str, &str)> {
    issues
        .issues
        .iter()
        .filter(|i| i.code == "INVALID_LOCATION")
        .map(|i| (i.location.as_str(), i.sub_message.as_deref().unwrap_or("")))
        .collect()
}

/// The name says which directory the file belongs in, so that is what the message has to say. It
/// is the same as the reference validator's.
#[rstest]
#[case::subject("raw", "sub-01/func/sub-02_task-rest_bold.nii.gz", "/sub-02/")]
#[case::sidecar("raw", "sub-01/func/sub-02_task-rest_bold.json", "/sub-02/")]
#[case::session(
    "raw",
    "sub-01/ses-1/func/sub-01_ses-2_task-rest_bold.nii.gz",
    "/sub-01/ses-2/"
)]
#[case::subject_and_session(
    "raw",
    "sub-01/ses-1/func/sub-02_ses-2_task-rest_bold.nii.gz",
    "/sub-02/ses-2/"
)]
#[case::session_without_a_directory(
    "raw",
    "sub-01/func/sub-01_ses-1_task-rest_bold.nii.gz",
    "/sub-01/ses-1/"
)]
// Metadata can be above the data that it is about, but not above the directory in its own name
// (corollary 1 of the Inheritance Principle).
#[case::above_the_subject("raw", "sub-01_task-rest_bold.json", "/sub-01/")]
#[case::above_the_session("raw", "sub-01/sub-01_ses-1_task-rest_bold.json", "/sub-01/ses-1/")]
#[case::template("derivative", "tpl-A/anat/tpl-B_T1w.nii.gz", "/tpl-B/")]
#[case::cohort(
    "derivative",
    "tpl-A/anat/tpl-A_cohort-1_T1w.nii.gz",
    "/tpl-A/cohort-1/"
)]
#[tokio::test]
async fn a_file_outside_the_directory_in_its_name_is_reported(
    #[case] dataset_type: &str,
    #[case] path: &str,
    #[case] expected: &str,
) {
    let tmp = dataset_with(dataset_type, &[path]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(
        misplaced(&issues),
        [(
            format!("/{path}").as_str(),
            format!("Expected location: {expected}").as_str()
        )]
    );
}

/// A recording that is a directory counts as one file, which is reported and not what is in it.
#[tokio::test]
async fn a_recording_that_is_a_directory_is_reported_once() {
    let tmp = dataset_with(
        "raw",
        &["sub-01/meg/sub-02_task-rest_meg.ds/sub-02_task-rest_meg.res4"],
    );

    let issues = validate_dataset(&tmp).await;

    assert_eq!(
        misplaced(&issues),
        [(
            "/sub-01/meg/sub-02_task-rest_meg.ds/",
            "Expected location: /sub-02/"
        )]
    );
}

/// A name that leaves out an entity of its directory. Everything in the directory of a subject needs
/// the `sub`. In that of a session, only metadata can do without the `ses`, and it has to be
/// metadata whose name could have had one.
#[rstest]
#[case::metadata_above_the_data("raw", "sub-01/task-rest_bold.json", "/sub-01/", "sub")]
#[case::metadata_in_a_session("raw", "sub-01/ses-1/func/task-rest_bold.json", "/sub-01/", "sub")]
// The file rules for derivatives do not require `sub`, so nothing else reports this one.
#[case::metadata_in_a_derivative(
    "derivative",
    "sub-01/func/task-rest_desc-preproc_bold.json",
    "/sub-01/",
    "sub"
)]
#[case::file_about_the_dataset("raw", "sub-01/README", "/sub-01/", "sub")]
#[case::entity_without_a_label("raw", "sub-01/func/sub-_task-rest_bold.nii.gz", "/sub-01/", "sub")]
#[case::template("derivative", "tpl-A/anat/T1w.json", "/tpl-A/", "tpl")]
#[case::data_in_a_session(
    "raw",
    "sub-01/ses-1/func/sub-01_task-rest_bold.nii.gz",
    "/sub-01/ses-1/",
    "ses"
)]
#[case::data_in_a_cohort(
    "derivative",
    "tpl-A/cohort-1/anat/tpl-A_T1w.nii.gz",
    "/tpl-A/cohort-1/",
    "cohort"
)]
// The table of all sessions of a subject, in the directory of one.
#[case::sessions_table("raw", "sub-01/ses-1/sub-01_sessions.tsv", "/sub-01/ses-1/", "ses")]
#[tokio::test]
async fn a_name_without_the_entity_of_its_directory_is_reported(
    #[case] dataset_type: &str,
    #[case] path: &str,
    #[case] directory: &str,
    #[case] entity: &str,
) {
    let tmp = dataset_with(dataset_type, &[path]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(
        misplaced(&issues),
        [(
            format!("/{path}").as_str(),
            format!("The file is in {directory}, but its name has no {entity}-<label>").as_str()
        )]
    );
}

/// Names that agree with their directories, including those with an entity that has none here.
#[rstest]
#[case::data("raw", "sub-01/func/sub-01_task-rest_bold.nii.gz")]
#[case::data_in_a_session("raw", "sub-01/ses-1/func/sub-01_ses-1_task-rest_bold.nii.gz")]
#[case::metadata_for_every_subject("raw", "task-rest_bold.json")]
#[case::metadata_for_every_session("raw", "sub-01/sub-01_task-rest_bold.json")]
#[case::sessions_table("raw", "sub-01/sub-01_sessions.tsv")]
// Any name will do in `phenotype/`, so this `sub` does not have to mean a subject.
#[case::name_without_entities("raw", "phenotype/sub-01_measure.tsv")]
#[case::data_in_a_cohort("derivative", "tpl-A/cohort-1/anat/tpl-A_cohort-1_T1w.nii.gz")]
// This is a cohort of the template that the image is aligned to. Only a template's directory has
// cohorts in it.
#[case::cohort_of_a_space(
    "derivative",
    "sub-01/anat/sub-01_space-MNIPediatricAsym_cohort-1_T1w.nii.gz"
)]
// The file rules for atlases allow both, and only one of them can be the directory.
#[case::subject_and_template_in_the_first("derivative", "sub-01/anat/sub-01_tpl-A_T1w.nii.gz")]
#[case::subject_and_template_in_the_second("derivative", "tpl-A/anat/sub-01_tpl-A_T1w.nii.gz")]
#[tokio::test]
async fn a_file_in_the_directory_in_its_name_is_not_reported(
    #[case] dataset_type: &str,
    #[case] path: &str,
) {
    let tmp = dataset_with(dataset_type, &[path]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(misplaced(&issues), []);
}

/// Without a `ses`, the name says that the metadata is about every session, and the directory says
/// that it is about one. BIDS forbids that where the name fits data that the directory keeps it
/// from (rule 3 of the Inheritance Principle).
#[rstest]
#[case::sidecar(
    "sub-01/ses-1/func/sub-01_task-rest_bold.json",
    "sub-01/ses-2/func/sub-01_ses-2_task-rest_bold.nii.gz"
)]
#[case::sidecar_of_a_table(
    "sub-01/ses-1/func/sub-01_task-rest_events.json",
    "sub-01/ses-2/func/sub-01_ses-2_task-rest_events.tsv"
)]
#[case::gradients(
    "sub-01/ses-1/dwi/sub-01_dwi.bval",
    "sub-01/ses-2/dwi/sub-01_ses-2_dwi.nii.gz"
)]
// These go with data of another suffix, which only the schema's associations say.
#[case::table(
    "sub-01/ses-1/func/sub-01_task-rest_events.tsv",
    "sub-01/ses-2/func/sub-01_ses-2_task-rest_bold.nii.gz"
)]
#[case::coordinate_system(
    "sub-01/ses-1/eeg/sub-01_coordsystem.json",
    "sub-01/ses-2/eeg/sub-01_ses-2_task-rest_eeg.edf"
)]
// The recording has no `space`, and the association says that it need not.
#[case::table_with_an_entity_of_its_own(
    "sub-01/ses-1/eeg/sub-01_space-CapTrak_electrodes.tsv",
    "sub-01/ses-2/eeg/sub-01_ses-2_task-rest_eeg.edf"
)]
#[case::data_outside_of_any_session(
    "sub-01/ses-1/func/sub-01_task-rest_bold.json",
    "sub-01/func/sub-01_task-rest_bold.nii.gz"
)]
#[tokio::test]
async fn metadata_without_ses_is_reported_if_its_name_fits_data_of_another_session(
    #[case] metadata: &str,
    #[case] data: &str,
) {
    let tmp = dataset_with("raw", &[metadata, data]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(
        misplaced(&issues),
        [(
            format!("/{metadata}").as_str(),
            format!(
                "Without ses-<label>, the name also fits /{data}, which is not in /sub-01/ses-1/"
            )
            .as_str()
        )]
    );
}

/// The other side of the rule: the metadata can only be about data of its session. The reference
/// validator reports these too, see `docs/warning-parity.md`.
#[rstest]
#[case::one_session("sub-01/ses-1/func/sub-01_ses-1_task-rest_bold.nii.gz")]
#[case::other_task("sub-01/ses-2/func/sub-01_ses-2_task-nback_bold.nii.gz")]
#[case::other_suffix("sub-01/ses-2/func/sub-01_ses-2_task-rest_sbref.nii.gz")]
#[case::other_subject("sub-02/ses-2/func/sub-02_ses-2_task-rest_bold.nii.gz")]
#[case::metadata_of_another_session("sub-01/ses-2/func/sub-01_ses-2_task-rest_bold.json")]
#[tokio::test]
async fn metadata_without_ses_is_not_reported_if_its_name_fits_no_other_data(#[case] other: &str) {
    let tmp = dataset_with(
        "raw",
        &["sub-01/ses-1/func/sub-01_task-rest_bold.json", other],
    );

    let issues = validate_dataset(&tmp).await;

    assert_eq!(misplaced(&issues), []);
}

/// FEAT's `mask.nii.gz` has the suffix of a BIDS mask, so a file rule matches it. The `feat`
/// adapter knows the file, and FEAT does not put a `sub` in its name.
#[rstest]
#[case::with_the_adapter(&["feat"], 0)]
#[case::without_it(&[], 1)]
#[tokio::test]
async fn a_file_that_an_adapter_recognizes_is_not_reported(
    #[case] adapters: &[&str],
    #[case] expected: usize,
) {
    let tmp = dataset_with(
        "derivative",
        &["sub-01/func/sub-01_task-rest_bold.feat/mask.nii.gz"],
    );
    let config = ValidatorConfig {
        adapters: adapters.iter().map(|name| name.to_string()).collect(),
        ..Default::default()
    };
    let schema = BidsSchema::bundled().unwrap();

    let issues = bids_validator_rs::validator::validate(&tmp, &schema, Some(&config))
        .await
        .unwrap();

    assert_eq!(misplaced(&issues).len(), expected);
}

/// Which entities have directories is for the schema to say. Here it is `task` instead of `ses`.
#[tokio::test]
async fn the_schema_says_which_entities_have_directories() {
    let mut raw = BidsSchema::bundled().unwrap().raw;
    raw["rules"]["directories"]["raw"]["session"]["entity"] = "task".into();
    let schema = BidsSchema::from_json_str(&raw.to_string()).unwrap();
    let path = "sub-01/func/sub-01_ses-1_task-rest_bold.nii.gz";
    let tmp = dataset_with("raw", &[path]);

    let issues = validate_dataset_with(&tmp, &schema).await;

    assert_eq!(
        misplaced(&issues),
        [(
            format!("/{path}").as_str(),
            "Expected location: /sub-01/task-rest/"
        )]
    );
}
