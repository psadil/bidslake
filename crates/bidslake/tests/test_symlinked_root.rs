//! A dataset whose files are symlinks into a content store — the shape DataLad and
//! git-annex produce — must ingest exactly as if the files were real, including when
//! some links are broken (annexed content that was never fetched).
//!
//! This pins the path handling the tabular ingest depends on. `read_csv_source` hands
//! DuckDB `canonical_root.join(rel_path)` rather than resolving each file's own
//! symlink, so these datasets are the case where the two could differ: the resolved
//! path would point into the store, the joined one stays inside the dataset. Reading
//! through a symlink yields the same bytes, and `filename=true` echoes back whatever
//! path was passed — but the batched ingest joins its rows on that echoed path, so a
//! mismatch there would silently drop every row rather than fail loudly.

mod common;

use bidslake::db::BidsDb;
use common::{count, count_data_files, ingest, texts, write};
use rstest::rstest;
use std::fs;
use std::os::unix::fs as unix_fs;
use std::process::Command;

/// Build a dataset of symlinks into a sibling content store, with one broken link.
fn write_annexed_dataset(root: &std::path::Path) -> std::io::Result<()> {
    let store = root.join("store");
    let ds = root.join("ds");
    fs::create_dir_all(&store)?;
    fs::create_dir_all(ds.join("sub-01/func"))?;
    fs::create_dir_all(ds.join("sub-01/anat"))?;

    // dataset_description.json is a real file, as it is under git rather than annex.
    fs::write(
        ds.join("dataset_description.json"),
        r#"{"Name": "annexed", "BIDSVersion": "1.8.0"}"#,
    )?;

    // Annexed content lives in the store; the dataset holds links to it.
    fs::write(
        store.join("events"),
        "onset\tduration\n0.0\t1.0\n2.0\t1.0\n",
    )?;
    fs::write(store.join("sidecar"), r#"{"RepetitionTime": 2.0}"#)?;
    fs::write(store.join("bold"), "not really nifti")?;

    unix_fs::symlink(
        store.join("events"),
        ds.join("sub-01/func/sub-01_task-rest_events.tsv"),
    )?;
    unix_fs::symlink(
        store.join("sidecar"),
        ds.join("sub-01/func/sub-01_task-rest_bold.json"),
    )?;
    unix_fs::symlink(
        store.join("bold"),
        ds.join("sub-01/func/sub-01_task-rest_bold.nii.gz"),
    )?;
    // Annexed but never fetched: the link dangles.
    unix_fs::symlink(
        store.join("absent"),
        ds.join("sub-01/anat/sub-01_T1w.nii.gz"),
    )?;
    Ok(())
}

#[tokio::test]
async fn symlinked_dataset_ingests_like_a_real_one() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    write_annexed_dataset(tmp.path())?;
    let db = ingest(tmp.path().join("ds")).await?;

    // Both data files are registered, the broken link included — the walk classifies
    // from the link itself, so a dangling target is still a file.
    assert_eq!(
        count_data_files(&db)?,
        2,
        "both data files should reach the registry"
    );

    // The TSV was read through its symlink, and the batched ingest's join on the
    // echoed `filename` matched — otherwise the rows would be silently absent.
    assert_eq!(
        count(&db, "events")?,
        2,
        "events rows should survive the symlinked path"
    );

    // Inheritance picked up the sidecar through its symlink too.
    let tr: Option<f64> = db.conn.query_row(
        "SELECT RepetitionTime FROM sidecars JOIN all_files USING (file_id) WHERE file_path LIKE '%_bold.nii.gz'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(tr, Some(2.0), "sidecar metadata should be inherited");

    Ok(())
}

/// A table that was never fetched has rows that the catalog lacks, so its status and a warning say
/// that it could not be read. An empty one lacks nothing.
#[test]
fn a_table_whose_link_is_broken_is_reported_as_failed() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let ds = tmp.path().join("ds");
    let never_fetched = [
        "participants.tsv",
        "sessions.tsv",
        "sub-01/func/sub-01_task-rest_events.tsv",
        "sub-01/motion/sub-01_task-walk_tracksys-imu_motion.tsv",
        "sub-01/sub-01_scans.tsv",
    ];
    let channels = "sub-01/motion/sub-01_task-walk_tracksys-imu_channels.tsv";
    write(&ds, channels, b"name\nacc_x\n");
    write(&ds, "sub-01/func/sub-01_task-go_events.tsv", b"");
    for table in never_fetched {
        unix_fs::symlink(ds.join("absent"), ds.join(table))?;
    }
    let catalog = tmp.path().join("catalog.duckdb");

    let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
        .args(["index", "--input"])
        .arg(&ds)
        .arg("--output")
        .arg(&catalog)
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let db = BidsDb::new(&catalog.to_string_lossy())?;
    let failed = "SELECT file_path FROM file_registry WHERE status = 'failed' ORDER BY file_path";
    assert_eq!(texts(&db, failed)?, never_fetched);
    for table in never_fetched {
        assert!(
            stderr.contains(table),
            "nothing about {table} in:\n{stderr}"
        );
    }
    Ok(())
}

/// The walk does not follow a link to a folder, so none of the files in it are cataloged. Its name
/// still says which datatype the tables above it can be about. With two that both have such a table,
/// nothing tells which of them it is, so its rows go to neither.
#[rstest]
#[case::the_only_datatype("eeg", 1)]
#[case::beside_another("meg", 0)]
#[tokio::test]
async fn a_linked_datatype_folder_counts_for_the_tables_above_it(
    #[case] linked: &str,
    #[case] eeg_channels: i64,
) -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let store = tmp.path().join("store");
    let ds = tmp.path().join("ds");
    fs::create_dir_all(&store)?;
    fs::create_dir_all(ds.join("sub-01"))?;
    unix_fs::symlink(&store, ds.join("sub-01").join(linked))?;
    if linked != "eeg" {
        fs::create_dir_all(ds.join("sub-01/eeg"))?;
        fs::write(ds.join("sub-01/eeg/sub-01_task-rest_eeg.edf"), "")?;
    }
    fs::write(
        ds.join("dataset_description.json"),
        r#"{"Name": "linked", "BIDSVersion": "1.10.0"}"#,
    )?;
    fs::write(
        ds.join("sub-01/sub-01_task-rest_channels.tsv"),
        "name\ttype\tunits\nCz\tEEG\tuV\n",
    )?;

    let db = ingest(&ds).await?;

    assert_eq!(count(&db, "eeg_channels")?, eeg_channels);
    Ok(())
}
