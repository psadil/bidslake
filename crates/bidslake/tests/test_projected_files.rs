//! What the parser does with a file that a term map named, where it would otherwise go by the
//! file's name: where its extension starts, which images it is about, whose metadata it holds.
//!
//! The scanner here is made up. Each run has a folder that carries its labels (`rest_LR`), and in
//! it every run has the same file names, so nothing can be paired by name alone. The bundled
//! adapters have tests of their own.

mod common;

use bidslake::db::BidsDb;
use common::{Adapter, count, ingest_with_documents_into, write};
use rstest::rstest;
use serde_json::{Value, json};
use std::path::Path;

/// The folder of a run, with the labels it gives to everything inside. It may have a `copy` of some
/// of its files.
const RUN: &str = "(?P<subject>[0-9]+)/(?P<task>[a-z]+)_(?P<dir>[A-Z]+)(?:/copy)?";
/// The same for a scan, which has no task and may lie in one folder with others.
const SCAN: &str = "(?P<subject>[0-9]+)/scans";

/// The adapter of the made-up scanner.
fn scanner() -> Adapter {
    let mapping = |template: String, entities: Value, datatype: &str, suffix: &str| {
        json!({
            "Template": template,
            "Entities": entities,
            "Concepts": { "datatype": datatype, "suffix": suffix },
        })
    };
    let image = r"(?P<extension>\.nii\.gz|\.json)";
    let mappings = [
        mapping(
            format!(r"{RUN}/timing/[^/]+\.txt"),
            json!({}),
            "func",
            "events",
        ),
        mapping(
            format!(r"{RUN}/motion\.txt"),
            json!({ "desc": "motion" }),
            "func",
            "timeseries",
        ),
        mapping(
            format!("{RUN}/image.v1{image}"),
            json!({ "desc": "clean" }),
            "func",
            "bold",
        ),
        mapping(
            format!("{RUN}/reference{image}"),
            json!({}),
            "func",
            "sbref",
        ),
        mapping(format!("{RUN}/average{image}"), json!({}), "anat", "T1w"),
        mapping(
            format!(r"{SCAN}/[a-z]+_(?P<dir>[A-Z]+)_bold{image}"),
            json!({}),
            "func",
            "bold",
        ),
        mapping(format!("{SCAN}/phase{image}"), json!({}), "fmap", "phase1"),
        mapping(format!("{SCAN}/diffusion{image}"), json!({}), "dwi", "dwi"),
        mapping(format!("{SCAN}/bv(?:als|ecs)"), json!({}), "dwi", "dwi"),
        // Everything else in a run is known by its run, and is no image.
        json!({ "Template": format!("{RUN}/.+"), "Concepts": { "datatype": "func" } }),
    ];
    Adapter {
        name: "scanner".to_string(),
        overlay: Some(json!({
            "objects": {
                "suffixes": {
                    "timeseries": {
                        "value": "timeseries",
                        "display_name": "Time series",
                        "description": "One row per volume of an image.\n"
                    }
                },
                "columns": { "trans_x__scanner": {
                    "name": "trans_x",
                    "display_name": "Translation (x)",
                    "description": "Head motion along x (mm).\n",
                    "type": "number"
                } }
            },
            "rules": { "tabular_data": { "scanner": { "scanner_motion": {
                "selectors": ["suffix == \"timeseries\"", "extension == \".txt\""],
                "columns": { "trans_x__scanner": "optional" },
                "additional_columns": "allowed"
            } } } },
            "meta": { "associations": { "scanner_motion": {
                "selectors": ["suffix == 'bold'", "extension != '.json'"],
                "target": { "suffix": "timeseries", "extension": ".txt", "entities": ["desc"] },
                "inherit": false
            } } }
        })),
        term_map: Some(json!({
            "BIDSVersion": "1.11.1",
            "BIDSMapVersion": "0.1.0",
            "Mappings": mappings,
        })),
        ingestion: Some(json!({
            "IngestionSchemaVersion": "0.1.0",
            "rules": [
                { "selectors": ["suffix == \"events\""], "disposition": "read", "reader": "fsl_timing" },
                { "selectors": ["suffix == \"timeseries\""], "disposition": "read", "reader": "hcp_confounds" },
                { "selectors": ["match(path, \"/bv(als|ecs)$\")"], "disposition": "read", "reader": "diffusion" },
                { "selectors": ["datatype != null"], "disposition": "catalog" }
            ],
            "tables": { "scanner_motion": {
                "undeclared": "catalog",
                "describes": { "association": "scanner_motion", "axis": "volume", "view": "scanner_volumes" }
            } }
        })),
        descriptions: None,
    }
}

