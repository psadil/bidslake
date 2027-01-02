use super::super::common::{
    create_minimal_dataset, create_nifti1_header, dataset_with, tempdir, validate_dataset,
    validate_dataset_with,
};
use bids_validator_rs::schema::BidsSchema;
use rstest::rstest;
use serde_json::{Value, json};
use std::fs;

/// One malformed NIfTI header per case: write it into an otherwise-valid dataset, validate,
/// and require the code it should raise.
///
/// These were six functions whose bodies were the same six statements, differing only in the
/// header arguments, where the image lands, and the expected code — so a rule that stopped
/// firing used to cost one failing test out of six, and told you nothing about the other
/// five. As cases they report independently, and the full ingest runs once per case either
/// way. `sform` is 0 and `srow` absent throughout; only `qform` varies.
#[rstest]
#[case::negative_dimensions(
    "sub-01/anat/sub-01_T2w.nii", [-8, 1, 1, 1, 1, 1, 1, 1], [1.0; 8], 2, 1, "NIFTI_DIMENSION"
)]
#[case::empty_shape(
    "sub-01/anat/sub-01_T2w.nii", [0, 1, 1, 1, 1, 1, 1, 1], [1.0; 8], 2, 1, "NIFTI_DIMENSION"
)]
#[case::too_many_dimensions(
    "sub-01/anat/sub-01_T2w.nii", [8, 1, 1, 1, 1, 1, 1, 1], [1.0; 8], 2, 1, "NIFTI_HEADER_UNREADABLE"
)]
#[case::unknown_units(
    "sub-01/anat/sub-01_T2w.nii", [3, 2, 2, 2, 1, 1, 1, 1], [1.0; 8], 0, 1, "NIFTI_UNIT"
)]
#[case::zero_voxel_size(
    "sub-01/anat/sub-01_T2w.nii",
    [3, 2, 2, 2, 1, 1, 1, 1],
    [1.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0],
    2, 1, "NIFTI_PIXDIM"
)]
#[case::no_orientation(
    "sub-01/anat/sub-01_T2w.nii",
    [3, 2, 2, 2, 1, 1, 1, 1],
    [1.0; 8],
    2, 0, "SFORM_AND_QFORM_IN_IMAGE_HEADER_ARE_ZERO"
)]
#[case::anat_is_4d(
    "sub-01/anat/sub-01_T1w.nii",
    [4, 2, 2, 2, 2, 1, 1, 1],
    [1.0; 8],
    2, 1, "T1W_FILE_WITH_TOO_MANY_DIMENSIONS"
)]
// 7 dimensions are the most that NIfTI has, so this header is read.
#[case::anat_is_7d(
    "sub-01/anat/sub-01_T1w.nii",
    [7, 2, 2, 2, 2, 2, 2, 2],
    [1.0; 8],
    2, 1, "T1W_FILE_WITH_TOO_MANY_DIMENSIONS"
)]
#[case::bold_is_3d(
    "sub-01/func/sub-01_task-rest_bold.nii", [3, 2, 2, 2, 1, 1, 1, 1], [1.0; 8], 2, 1, "BOLD_NOT_4D"
)]
#[tokio::test]
async fn a_malformed_header_raises_its_code(
    #[case] rel: &str,
    #[case] dim: [i16; 8],
    #[case] pixdim: [f32; 8],
    #[case] xyzt_units: u8,
    #[case] qform: i16,
    #[case] expected: &str,
) {
    let root = tempdir();
    create_minimal_dataset(&root);
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        create_nifti1_header(&dim, &pixdim, xyzt_units, qform, 0, None),
    )
    .unwrap();

    let issues = validate_dataset(&root).await;

    assert!(
        issues.issues.iter().any(|i| i.code == expected),
        "expected {expected} for {rel}, got {:?}",
        issues.issues.iter().map(|i| &i.code).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn test_nifti_pe_direction_consistency() {
    let root = tempdir();
    create_minimal_dataset(&root);
    let func_dir = root.join("sub-01").join("func");
    fs::create_dir_all(&func_dir).unwrap();

    let header = create_nifti1_header(
        &[4, 2, 2, 2, 2, 1, 1, 1],
        &[1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0],
        2,
        0,
        1,
        Some((
            [0.0, 1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        )),
    );
    fs::write(func_dir.join("sub-01_task-rest_dir-AP_bold.nii"), header).unwrap();
    fs::write(
        func_dir.join("sub-01_task-rest_dir-AP_bold.json"),
        r#"{"RepetitionTime": 2.0, "TaskName": "rest", "PhaseEncodingDirection": "i"}"#,
    )
    .unwrap();

    let issues = validate_dataset(&root).await;

    let has_pe_issue = issues
        .issues
        .iter()
        .any(|i| i.code == "NIFTI_PE_DIRECTION_CONSISTENCY");
    assert!(has_pe_issue, "Expected NIFTI_PE_DIRECTION_CONSISTENCY");
}

/// An EMG coordinate system anchored in a parent that has no coordsystem file is reported, on the
/// electrodes file.
///
/// A parent is named only *inside* a coordsystem file, so this holds only if the loader opens
/// them. Going by their filenames alone leaves the rule's selector at zero, and a rule that is
/// never selected looks exactly like a rule every dataset passes. The electrodes use `grid1`
/// alone, which exists in both cases, to keep the sibling `EMG_COORD_SYS_MISMATCH` out of it.
#[rstest]
#[case::parent_has_no_file(&[], &["/sub-01/emg/sub-01_electrodes.tsv"])]
#[case::parent_has_a_file(&["sub-01_space-forearm_coordsystem.json"], &[])]
#[tokio::test]
async fn an_emg_coordsystem_needs_its_parent_to_have_a_file(
    #[case] parent_files: &[&str],
    #[case] expected: &[&str],
) {
    let root = tempdir();
    create_minimal_dataset(&root);
    let emg_dir = root.join("sub-01").join("emg");
    fs::create_dir_all(&emg_dir).unwrap();
    fs::write(
        emg_dir.join("sub-01_electrodes.tsv"),
        "name\tx\ty\tcoordinate_system\nE1\t0\t0\tgrid1\n",
    )
    .unwrap();
    fs::write(
        emg_dir.join("sub-01_space-grid1_coordsystem.json"),
        r#"{"ParentCoordinateSystem": "forearm"}"#,
    )
    .unwrap();
    for name in parent_files {
        fs::write(emg_dir.join(name), "{}").unwrap();
    }

    let issues = validate_dataset(&root).await;

    let reported_on: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "EMG_COORD_SYS_PARENTS")
        .map(|i| i.location.as_str())
        .collect();
    assert_eq!(reported_on, expected);
}

/// An iEEG recording with no electrodes file is reported, and one with a file is not.
///
/// The check is reworded here, the way `rules.checks.channels.RequiredCoordsystem` is worded. The
/// bundled one, `associations.electrodes.path != ""`, cannot tell the two apart: with no file the
/// path is null, and `null != ""` is true by the rules `meta.expression_tests` sets. The reworded
/// check can, but only if the loader fills `electrodes`. Left null, it has every recording
/// reported.
#[rstest]
#[case::without_electrodes(&[], &["/sub-01/ieeg/sub-01_task-rest_ieeg.edf"])]
#[case::with_electrodes(&["sub-01_space-ScanRAS_electrodes.tsv"], &[])]
#[tokio::test]
async fn an_ieeg_recording_needs_an_electrodes_file(
    #[case] electrodes: &[&str],
    #[case] expected: &[&str],
) {
    let mut raw = BidsSchema::bundled().unwrap().raw;
    raw["rules"]["checks"]["ieeg"]["iEEGElectrodesRequired"]["checks"] =
        serde_json::json!(["associations.electrodes != null"]);
    let schema = BidsSchema::from_json_str(&raw.to_string()).unwrap();
    let root = tempdir();
    create_minimal_dataset(&root);
    let ieeg_dir = root.join("sub-01").join("ieeg");
    fs::create_dir_all(&ieeg_dir).unwrap();
    fs::write(ieeg_dir.join("sub-01_task-rest_ieeg.edf"), "0").unwrap();
    for name in electrodes {
        fs::write(ieeg_dir.join(name), "name\tx\ty\tz\tsize\nE1\t0\t0\t0\t1\n").unwrap();
    }

    let issues = validate_dataset_with(&root, &schema).await;

    let reported_on: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "IEEG_ELECTRODES_REQUIRED")
        .map(|i| i.location.as_str())
        .collect();
    assert_eq!(reported_on, expected);
}

