use super::super::common::{dataset_with, tempdir, validate_dataset, validate_dataset_with};
use bids_validator_rs::issues::DatasetIssues;
use bids_validator_rs::schema::BidsSchema;
use rstest::rstest;
use std::fs;

#[tokio::test]
async fn test_unrecognized_file() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    )
    .unwrap();

    // Create an unrecognized file at the root
    fs::write(tmp.join("unknown_file.txt"), "some content").unwrap();

    let issues = validate_dataset(&tmp).await;

    // It should have NOT_INCLUDED
    let not_included = issues
        .issues
        .iter()
        .any(|i| i.code == "NOT_INCLUDED" && i.location == "/unknown_file.txt");
    assert!(
        not_included,
        "Expected NOT_INCLUDED error for unknown file. Issues: {:#?}",
        issues
    );
}

#[tokio::test]
async fn test_missing_required_entity() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    )
    .unwrap();

    let func_dir = tmp.join("sub-01").join("func");
    fs::create_dir_all(&func_dir).unwrap();
    // Raw bold data file (not a sidecar) is missing 'task' entity
    fs::write(func_dir.join("sub-01_bold.nii.gz"), [0u8; 10]).unwrap();

    let issues = validate_dataset(&tmp).await;

    // There should be a missing entity error for the data file
    let missing_task = issues.issues.iter().any(|i| {
        i.message
            .contains("Required entity 'task' (task) is missing")
            && i.location == "/sub-01/func/sub-01_bold.nii.gz"
    });
    assert!(
        missing_task,
        "Expected missing task entity error for raw bold data file. Issues: {:#?}",
        issues
    );
}

/// The entities that the file at `path` is reported for leaving out.
fn missing_entities<'i>(issues: &'i DatasetIssues, path: &str) -> Vec<&'i str> {
    let location = format!("/{path}");
    issues
        .issues
        .iter()
        .filter(|i| i.location == location && i.message.starts_with("Required entity"))
        .filter_map(|i| i.sub_code.as_deref())
        .collect()
}