/// A catalog of the files at `paths`, each with its content.
async fn index(files: &[(&str, &str)]) -> anyhow::Result<BidsDb> {
    let dir = tempfile::tempdir()?;
    let db = BidsDb::new(":memory:")?;
    index_into(&db, dir.path(), files).await?;
    Ok(db)
}

async fn index_into(db: &BidsDb, root: &Path, files: &[(&str, &str)]) -> anyhow::Result<()> {
    for (path, content) in files {
        write(root, path, content.as_bytes());
    }
    ingest_with_documents_into(db, root, &[scanner()], Some("study"), &[]).await
}

/// One column of every row, as text, in order.
fn column(db: &BidsDb, sql: &str) -> anyhow::Result<Vec<Option<String>>> {
    Ok(db
        .conn
        .prepare(sql)?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// The images that the file at `path` is linked to, as `<association>: <image>`.
fn images_of(db: &BidsDb, path: &str) -> anyhow::Result<Vec<String>> {
    Ok(db
        .conn
        .prepare(
            "SELECT a.association_type || ': ' || image.file_path \
             FROM file_associations a \
             JOIN file_registry image ON image.file_id = a.source_file_id \
             JOIN file_registry target ON target.file_id = a.target_file_id \
             WHERE target.file_path = ? ORDER BY ALL",
        )?
        .query_map([path], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// BIDS starts an extension at the first dot of a name, and a producer may have dots before it.
#[rstest]
#[case::captured("01/rest_LR/image.v1.nii.gz", ".nii.gz")]
#[case::read_from_the_name("01/rest_LR/notes.v1.txt", ".v1.txt")]
#[tokio::test]
async fn an_extension_starts_where_the_term_map_says(
    #[case] path: &str,
    #[case] extension: &str,
) -> anyhow::Result<()> {
    let db = index(&[(path, "")]).await?;

    assert_eq!(
        column(&db, "SELECT extension FROM all_files")?,
        [Some(extension.to_string())]
    );
    Ok(())
}

const DIFFUSION: &str = "01/scans/diffusion.nii.gz";
const BVALS: &str = "01/scans/bvals";
const BVECS: &str = "01/scans/bvecs";

/// FSL calls the two gradient files by whole words, where BIDS has extensions.
#[tokio::test]
async fn gradients_are_listed_by_the_image_they_belong_to() -> anyhow::Result<()> {
    let db = index(&[
        (DIFFUSION, ""),
        (BVALS, "0 1000\n"),
        (BVECS, "0 1\n0 0\n1 0\n"),
    ])
    .await?;

    assert_eq!(
        column(
            &db,
            "SELECT concat_ws(' ', f.file_path, d.volume_idx, d.bval, d.bvec_x, d.bvec_z) \
             FROM diffusion d JOIN file_registry f USING (file_id) ORDER BY ALL"
        )?,
        [
            Some("01/scans/diffusion.nii.gz 0 0.0 0.0 1.0".to_string()),
            Some("01/scans/diffusion.nii.gz 1 1000.0 1.0 0.0".to_string()),
        ]
    );
    Ok(())
}

/// One bad file is recorded as such, and the rest of the dataset is indexed.
#[tokio::test]
async fn a_malformed_gradient_file_costs_only_its_own_rows() -> anyhow::Result<()> {
    let db = index(&[(DIFFUSION, ""), (BVALS, "0 1000\n"), (BVECS, "0 1\n0 0\n")]).await?;

    assert_eq!(count(&db, "bvals")?, 2);
    assert_eq!(count(&db, "bvecs")?, 0);
    assert_eq!(
        column(&db, "SELECT status FROM file_registry ORDER BY file_path")?,
        ["ingested", "failed", "on_disk"].map(|s| Some(s.to_string())),
    );
    Ok(())
}

/// A producer can give one of its files the name that BIDS has for the description of a dataset. If
/// it cannot be read, that is no reason to end the run, as it is for the dataset's own.
#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_file_named_like_a_description_is_skipped() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    let description = "01/rest_LR/dataset_description.json";
    write(dir.path(), description, b"{}");
    let file = dir.path().join(description);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))?;
    if std::fs::File::open(&file).is_ok() {
        // Permissions do not bind this user (root), so the file is not unreadable after all.
        return Ok(());
    }

    let db = BidsDb::new(":memory:")?;
    index_into(&db, dir.path(), &[(MOTION, "1 0 0 0 0 0\n")]).await?;

    assert_eq!(count(&db, "file_registry")?, 2);
    assert_eq!(count(&db, "scanner_motion")?, 1);
    Ok(())
}

/// Read as BIDS names, the first two images have no entities and the same suffix, so each would
/// inherit from the `.json` of the other.
#[tokio::test]
async fn an_image_has_the_metadata_of_its_own_json_only() -> anyhow::Result<()> {
    let db = index(&[
        ("01/scans/rest_AP_bold.nii.gz", ""),
        ("01/scans/rest_AP_bold.json", r#"{"RepetitionTime": 0.8}"#),
        ("01/scans/story_AP_bold.nii.gz", ""),
        ("01/scans/story_AP_bold.json", r#"{"EchoTime": 0.037}"#),
        ("01/scans/plain_AP_bold.nii.gz", ""),
    ])
    .await?;

    assert_eq!(
        column(
            &db,
            "SELECT concat_ws(' ', f.file_path, 'TR', RepetitionTime, 'TE', EchoTime) \
             FROM sidecars s JOIN file_registry f USING (file_id) ORDER BY ALL"
        )?,
        [
            Some("01/scans/rest_AP_bold.nii.gz TR 0.8 TE".to_string()),
            Some("01/scans/story_AP_bold.nii.gz TR TE 0.037".to_string()),
        ]
    );
    Ok(())
}

/// Whatever that `.json` means by `file_id`, it is not the key of the image's row.
#[tokio::test]
async fn a_json_does_not_choose_the_id_of_its_images_row() -> anyhow::Result<()> {
    let db = index(&[
        ("01/scans/rest_AP_bold.nii.gz", ""),
        (
            "01/scans/rest_AP_bold.json",
            r#"{"RepetitionTime": 0.8, "file_id": 7}"#,
        ),
    ])
    .await?;

    assert_eq!(
        column(
            &db,
            "SELECT concat_ws(' ', f.file_path, RepetitionTime, other_data) \
             FROM sidecars s JOIN file_registry f USING (file_id)"
        )?,
        [Some(
            r#"01/scans/rest_AP_bold.nii.gz 0.8 {"file_id":7}"#.to_string()
        )]
    );
    Ok(())
}

/// The `.json` itself is in the registry with its concepts, and like that of a BIDS dataset it has
/// no status: it was neither read into a table of its own nor left unread.
#[tokio::test]
async fn a_json_is_registered_as_a_bids_sidecar_is() -> anyhow::Result<()> {
    let db = index(&[
        ("01/rest_LR/image.v1.nii.gz", ""),
        ("01/rest_LR/image.v1.json", r#"{"RepetitionTime": 0.8}"#),
    ])
    .await?;

    assert_eq!(
        column(
            &db,
            "SELECT concat_ws(' ', sub, task, dir, suffix, extension, status IS NULL) \
             FROM all_files WHERE file_path LIKE '%.json'"
        )?,
        [Some("01 rest LR bold .json true".to_string())]
    );
    Ok(())
}

/// A field that BIDS defines in two senses is stored in the one its file uses. For these files the
/// term map knows which that is, and the name does not.
#[tokio::test]
async fn a_field_has_the_sense_of_the_projected_concepts() -> anyhow::Result<()> {
    let db = index(&[
        ("01/scans/phase.nii.gz", ""),
        ("01/scans/phase.json", r#"{"EchoTime": 0.005}"#),
    ])
    .await?;

    assert_eq!(
        column(
            &db,
            "SELECT concat_ws(' ', EchoTime IS NULL, EchoTime__fmap) FROM sidecars"
        )?,
        [Some("true 0.005".to_string())]
    );
    Ok(())
}

/// So is a policy for undeclared fields that covers some files only: it goes by the projected
/// suffix.
#[tokio::test]
async fn a_scoped_policy_goes_by_the_projected_concepts() -> anyhow::Result<()> {
    let mut adapter = scanner();
    adapter.ingestion.as_mut().unwrap()["tables"]["sidecars"] = json!({
        "undeclaredWhen": [{ "selectors": ["suffix == \"phase1\""], "undeclared": "catalog" }]
    });
    let dir = tempfile::tempdir()?;
    for (path, content) in [
        ("01/scans/phase.nii.gz", ""),
        (
            "01/scans/phase.json",
            r#"{"EchoTime": 0.005, "LabNote": "a"}"#,
        ),
        ("01/scans/diffusion.nii.gz", ""),
        (
            "01/scans/diffusion.json",
            r#"{"EchoTime": 0.09, "LabNote": "b"}"#,
        ),
    ] {
        write(dir.path(), path, content.as_bytes());
    }
    let db = BidsDb::new(":memory:")?;

    ingest_with_documents_into(&db, dir.path(), &[adapter], None, &[]).await?;

    assert_eq!(
        column(
            &db,
            "SELECT concat(f.file_path, ' ', s.other_data) \
             FROM sidecars s JOIN file_registry f USING (file_id) ORDER BY ALL"
        )?,
        [
            Some(r#"01/scans/diffusion.nii.gz {"LabNote":"b"}"#.to_string()),
            Some("01/scans/phase.nii.gz ".to_string()),
        ]
    );
    Ok(())
}

const TIMING: &str = "01/story_LR/timing/go.txt";
const MOTION: &str = "01/story_LR/motion.txt";
/// One volume of what the `hcp_confounds` reader reads.
const ONE_VOLUME: &str = "1 0 0 0 0 0 0 0 0 0 0 0\n";

/// Two runs with a file of each kind.
const TWO_RUNS: [(&str, &str); 9] = [
    (TIMING, "10 2 1\n"),
    (MOTION, ONE_VOLUME),
    ("01/story_LR/image.v1.nii.gz", ""),
    ("01/story_LR/reference.nii.gz", ""),
    ("01/story_LR/report.txt", ""),
    ("01/story_RL/timing/go.txt", "11 2 1\n"),
    ("01/story_RL/motion.txt", ONE_VOLUME),
    ("01/story_RL/image.v1.nii.gz", ""),
    ("01/scans/other_LR_bold.nii.gz", ""),
];

/// A file is about the images of its own run, whether it lies beside them or deeper. Which kinds
/// of image it can be about is up to the association: BIDS lets any have events, and the overlay
/// says that head motion is a BOLD image's.
#[rstest]
#[case::events(
    TIMING,
    &["events: 01/story_LR/image.v1.nii.gz", "events: 01/story_LR/reference.nii.gz"],
)]
#[case::motion(MOTION, &["scanner_motion: 01/story_LR/image.v1.nii.gz"])]
#[tokio::test]
async fn a_file_is_linked_to_the_images_of_its_run(
    #[case] path: &str,
    #[case] images: &[&str],
) -> anyhow::Result<()> {
    let db = index(&TWO_RUNS).await?;

    assert_eq!(images_of(&db, path)?, images);
    Ok(())
}

/// Where a run has its files twice, each copy goes with the image beside it. A producer that keeps
/// raw and processed files of a run gives both the same labels, so only the folder tells which
/// belong together.
#[tokio::test]
async fn a_file_is_linked_to_the_nearest_images_only() -> anyhow::Result<()> {
    let db = index(&[
        (MOTION, ONE_VOLUME),
        ("01/story_LR/image.v1.nii.gz", ""),
        ("01/story_LR/copy/motion.txt", ONE_VOLUME),
        ("01/story_LR/copy/image.v1.nii.gz", ""),
    ])
    .await?;

    assert_eq!(
        images_of(&db, MOTION)?,
        ["scanner_motion: 01/story_LR/image.v1.nii.gz"]
    );
    assert_eq!(
        images_of(&db, "01/story_LR/copy/motion.txt")?,
        ["scanner_motion: 01/story_LR/copy/image.v1.nii.gz"]
    );
    Ok(())
}

/// What the links are for: rows by the volume of the image that they describe.
#[tokio::test]
async fn a_describing_view_lists_projected_files() -> anyhow::Result<()> {
    let db = index(&TWO_RUNS).await?;

    assert_eq!(
        column(
            &db,
            "SELECT concat_ws(' ', f.file_path, v.volume_idx, v.trans_x) \
             FROM scanner_volumes v JOIN file_registry f USING (file_id) ORDER BY ALL"
        )?,
        [
            Some("01/story_LR/image.v1.nii.gz 0 1.0".to_string()),
            Some("01/story_RL/image.v1.nii.gz 0 1.0".to_string()),
        ]
    );
    Ok(())
}

/// An image that lacks a label of the file is not one the file is about, and there may be none.
#[tokio::test]
async fn a_file_without_an_image_of_its_run_is_linked_to_nothing() -> anyhow::Result<()> {
    let db = index(&[
        (TIMING, "10 2 1\n"),
        ("01/story_RL/image.v1.nii.gz", ""),
        ("01/scans/other_LR_bold.nii.gz", ""),
    ])
    .await?;

    assert_eq!(count(&db, "events")?, 1, "its rows are there all the same");
    assert_eq!(count(&db, "file_associations")?, 0);
    Ok(())
}

/// The columns a reader leaves out of its rows are recorded by name, as those of a TSV are.
#[tokio::test]
async fn the_columns_a_reader_skips_are_cataloged() -> anyhow::Result<()> {
    let db = index(&[(MOTION, ONE_VOLUME)]).await?;

    assert_eq!(
        column(
            &db,
            "SELECT DISTINCT name FROM tabular_undeclared_columns \
             WHERE table_name = 'scanner_motion' AND name LIKE 'trans%' ORDER BY name"
        )?,
        [
            "trans_x_derivative1",
            "trans_y_derivative1",
            "trans_z_derivative1"
        ]
        .map(|s| Some(s.to_string())),
    );
    Ok(())
}

/// That record is also how a later run knows the table of an adapter it was not given. The run
/// cannot read these files, so none of their rows stay.
#[tokio::test]
async fn a_run_without_the_adapter_clears_its_table() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = BidsDb::new(":memory:")?;
    index_into(&db, dir.path(), &[(MOTION, ONE_VOLUME)]).await?;
    assert_eq!(count(&db, "scanner_motion")?, 1);
    let another = Adapter {
        name: "another".to_string(),
        term_map: Some(json!({
            "BIDSVersion": "1.11.1",
            "BIDSMapVersion": "0.1.0",
            "Mappings": [{ "Template": r"another/(?P<subject>[0-9]+)" }]
        })),
        ..Adapter::default()
    };

    ingest_with_documents_into(&db, dir.path(), &[another], Some("study"), &[]).await?;

    assert_eq!(count(&db, "scanner_motion")?, 0);
    Ok(())
}

/// A reader's rows go to the columns they are for, also where the catalog's table has them in
/// another order. The run that made the table may have had an overlay with a column of its own.
#[tokio::test]
async fn reader_rows_do_not_depend_on_the_column_order_of_the_catalog() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = BidsDb::new(":memory:")?;
    let mut lab = scanner();
    lab.name = "lab".to_string();
    lab.overlay.as_mut().unwrap()["objects"]["columns"]["lab_score"] = json!({
        "name": "lab_score",
        "display_name": "Lab score",
        "description": "A score only this lab records.\n",
        "type": "number"
    });
    lab.overlay.as_mut().unwrap()["rules"]["tabular_data"]["scanner"]["events"] = json!({
        "selectors": ["suffix == \"events\""],
        "columns": { "lab_score": "optional" },
        "additional_columns": "allowed"
    });
    ingest_with_documents_into(&db, dir.path(), &[lab], Some("lab"), &[]).await?;

    index_into(&db, dir.path(), &[(TIMING, "10 2 1\n")]).await?;

    assert_eq!(
        column(
            &db,
            "SELECT concat_ws(' ', onset, duration, trial_type, lab_score, other_data) FROM events"
        )?,
        [Some(r#"10.0 2.0 go {"weight":1.0}"#.to_string())]
    );
    Ok(())
}
