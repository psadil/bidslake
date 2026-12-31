use bids_validator_rs::config::ValidatorConfig;
use bids_validator_rs::issues::DatasetIssues;
use bids_validator_rs::schema::BidsSchema;
use serde_json::Value;
use std::fs;
use std::path::Path;

/// A temporary directory that removes itself.
///
/// Derefs to `Path`, so it is used exactly like the `PathBuf` this replaced — `root.join(..)`
/// and `&root` both still work — while the drop glue does what the old hand-rolled version
/// never did. That version built a path from a timestamp and a counter, `create_dir_all`'d
/// it, and returned it by value with no owner, so each of the ~45 tests calling it left its
/// tree (NIfTI fixtures included) in the system temp directory on every run.
///
/// `tempfile` was already a declared dev-dependency of this crate, and unused.
pub struct TestDir(tempfile::TempDir);

impl std::ops::Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.0.path()
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        self.0.path()
    }
}

pub fn tempdir() -> TestDir {
    TestDir(tempfile::tempdir().expect("temp dir should be creatable"))
}

/// A dataset the validator accepts: the errors a test asserts should be the ones it wrote.
///
/// The T1w *image* matters. Writing only the sidecar left every dataset built from here
/// carrying a `SIDECAR_WITHOUT_DATAFILE` error — invisible to the ~27 tests that ask whether
/// one specific code is present, and the reason `test_minimal_valid_dataset` could assert
/// nothing for so long without anyone noticing. A test that wants a *broken* T1w overwrites
/// this file, which is what the `rules/checks.rs` family already does.
pub fn create_minimal_dataset(root: &Path) {
    fs::write(
        root.join("dataset_description.json"),
        r#"{"Name": "Test Dataset", "BIDSVersion": "1.10.1", "DatasetType": "raw"}"#,
    )
    .unwrap();

    fs::write(
        root.join("participants.tsv"),
        "participant_id\tage\tsex\nsub-01\t25\tM\n",
    )
    .unwrap();

    let anat_dir = root.join("sub-01").join("anat");
    fs::create_dir_all(&anat_dir).unwrap();

    fs::write(
        anat_dir.join("sub-01_T1w.json"),
        r#"{"RepetitionTime": 2.0, "MagneticFieldStrength": 3}"#,
    )
    .unwrap();

    // 3D, unit millimetres, qform set — the combination the `rules/checks.rs` cases
    // deliberately perturb one field at a time to trigger their codes.
    fs::write(
        anat_dir.join("sub-01_T1w.nii"),
        create_nifti1_header(
            &[3, 2, 2, 2, 1, 1, 1, 1],
            &[1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0],
            2,
            1,
            0,
            None,
        ),
    )
    .unwrap();
}

/// A dataset whose files besides its description are at `paths`.
pub fn dataset_with(dataset_type: &str, paths: &[&str]) -> TestDir {
    let tmp = tempdir();
    let description = serde_json::json!({
        "Name": "Test",
        "BIDSVersion": "1.11.1",
        "DatasetType": dataset_type,
    });
    fs::write(
        tmp.join("dataset_description.json"),
        description.to_string(),
    )
    .unwrap();
    for path in paths {
        let file = tmp.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "{}").unwrap();
    }
    tmp
}

pub async fn validate_dataset(root: &Path) -> DatasetIssues {
    validate_dataset_with(root, &BidsSchema::bundled().unwrap()).await
}

/// [`validate_dataset`] against a schema of the test's choosing.
pub async fn validate_dataset_with(root: &Path, schema: &BidsSchema) -> DatasetIssues {
    bids_validator_rs::validator::validate(root, schema, None)
        .await
        .unwrap()
}