/// Without `sub`, the name of a metadata file says that it applies to every subject. In the
/// directory of one subject it cannot, and BIDS forbids it there (corollary 1 of the Inheritance
/// Principle). It used to pass, because the check went by the file's type and never by its place
/// (psadil/bidslake#71).
///
/// `bold.json` leaves out `task` too. That is fine, as it can be about all tasks of the subject.
#[rstest]
#[case::beside_the_data("sub-01/func/task-rest_bold.json")]
#[case::above_the_data("sub-01/task-rest_bold.json")]
#[case::in_a_session("sub-01/ses-1/func/task-rest_bold.json")]
#[case::without_any_entity("sub-01/func/bold.json")]
#[case::table("sub-01/func/task-rest_events.tsv")]
#[case::gradients("sub-01/dwi/dwi.bval")]
#[case::common_table("sub-01/scans.tsv")]
#[tokio::test]
async fn a_metadata_file_in_the_directory_of_a_subject_must_name_it(#[case] path: &str) {
    let tmp = dataset_with("raw", &[path]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(missing_entities(&issues, path), ["subject"]);
}

/// It is the name of the directory that counts, so a template's works like a subject's.
#[tokio::test]
async fn a_metadata_file_in_the_directory_of_a_template_must_name_it() {
    let path = "tpl-MNI/cohort-1_dseg.json";
    let tmp = dataset_with("derivative", &[path]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(missing_entities(&issues, path), ["template"]);
}

/// A metadata file may leave out the entities in which the data files below it differ, at any
/// level. The reference validator allows this at the root only, so it rejects the last two. The
/// last one is an example from BIDS itself, of samples that share their metadata.
#[rstest]
#[case::subject_at_the_root("task-rest_bold.json")]
#[case::every_entity_at_the_root("bold.json")]
#[case::table_at_the_root("task-rest_events.tsv")]
#[case::gradients_at_the_root("dwi.bval")]
#[case::task_above_the_data("sub-01/sub-01_bold.json")]
#[case::sample_beside_the_data("sub-01/micr/sub-01_SEM.json")]
#[tokio::test]
async fn a_metadata_file_may_leave_out_what_its_data_files_differ_in(#[case] path: &str) {
    let tmp = dataset_with("raw", &[path]);

    let issues = validate_dataset(&tmp).await;

    assert!(
        missing_entities(&issues, path).is_empty(),
        "issues: {:#?}",
        issues.issues
    );
}

/// BIDS requires `task-<label>`, and `task-` is not that. It used to count as one.
#[rstest]
#[case::task("sub-01/func/sub-01_task-_bold.nii.gz", &["task"])]
#[case::subject("sub-01/func/sub-_task-rest_bold.nii.gz", &["subject"])]
// What the parser stores for a label that is missing, but a valid label too.
#[case::label_like_the_placeholder("sub-01/func/sub-01_task-NOENTITY_bold.nii.gz", &[])]
// This can be about all tasks of the subject, as it is without `task-`.
#[case::metadata("sub-01/func/sub-01_task-_bold.json", &[])]
// And this about all subjects. The name of the file is not the directory of one.
#[case::metadata_at_the_root("sub-_task-rest_bold.json", &[])]
#[tokio::test]
async fn a_required_entity_without_a_label_is_missing(
    #[case] path: &str,
    #[case] expected: &[&str],
) {
    let tmp = dataset_with("raw", &[path]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(missing_entities(&issues, path), expected);
}

/// The root makes no difference to a data file, which is about one subject wherever it is.
#[tokio::test]
async fn a_data_file_at_the_root_must_name_its_subject() {
    let path = "task-rest_bold.nii.gz";
    let tmp = dataset_with("raw", &[path]);

    let issues = validate_dataset(&tmp).await;

    assert_eq!(missing_entities(&issues, path), ["subject"]);
}

/// The rules for `participants`, `samples`, `scans`, `sessions` and `phenotype` files are in
/// `rules.files.common.tables`. The check looked in `common.table`, found nothing there, and took
/// any name for such a file.
#[tokio::test]
async fn a_participants_file_of_another_type_is_reported() {
    let tmp = dataset_with("raw", &["participants.csv"]);

    let issues = validate_dataset(&tmp).await;

    let reported: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "EXTENSION_MISMATCH")
        .map(|i| i.location.as_str())
        .collect();
    assert_eq!(reported, ["/participants.csv"]);
}

/// The schema says which types of file can be inherited, so a later one can take a type away or
/// add one. Each case changes `inherit` for one extension and looks at a file at the root.
#[rstest]
#[case::type_taken_away(".tsv", false, "task-rest_events.tsv", &["subject"])]
#[case::type_added(".tsv.gz", true, "task-rest_physio.tsv.gz", &[])]
#[tokio::test]
async fn the_schema_says_which_types_of_file_can_be_inherited(
    #[case] extension: &str,
    #[case] inherit: bool,
    #[case] path: &str,
    #[case] expected: &[&str],
) {
    let mut raw = BidsSchema::bundled().unwrap().raw;
    let associations = raw["meta"]["associations"].as_object_mut().unwrap();
    for association in associations.values_mut() {
        if association["target"]["extension"] == extension {
            association["inherit"] = inherit.into();
        }
    }
    let schema = BidsSchema::from_json_str(&raw.to_string()).unwrap();
    let tmp = dataset_with("raw", &[path]);

    let issues = validate_dataset_with(&tmp, &schema).await;

    assert_eq!(missing_entities(&issues, path), expected);
}

/// ADR 0002 §7: a file a configured adapter's term map recognizes is *expected*, not "not part
/// of BIDS". Two places decide `NotIncluded` — `check_file_rules`, which looks the term map up,
/// and the `errors::system::NotIncluded` rule, which re-derives it from `filename_rules` — and
/// for as long as only the first knew about adapters, configuring one suppressed nothing: every
/// file of a `recon-all` tree was still reported.
///
/// The tree here is the smallest one that shows it: two paths the freesurfer term map claims,
/// which no BIDS file rule can match because they carry no entities at all.
#[tokio::test]
async fn adapter_recognized_files_are_not_reported_as_unincluded() {
    use bids_validator_rs::config::ValidatorConfig;

    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "FreeSurfer", "BIDSVersion": "1.8.0", "DatasetType": "derivative",
            "GeneratedBy": [{"Name": "freesurfer"}]}"#,
    )
    .unwrap();
    let subject = tmp.join("sub-01_ses-V1");
    fs::create_dir_all(subject.join("stats")).unwrap();
    fs::create_dir_all(subject.join("surf")).unwrap();
    fs::write(subject.join("stats/aseg.stats"), "# ColHeaders Index\n1\n").unwrap();
    fs::write(subject.join("surf/lh.thickness"), [0u8; 8]).unwrap();
    let config = ValidatorConfig {
        adapters: vec!["freesurfer".to_string()],
        ..Default::default()
    };

    let issues = bids_validator_rs::validator::validate(
        &tmp,
        &bids_validator_rs::schema::BidsSchema::bundled().unwrap(),
        Some(&config),
    )
    .await
    .unwrap();

    let reported: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "NOT_INCLUDED")
        .map(|i| i.location.as_str())
        .collect();
    assert!(reported.is_empty(), "still reported: {reported:?}");
}