/// `IntendedFor` may name a file in another dataset, if `DatasetLinks` has the name of that dataset.
#[rstest]
#[case::linked(json!("bids:source:sub-09/anat/sub-09_T1w.nii"), false)]
#[case::linked_and_local(json!(["bids:source:sub-09/x.nii", "anat/sub-01_T1w.nii"]), false)]
#[case::linked_and_missing(json!(["bids:source:sub-09/x.nii", "anat/sub-01_T2w.nii"]), true)]
#[case::not_linked(json!("bids:other:sub-09/anat/sub-09_T1w.nii"), true)]
#[tokio::test]
async fn intended_for_reaches_into_a_dataset_of_datasetlinks(
    #[case] intended_for: Value,
    #[case] expected: bool,
) {
    let image = "sub-01/fmap/sub-01_dir-AP_epi.nii";
    let root = dataset_with("raw", &["sub-01/anat/sub-01_T1w.nii", image]);
    fs::write(
        root.join("dataset_description.json"),
        r#"{"Name": "Test", "BIDSVersion": "1.11.1", "DatasetLinks": {"source": "../../"}}"#,
    )
    .unwrap();
    let sidecar = json!({ "IntendedFor": intended_for });
    fs::write(root.join(image).with_extension("json"), sidecar.to_string()).unwrap();

    let issues = validate_dataset(&root).await;

    let reported = issues.issues.iter().any(|i| i.code == "INTENDED_FOR");
    assert_eq!(reported, expected);
}