/// [`validate_dataset`] with the bundled adapters of these names.
pub async fn validate_dataset_with_adapters(root: &Path, adapters: &[&str]) -> DatasetIssues {
    let config = ValidatorConfig {
        adapters: adapters.iter().map(|name| name.to_string()).collect(),
        ..Default::default()
    };
    let schema = BidsSchema::bundled().unwrap();
    bids_validator_rs::validator::validate(root, &schema, Some(&config))
        .await
        .unwrap()
}

/// The bundled schema, rearranged into the schema 1.x layout.
///
/// The only change schema 2.0.0 made to the layout of the rules this validator reads was
/// bids-standard/bids-specification#2348. It moved the six `rules.dataset_metadata` rules,
/// unchanged, into `rules.json.dataset`, `rules.json.genetics` and `rules.json.atlas`. Undoing
/// that move here, rather than vendoring a 1.x schema beside the bundled 2.x one, needs no network
/// and keeps every rule identical, so the move is the only difference between the two layouts.
/// The result is stamped `schema_version` 1.2.1, which is what lets it load: the 1.x metaschema,
/// unlike the 2.x one, requires `rules.dataset_metadata`.
pub fn schema_1_layout() -> BidsSchema {
    const MOVES: [(&str, &[&str]); 3] = [
        (
            "dataset",
            &[
                "dataset_description",
                "dataset_authors",
                "derivative_description",
            ],
        ),
        (
            "genetics",
            &["genetic_info", "dataset_description_with_genetics"],
        ),
        ("atlas", &["atlas_description"]),
    ];

    let mut raw = BidsSchema::bundled().unwrap().raw;
    assert!(
        raw["rules"].get("dataset_metadata").is_none(),
        "the bundled schema has a rules.dataset_metadata, so it is no longer the 2.x layout this \
         rearranges"
    );
    let json = raw["rules"]["json"].as_object_mut().unwrap();
    let mut dataset_metadata = serde_json::Map::new();
    for (category, names) in MOVES {
        let Some(Value::Object(mut rules)) = json.remove(category) else {
            panic!("the bundled schema has no rules.json.{category} to move");
        };
        for name in names {
            let rule = rules
                .remove(*name)
                .unwrap_or_else(|| panic!("rules.json.{category}.{name} is missing"));
            dataset_metadata.insert(name.to_string(), rule);
        }
        assert!(
            rules.is_empty(),
            "rules.json.{category} has rules the 2.0.0 move did not put there: {:?}",
            rules.keys().collect::<Vec<_>>()
        );
    }
    raw["rules"]["dataset_metadata"] = Value::Object(dataset_metadata);
    raw["schema_version"] = "1.2.1".into();

    BidsSchema::from_json_str(&raw.to_string()).unwrap()
}

pub fn create_nifti1_header(
    dim: &[i16; 8],
    pixdim: &[f32; 8],
    xyzt_units: u8,
    qform_code: i16,
    sform_code: i16,
    srow: Option<([f32; 4], [f32; 4], [f32; 4])>,
) -> Vec<u8> {
    let mut buf = vec![0u8; 348];
    buf[0..4].copy_from_slice(&348i32.to_le_bytes());
    for i in 0..8 {
        buf[40 + i * 2..42 + i * 2].copy_from_slice(&dim[i].to_le_bytes());
    }
    for i in 0..8 {
        buf[76 + i * 4..80 + i * 4].copy_from_slice(&pixdim[i].to_le_bytes());
    }
    buf[123] = xyzt_units;
    buf[252..254].copy_from_slice(&qform_code.to_le_bytes());
    buf[254..256].copy_from_slice(&sform_code.to_le_bytes());

    if let Some((sx, sy, sz)) = srow {
        for i in 0..4 {
            buf[280 + i * 4..284 + i * 4].copy_from_slice(&sx[i].to_le_bytes());
            buf[296 + i * 4..300 + i * 4].copy_from_slice(&sy[i].to_le_bytes());
            buf[312 + i * 4..316 + i * 4].copy_from_slice(&sz[i].to_le_bytes());
        }
    }
    buf
}
