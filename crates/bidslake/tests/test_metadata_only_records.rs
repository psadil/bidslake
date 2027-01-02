//! Metadata-only records: JSON sidecars whose data file the dataset never ships.
//!
//! MRIQC is the canonical case — it publishes its image-quality metrics as
//! `sub-…_T1w.json` and writes no `.nii.gz` at all. Because `sidecars` rows are keyed by
//! the data file a sidecar describes, such a sidecar used to be collected and then
//! silently dropped, so every IQM disappeared from the catalog. These tests pin the fix
//! (the JSON becomes the record) *and* its limits: an inheritance template must never be
//! promoted, and an ordinary dataset must be untouched.
//!
//! A JSON file that BIDS links others to, such as a `coordsystem.json`, is no data file's sidecar
//! either. It is a record too, and its name alone says so.

mod common;

use bidslake::schema::{AppliedOverlay, Schema};
use common::{count, count_data_files, ingest, ingest_with_schema, texts, write};
use rstest::rstest;
use std::fs;
use std::path::Path;

fn mriqc_overlay() -> AppliedOverlay {
    AppliedOverlay {
        source: "mriqc".to_string(),
        content: bids_schema::overlay::bundled_overlay("mriqc").expect("bundled mriqc overlay"),
    }
}

/// An MRIQC-shaped tree: IQM sidecars only, no imaging data anywhere.
fn write_mriqc_tree(root: &Path) {
    let anat = root.join("sub-01/anat");
    let func = root.join("sub-01/func");
    fs::create_dir_all(&anat).unwrap();
    fs::create_dir_all(&func).unwrap();

    fs::write(
        root.join("dataset_description.json"),
        r#"{"Name":"MRIQC test","BIDSVersion":"1.11.1","DatasetType":"derivative","GeneratedBy":[{"Name":"MRIQC","Version":"23.1.0"}]}"#,
    )
    .unwrap();

    // Anatomical IQMs — note: no sub-01_T1w.nii.gz is ever written.
    fs::write(
        anat.join("sub-01_T1w.json"),
        r#"{"cjv":0.273,"cnr":4.42,"efc":0.76,"snr_total":10.81}"#,
    )
    .unwrap();
    // Functional IQMs, including the motion metric.
    fs::write(
        func.join("sub-01_task-rest_bold.json"),
        r#"{"fd_mean":0.114,"tsnr":64.9,"gcor":0.018}"#,
    )
    .unwrap();
}

#[tokio::test]
async fn mriqc_iqm_sidecars_become_records() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_mriqc_tree(dir.path());

    let schema = Schema::load_with_overlays(None, &[mriqc_overlay()])?;
    let db = ingest_with_schema(dir.path(), schema).await?;

    // Each IQM sidecar is now a record in its own right: a registry row counted as a data
    // file (which the sidecars FK requires) and a sidecars row carrying its metrics.
    assert_eq!(
        count_data_files(&db)?,
        2,
        "both IQM sidecars became records"
    );
    assert_eq!(count(&db, "sidecars")?, 2);

    // The overlay's typed IQM columns are populated — this is what was lost before.
    let (cjv, cnr): (f64, f64) = db.conn.query_row(
        "SELECT cjv, cnr FROM sidecars JOIN all_files USING (file_id) WHERE file_path LIKE '%T1w.json'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(cjv, 0.273);
    assert_eq!(cnr, 4.42);

    let fd_mean: f64 = db.conn.query_row(
        "SELECT fd_mean FROM sidecars JOIN all_files USING (file_id) WHERE file_path LIKE '%bold.json'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(fd_mean, 0.114);

    // The record is queryable by BIDS concept, so a consumer can ask for
    // "the bold IQMs of sub-01" rather than parsing paths.
    let (sub, datatype, suffix, extension): (String, String, String, String) = db.conn.query_row(
        "SELECT sub, datatype, suffix, extension FROM all_files WHERE file_path LIKE '%bold.json'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    assert_eq!((sub.as_str(), datatype.as_str()), ("01", "func"));
    assert_eq!((suffix.as_str(), extension.as_str()), ("bold", ".json"));
    Ok(())
}

/// The recordings below a `coordsystem.json` are linked to it from any folder that BIDS lets it lie
/// in, so the coordinate system has to be found from each.
#[rstest]
#[case::beside_the_recording("sub-01/ses-1/eeg/sub-01_ses-1_coordsystem.json")]
#[case::of_the_session("sub-01/ses-1/sub-01_ses-1_coordsystem.json")]
#[case::of_the_subject("sub-01/sub-01_coordsystem.json")]
#[case::of_the_dataset("coordsystem.json")]
#[tokio::test]
async fn a_linked_coordinate_system_is_a_record(#[case] path: &str) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write(
        dir.path(),
        "sub-01/ses-1/eeg/sub-01_ses-1_task-rest_eeg.edf",
        b"",
    );
    write(
        dir.path(),
        path,
        br#"{"EEGCoordinateSystem": "CapTrak", "EEGCoordinateUnits": "mm"}"#,
    );

    let db = ingest(dir.path()).await?;

    assert_eq!(
        texts(
            &db,
            "SELECT concat_ws(' ', target_file_path, EEGCoordinateSystem, EEGCoordinateUnits) \
             FROM file_associations JOIN sidecars ON sidecars.file_id = target_file_id"
        )?,
        [format!("{path} CapTrak mm")]
    );
    Ok(())
}

/// Only the nearest one is linked. So its row has to say what the ones above it say, too.
#[tokio::test]
async fn a_linked_coordinate_system_inherits_from_the_one_above() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write(
        dir.path(),
        "coordsystem.json",
        br#"{"EEGCoordinateSystem": "Other", "EEGCoordinateUnits": "mm"}"#,
    );
    write(
        dir.path(),
        "sub-01/sub-01_coordsystem.json",
        br#"{"EEGCoordinateSystem": "CapTrak"}"#,
    );

    let db = ingest(dir.path()).await?;

    assert_eq!(
        texts(
            &db,
            "SELECT concat_ws(' ', file_path, EEGCoordinateSystem, EEGCoordinateUnits) \
             FROM sidecars JOIN file_registry USING (file_id) ORDER BY file_path"
        )?,
        [
            "coordsystem.json Other mm",
            "sub-01/sub-01_coordsystem.json CapTrak mm"
        ]
    );
    Ok(())
}