/// The other half of the same rule: without the adapter configured, those files *are* unknown.
/// Without this, deleting the term-map lookup entirely would leave the test above passing.
#[tokio::test]
async fn the_same_files_are_unincluded_with_no_adapter_configured() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "FreeSurfer", "BIDSVersion": "1.8.0", "DatasetType": "derivative",
            "GeneratedBy": [{"Name": "freesurfer"}]}"#,
    )
    .unwrap();
    let subject = tmp.join("sub-01_ses-V1");
    fs::create_dir_all(subject.join("stats")).unwrap();
    fs::write(subject.join("stats/aseg.stats"), "# ColHeaders Index\n1\n").unwrap();

    let issues = validate_dataset(&tmp).await;

    let reported = issues
        .issues
        .iter()
        .any(|i| i.code == "NOT_INCLUDED" && i.location == "/sub-01_ses-V1/stats/aseg.stats");
    assert!(reported, "issues: {:#?}", issues.issues);
}

/// The `extensions` array on a file rule was parsed and never read, so a rule was chosen by its
/// suffix alone and every rule sharing a suffix list scored identically. BEP-011 makes that
/// concrete: `thickness` belongs to a `.shape.gii` rule that requires `hemi` and a `.dscalar.nii`
/// rule that does not, so without this check a GIFTI file was judged against whichever rule the
/// walk reached first and the requirement never bit.
#[tokio::test]
async fn a_surface_map_missing_its_hemisphere_is_reported() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "d", "BIDSVersion": "1.11.1", "DatasetType": "derivative",
            "GeneratedBy": [{"Name": "x"}]}"#,
    )
    .unwrap();
    let anat = tmp.join("sub-01/anat");
    fs::create_dir_all(&anat).unwrap();
    fs::write(anat.join("sub-01_thickness.shape.gii"), [0u8; 8]).unwrap();

    let issues = bids_validator_rs::validator::validate(
        &tmp,
        &bids_validator_rs::schema::BidsSchema::bundled().unwrap(),
        None,
    )
    .await
    .unwrap();

    let reported: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.sub_code.as_deref() == Some("hemisphere"))
        .map(|i| i.location.as_str())
        .collect();

    assert_eq!(reported, ["/sub-01/anat/sub-01_thickness.shape.gii"]);
}

/// The other side: the CIFTI form of the same measure carries no hemisphere, legitimately. Note
/// what this exercises — BEP-011's rules declare no `space`, so this filename fits *no* rule on
/// entities, the second narrowing pass empties, and the guard restores the full set rather than
/// leaving the file unjudged. It then has to come out clean anyway.
#[tokio::test]
async fn the_cifti_form_of_the_same_measure_needs_no_hemisphere() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "d", "BIDSVersion": "1.11.1", "DatasetType": "derivative",
            "GeneratedBy": [{"Name": "x"}]}"#,
    )
    .unwrap();
    let anat = tmp.join("sub-01/anat");
    fs::create_dir_all(&anat).unwrap();
    fs::write(
        anat.join("sub-01_space-fsLR_thickness.dscalar.nii"),
        [0u8; 8],
    )
    .unwrap();

    let issues = bids_validator_rs::validator::validate(
        &tmp,
        &bids_validator_rs::schema::BidsSchema::bundled().unwrap(),
        None,
    )
    .await
    .unwrap();

    let reported: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "EXTENSION_MISMATCH" || i.sub_code.as_deref() == Some("hemisphere"))
        .map(|i| i.code.as_str())
        .collect();

    assert!(reported.is_empty(), "reported: {reported:?}");
}

