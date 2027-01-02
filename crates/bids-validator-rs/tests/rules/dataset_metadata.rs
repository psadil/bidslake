use super::super::common::{
    dataset_with, schema_1_layout, tempdir, validate_dataset, validate_dataset_with,
};
use bids_validator_rs::schema::BidsSchema;
use rstest::rstest;
use std::fs;

/// Where a schema keeps the rules for `dataset_description.json`, `genetic_info.json` and atlas
/// descriptions. Schema 2.0.0 moved them, unchanged, out of `rules.dataset_metadata` and into
/// `rules.json` (bids-standard/bids-specification#2348).
#[derive(Debug, Clone, Copy)]
enum Layout {
    /// Schema 1.x: `rules.dataset_metadata`.
    DatasetMetadata,
    /// The bundled schema 2.x, which has no `rules.dataset_metadata`:
    /// `rules.json.{dataset,genetics,atlas}`.
    Json,
}

impl Layout {
    fn schema(self) -> BidsSchema {
        match self {
            Layout::DatasetMetadata => schema_1_layout(),
            Layout::Json => BidsSchema::bundled().unwrap(),
        }
    }

    /// How the `rule` of an issue raised from this layout's section begins.
    fn rule_prefix(self) -> &'static str {
        match self {
            Layout::DatasetMetadata => "rules.dataset_metadata.",
            Layout::Json => "rules.json.",
        }
    }
}

/// One incomplete piece of dataset metadata per case: write it, validate, and require the
/// sub-code naming the field that is missing, raised from the section the layout keeps the
/// rule in.
///
/// These were six functions built from the same three statements — a `dataset_description.json`,
/// sometimes one more file to bring a rule into play, and the sub-code expected back. Three of
/// them asserted two sub-codes each, so the second assertion never ran when the first failed;
/// those are two cases now and report separately.
///
/// Every case runs against both layouts. A schema without `rules.dataset_metadata` used to panic
/// while loading, and loading it now must still report each field.
#[rstest]
#[case::missing_name(r#"{"DatasetType": "raw"}"#, None, "Name")]
#[case::missing_bids_version(r#"{"DatasetType": "raw"}"#, None, "BIDSVersion")]
#[case::derivative_without_generated_by(
    r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "derivative"}"#,
    None,
    "GeneratedBy"
)]
#[case::missing_authors(
    r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    None,
    "Authors"
)]
// The presence of genetic_info.json is what makes the Genetics key required.
#[case::missing_genetics(
    r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    Some(("genetic_info.json", "{}")),
    "Genetics"
)]
#[case::missing_genetic_level(
    r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw", "Genetics": {}}"#,
    Some(("genetic_info.json", "{}")),
    "GeneticLevel"
)]
#[case::missing_sample_origin(
    r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw", "Genetics": {}}"#,
    Some(("genetic_info.json", "{}")),
    "SampleOrigin"
)]
// The schema key is "AtlasName", but its field name (via objects.metadata) is "Name".
#[case::missing_atlas_name(
    r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    Some(("atlas/atlas-Test_description.json", "{}")),
    "Name"
)]
#[case::missing_atlas_license(
    r#"{"Name": "Test", "BIDSVersion": "1.8.0", "DatasetType": "raw"}"#,
    Some(("atlas/atlas-Test_description.json", "{}")),
    "License"
)]
#[tokio::test]
async fn a_missing_metadata_field_raises_its_sub_code(
    #[case] description: &str,
    #[case] extra: Option<(&str, &str)>,
    #[case] expected: &str,
    #[values(Layout::DatasetMetadata, Layout::Json)] layout: Layout,
) {
    let tmp = tempdir();
    fs::write(tmp.join("dataset_description.json"), description).unwrap();
    if let Some((rel, contents)) = extra {
        let path = tmp.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
    }

    let issues = validate_dataset_with(&tmp, &layout.schema()).await;

    assert!(
        issues.issues.iter().any(|i| {
            i.sub_code.as_deref() == Some(expected)
                && i.rule
                    .as_deref()
                    .is_some_and(|rule| rule.starts_with(layout.rule_prefix()))
        }),
        "expected sub_code {expected} from {}*, got {:?}",
        layout.rule_prefix(),
        issues
            .issues
            .iter()
            .map(|i| (&i.code, &i.sub_code, &i.rule))
            .collect::<Vec<_>>()
    );
}

/// No `dataset_description.json` at all — the one case with no description to parameterize.
///
/// The image sits beside its sidecar so the dataset errors for exactly one reason: an orphan
/// `.json` raises `SIDECAR_WITHOUT_DATAFILE`, which is itself an error, and would have kept a
/// `has_errors()` assertion green with the missing-description check deleted outright.
#[tokio::test]
async fn test_missing_dataset_description() {
    let tmp = tempdir();
    let sub_dir = tmp.join("sub-01").join("anat");
    fs::create_dir_all(&sub_dir).unwrap();
    fs::write(sub_dir.join("sub-01_T1w.json"), "{}").unwrap();
    fs::write(sub_dir.join("sub-01_T1w.nii"), "").unwrap();

    let issues = validate_dataset(&tmp).await;

    assert!(
        issues
            .issues
            .iter()
            .any(|i| i.code == "MISSING_DATASET_DESCRIPTION"),
        "expected MISSING_DATASET_DESCRIPTION, got {:?}",
        issues.issues.iter().map(|i| &i.code).collect::<Vec<_>>()
    );
}

/// The dataset-level description must not satisfy an atlas file's own description association.
#[tokio::test]
async fn an_atlas_without_its_description_is_reported() {
    let tmp = dataset_with("derivative", &["atlas/atlas-Y_dseg.nii.gz"]);

    let issues = validate_dataset(&tmp).await;

    assert!(issues.issues.iter().any(|issue| {
        issue.code == "ATLAS_DESCRIPTION_RECOMMENDED"
            && issue.location == "/atlas/atlas-Y_dseg.nii.gz"
    }));
}
