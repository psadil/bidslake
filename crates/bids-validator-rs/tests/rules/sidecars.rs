use super::super::common::{dataset_with, tempdir, validate_dataset};
use rstest::rstest;
use serde_json::{Value, json};
use std::fs;

#[tokio::test]
async fn test_sidecar_missing_required_field() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    )
    .unwrap();

    let perf_dir = tmp.join("sub-01").join("perf");
    fs::create_dir_all(&perf_dir).unwrap();

    // Create an ASL file
    fs::write(perf_dir.join("sub-01_asl.nii.gz"), "mock").unwrap();

    // Create a sidecar missing RepetitionTimePreparation
    fs::write(perf_dir.join("sub-01_asl.json"), r#"{"EchoTime": 0.01}"#).unwrap();

    let issues = validate_dataset(&tmp).await;

    let missing_rtp = issues.issues.iter().any(|i| {
        i.code == "SIDECAR_KEY_REQUIRED"
            && i.sub_code.as_deref() == Some("RepetitionTimePreparation")
    });
    assert!(
        missing_rtp,
        "Expected SIDECAR_KEY_REQUIRED for missing RepetitionTimePreparation. Issues: {:#?}",
        issues
    );
}

/// Some entities stand for a metadata field, which says what their label means. The rules that ask
/// for the field use the short name of the entity.
#[rstest]
#[case::res("derivative", "res-2", json!({}), &["Resolution"])]
#[case::res_explained("derivative", "res-2", json!({"Resolution": "2 mm"}), &[])]
#[case::res_in_a_raw_dataset("raw", "res-2", json!({}), &["Resolution"])]
#[case::den("derivative", "den-32k", json!({}), &["Density"])]
#[case::den_in_a_raw_dataset("raw", "den-32k", json!({}), &["Density"])]
#[case::inv("raw", "inv-1", json!({}), &["InversionTime"])]
#[case::mt("raw", "mt-on", json!({}), &["MTState"])]
#[case::ce_is_optional("raw", "ce-gadolinium", json!({}), &[])]
#[tokio::test]
async fn an_entity_asks_for_the_field_that_explains_it(
    #[case] dataset_type: &str,
    #[case] entity: &str,
    #[case] mut sidecar: Value,
    #[case] expected: &[&str],
) {
    let image = format!("sub-01/anat/sub-01_{entity}_T1w.nii");
    let root = dataset_with(dataset_type, &[&image]);
    // Required for every image of a derivative dataset.
    sidecar["SkullStripped"] = json!(true);
    let path = root.join(image).with_extension("json");
    fs::write(path, sidecar.to_string()).unwrap();

    let issues = validate_dataset(&root).await;

    let missing: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "SIDECAR_KEY_REQUIRED")
        .filter_map(|i| i.sub_code.as_deref())
        .collect();
    assert_eq!(missing, expected);
}

/// The field of `ce` is optional, but its rule still limits the values that the field can have. The
/// image is a functional one because anatomical images have a second rule with this field.
#[tokio::test]
async fn ce_limits_the_values_of_its_field() {
    let image = "sub-01/func/sub-01_task-rest_ce-gadolinium_bold.nii";
    let root = dataset_with("raw", &[image]);
    let sidecar = json!({"ContrastBolusIngredient": "gadolinium"});
    let path = root.join(image).with_extension("json");
    fs::write(path, sidecar.to_string()).unwrap();

    let issues = validate_dataset(&root).await;

    let invalid: Vec<&str> = issues
        .issues
        .iter()
        .filter(|i| i.code == "JSON_SCHEMA_VALIDATION_ERROR")
        .filter_map(|i| i.sub_code.as_deref())
        .collect();
    assert_eq!(invalid, ["ContrastBolusIngredient"]);
}

#[tokio::test]
async fn test_task_metadata_recommended_field() {
    let tmp = tempdir();
    fs::write(
        tmp.join("dataset_description.json"),
        r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    )
    .unwrap();

    let anat_dir = tmp.join("sub-01").join("anat");
    fs::create_dir_all(&anat_dir).unwrap();

    // Create an anat file with task entity
    fs::write(anat_dir.join("sub-01_task-memory_T1w.nii.gz"), "mock").unwrap();

    // Create a sidecar missing TaskName
    fs::write(anat_dir.join("sub-01_task-memory_T1w.json"), r#"{}"#).unwrap();

    let issues = validate_dataset(&tmp).await;

    let missing_task_name = issues
        .issues
        .iter()
        .any(|i| i.code == "SIDECAR_KEY_RECOMMENDED" && i.sub_code.as_deref() == Some("TaskName"));
    assert!(
        missing_task_name,
        "Expected TaskMetadata warning for missing TaskName. Issues: {:#?}",
        issues
    );
}