/// A pseudo-file's extension is declared with a trailing slash because it names a directory
/// (`.ds/`, `.mefd/`, `.ome.zarr/`) while the parsed extension of the path has none. Comparing the
/// two spellings literally reported every CTF, MEF3 and OME-Zarr recording in `bids-examples` as
/// a mismatched extension — five integration tests caught it, and this is the unit-level guard.
#[tokio::test]
async fn a_pseudo_file_directory_is_not_an_extension_mismatch() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "ctf", "BIDSVersion": "1.11.1"}"#,
    )
    .unwrap();
    let meg = tmp.join("sub-01/meg/sub-01_task-rest_meg.ds");
    fs::create_dir_all(&meg).unwrap();
    fs::write(meg.join("sub-01_task-rest_meg.res4"), [0u8; 8]).unwrap();

    let issues = bids_validator_rs::validator::validate(
        &tmp,
        &bids_validator_rs::schema::BidsSchema::bundled().unwrap(),
        None,
    )
    .await
    .unwrap();

    let reported: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "EXTENSION_MISMATCH")
        .map(|i| i.location.as_str())
        .collect();

    assert!(reported.is_empty(), "reported: {reported:?}");
}

/// The reference validator's `datatypeMismatch`. A rule's `datatypes` array was consulted only when
/// identifying a *stem* rule; a suffix rule applied wherever its suffix appeared, so a BOLD run
/// filed under `anat/` was accepted.
#[tokio::test]
async fn a_file_in_the_wrong_datatype_directory_is_reported() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "d", "BIDSVersion": "1.11.1"}"#,
    )
    .unwrap();
    let anat = tmp.join("sub-01/anat");
    fs::create_dir_all(&anat).unwrap();
    fs::write(anat.join("sub-01_task-rest_bold.nii.gz"), [0u8; 8]).unwrap();

    let issues = bids_validator_rs::validator::validate(
        &tmp,
        &bids_validator_rs::schema::BidsSchema::bundled().unwrap(),
        None,
    )
    .await
    .unwrap();

    let reported: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "DATATYPE_MISMATCH")
        .map(|i| i.location.as_str())
        .collect();

    assert_eq!(reported, ["/sub-01/anat/sub-01_task-rest_bold.nii.gz"]);
}

/// Why the datatype narrowing pass runs first, and why it is discarded when it empties.
///
/// Six rules carry the `electrodes` suffix. Two are unspecialized parents rendered with
/// `datatypes: []` — matching nothing — and the specializations declare `[eeg, ieeg]`, `[meg]` and
/// `[emg]`. Narrowing by datatype leaves only the `[eeg, ieeg]` rule, so the empty parents never
/// reach the checks; without that pass they would put `DATATYPE_MISMATCH` on every electrodes file
/// in the corpus.
#[tokio::test]
async fn an_unspecialized_parent_rule_loses_to_the_one_for_this_datatype() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "d", "BIDSVersion": "1.11.1"}"#,
    )
    .unwrap();
    let ieeg = tmp.join("sub-01/ieeg");
    fs::create_dir_all(&ieeg).unwrap();
    fs::write(
        ieeg.join("sub-01_electrodes.tsv"),
        "name\tx\ty\tz\nA1\t1\t2\t3\n",
    )
    .unwrap();

    let issues = bids_validator_rs::validator::validate(
        &tmp,
        &bids_validator_rs::schema::BidsSchema::bundled().unwrap(),
        None,
    )
    .await
    .unwrap();

    let reported: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "DATATYPE_MISMATCH")
        .map(|i| i.location.as_str())
        .collect();

    assert!(reported.is_empty(), "reported: {reported:?}");
}