/// `scans.tsv` may list a recording that is a directory, as those of a BTi system are.
#[rstest]
#[case::there("meg/sub-01_task-rest_meg", false)]
#[case::missing("meg/sub-01_task-nback_meg", true)]
#[tokio::test]
async fn scans_may_list_a_directory(#[case] listed: &str, #[case] expected: bool) {
    let root = dataset_with("raw", &["sub-01/meg/sub-01_task-rest_meg/config"]);
    let scans = format!("filename\n{listed}\n");
    fs::write(root.join("sub-01/sub-01_scans.tsv"), scans).unwrap();

    let issues = validate_dataset(&root).await;

    let code = "SCANS_FILENAME_NOT_MATCH_DATASET";
    let reported = issues.issues.iter().any(|i| i.code == code);
    assert_eq!(reported, expected);
}

#[tokio::test]
async fn test_dwi_missing_bvec() {
    let root = tempdir();
    create_minimal_dataset(&root);
    let dwi_dir = root.join("sub-01").join("dwi");
    fs::create_dir_all(&dwi_dir).unwrap();

    // Create DWI NIfTI file
    let header = create_nifti1_header(
        &[4, 2, 2, 2, 2, 1, 1, 1],
        &[1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0],
        2,
        1,
        0,
        None,
    );
    fs::write(dwi_dir.join("sub-01_dwi.nii.gz"), header).unwrap();

    // Create bval but no bvec
    fs::write(dwi_dir.join("sub-01_dwi.bval"), "0 1000\n").unwrap();
    // JSON sidecar not strictly required for this specific rule, but good practice
    fs::write(dwi_dir.join("sub-01_dwi.json"), "{}").unwrap();

    let issues = validate_dataset(&root).await;

    let missing_bvec = issues.issues.iter().any(|i| i.code == "DWI_MISSING_BVEC");
    assert!(missing_bvec, "Expected DWI_MISSING_BVEC");
}

#[tokio::test]
async fn test_dwi_missing_bval() {
    let root = tempdir();
    create_minimal_dataset(&root);
    let dwi_dir = root.join("sub-01").join("dwi");
    fs::create_dir_all(&dwi_dir).unwrap();

    // Create DWI NIfTI file
    let header = create_nifti1_header(
        &[4, 2, 2, 2, 2, 1, 1, 1],
        &[1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0],
        2,
        1,
        0,
        None,
    );
    fs::write(dwi_dir.join("sub-01_dwi.nii.gz"), header).unwrap();

    // Create bvec but no bval
    fs::write(dwi_dir.join("sub-01_dwi.bvec"), "1 0\n0 1\n0 0\n").unwrap();
    fs::write(dwi_dir.join("sub-01_dwi.json"), "{}").unwrap();

    let issues = validate_dataset(&root).await;

    let missing_bval = issues.issues.iter().any(|i| i.code == "DWI_MISSING_BVAL");
    assert!(missing_bval, "Expected DWI_MISSING_BVAL");
}

#[tokio::test]
async fn test_suspiciously_long_bold_design() {
    let root = tempdir();
    create_minimal_dataset(&root);
    let func_dir = root.join("sub-01").join("func");
    fs::create_dir_all(&func_dir).unwrap();

    // Create BOLD NIfTI file with duration = dim[4] * pixdim[4] = 10 * 2.0 = 20.0
    let header = create_nifti1_header(
        &[4, 2, 2, 2, 10, 1, 1, 1],                // dim[4] = 10
        &[1.0, 1.0, 1.0, 1.0, 2.0, 1.0, 1.0, 1.0], // pixdim[4] = 2.0
        2,
        1,
        0,
        None,
    );
    fs::write(func_dir.join("sub-01_task-rest_bold.nii"), header).unwrap();
    fs::write(
        func_dir.join("sub-01_task-rest_bold.json"),
        "{\"RepetitionTime\": 2.0, \"TaskName\": \"rest\"}",
    )
    .unwrap();

    // Create events TSV with onset > 20.0
    fs::write(
        func_dir.join("sub-01_task-rest_events.tsv"),
        "onset\tduration\ttrial_type\n25.0\t1.0\ttest\n",
    )
    .unwrap();
    fs::write(func_dir.join("sub-01_task-rest_events.json"), "{}").unwrap();

    let issues = validate_dataset(&root).await;

    let suspiciously_long = issues
        .issues
        .iter()
        .any(|i| i.code == "SUSPICIOUSLY_LONG_EVENT_DESIGN");

    if !suspiciously_long {
        for issue in &issues.issues {
            println!("ISSUE: {:?}", issue.code);
        }
    }

    assert!(suspiciously_long, "Expected SUSPICIOUSLY_LONG_EVENT_DESIGN");
}