/// Which files those are is BIDS's to say. An atlas is described in a file of its own as well.
#[tokio::test]
async fn a_linked_atlas_description_is_a_record() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    // The dot in the folder's name is not where the extension of a file in it starts.
    let atlases = dir.path().join("derivatives/atlases-1.0");
    write(&atlases, "tpl-X/anat/tpl-X_atlas-A_dseg.nii.gz", b"");
    write(
        &atlases,
        "atlas-A_description.json",
        br#"{"Name": "A", "License": "CC0"}"#,
    );

    let db = ingest(dir.path()).await?;

    assert_eq!(
        texts(
            &db,
            "SELECT concat_ws(' ', target_file_path, Name, License) \
             FROM file_associations JOIN sidecars ON sidecars.file_id = target_file_id"
        )?,
        ["derivatives/atlases-1.0/atlas-A_description.json A CC0"]
    );
    Ok(())
}

/// An inheritance template describes files *elsewhere*; promoting it would invent a
/// record for a file that does not exist. Only file-level sidecars (in a datatype
/// directory, naming a subject) qualify.
#[tokio::test]
async fn inheritance_templates_are_not_promoted() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let func = dir.path().join("sub-01/func");
    fs::create_dir_all(&func).unwrap();
    fs::write(
        dir.path().join("dataset_description.json"),
        r#"{"Name":"templates","BIDSVersion":"1.11.1"}"#,
    )
    .unwrap();
    // Dataset-level template: no subject, not in a datatype directory.
    fs::write(
        dir.path().join("task-rest_bold.json"),
        r#"{"RepetitionTime":2.0}"#,
    )
    .unwrap();
    // Subject-level template: names a subject, but sits above the datatype directory.
    fs::write(
        dir.path().join("sub-01/sub-01_task-rest_bold.json"),
        r#"{"EchoTime":0.03}"#,
    )
    .unwrap();

    let db = ingest(dir.path()).await?;
    assert_eq!(
        count_data_files(&db)?,
        0,
        "templates describe files elsewhere and must not become records"
    );
    Ok(())
}

/// The ordinary case must be untouched: when the data file *is* shipped, its sidecar
/// describes it and only the data file is a record.
#[tokio::test]
async fn sidecars_with_their_data_file_are_not_promoted() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let func = dir.path().join("sub-01/func");
    fs::create_dir_all(&func).unwrap();
    fs::write(
        dir.path().join("dataset_description.json"),
        r#"{"Name":"normal","BIDSVersion":"1.11.1"}"#,
    )
    .unwrap();
    fs::write(func.join("sub-01_task-rest_bold.nii.gz"), b"").unwrap();
    fs::write(
        func.join("sub-01_task-rest_bold.json"),
        r#"{"RepetitionTime":2.0}"#,
    )
    .unwrap();

    let db = ingest(dir.path()).await?;
    assert_eq!(count_data_files(&db)?, 1, "only the .nii.gz is a record");
    // The record is the file that owns the `sidecars` row — the image, never the `.json`
    // (whose metrics are stored against the image's id).
    let path: String = db.conn.query_row(
        "SELECT file_path FROM all_files JOIN sidecars USING (file_id)",
        [],
        |r| r.get(0),
    )?;
    assert!(path.ends_with(".nii.gz"), "got {path}");
    Ok(())
}
