//! What an adapter says its `desc` labels mean, in the table of BIDS's `descriptions.tsv`.
//!
//! A dataset explains its own labels in that file. One that needs an adapter has no such file, and
//! its labels come from the adapter's term map, so the adapter explains them. The rows are about a
//! dataset and come from none of its files.

mod common;

use bidslake::db::BidsDb;
use common::{Adapter, ingest_into, ingest_with_documents_into, write};
use serde_json::json;
use std::path::Path;

/// An adapter for files called `<subject>_<label>.nii.gz`, where the label becomes the `desc`.
/// Those under `scratch/` are ignored.
fn adapter(name: &str, descriptions: Option<&str>) -> Adapter {
    Adapter {
        name: name.to_string(),
        overlay: None,
        term_map: Some(json!({
            "BIDSVersion": "1.11.1",
            "BIDSMapVersion": "0.1.0",
            "Mappings": [{
                "Template": r"(?:scratch/)?(?P<subject>[0-9]+)_(?P<desc>[a-z]+)\.nii\.gz",
                "Concepts": { "datatype": "anat", "suffix": "T1w" }
            }]
        })),
        ingestion: Some(json!({
            "IngestionSchemaVersion": "0.1.0",
            "rules": [
                { "selectors": ["match(path, \"^/scratch/\")"], "disposition": "ignore" },
                { "selectors": ["datatype == \"anat\""], "disposition": "catalog" }
            ]
        })),
        descriptions: descriptions.map(str::to_string),
    }
}

/// One that explains `clean`, `raw` and `spare`.
fn explaining() -> Adapter {
    let descriptions = "desc_id\tdescription\n\
                        desc-clean\tCleaned\n\
                        desc-raw\tAs scanned\n\
                        desc-spare\tNever used\n";
    adapter("explaining", Some(descriptions))
}

/// Index `root` as part of the dataset `study`.
async fn index(db: &BidsDb, root: &Path, adapter: &Adapter) -> anyhow::Result<()> {
    ingest_with_documents_into(db, root, std::slice::from_ref(adapter), Some("study"), &[]).await
}

/// Every description in the catalog, as `<dataset> <label>: <meaning>`, with `(file)` after one that
/// a file of the dataset gives.
fn descriptions(db: &BidsDb) -> anyhow::Result<Vec<String>> {
    Ok(db
        .conn
        .prepare(
            "SELECT concat(dataset_id, ' ', desc_id, ': ', description, \
                           CASE WHEN file_id IS NOT NULL THEN ' (file)' END) \
             FROM descriptions ORDER BY ALL",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// Only what is needed to read the catalog: neither the label that no file has, nor the one whose
/// only file was ignored.
#[tokio::test]
async fn the_labels_in_the_catalog_are_explained() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write(dir.path(), "01_clean.nii.gz", b"");
    write(dir.path(), "02_clean.nii.gz", b"");
    write(dir.path(), "scratch/01_raw.nii.gz", b"");
    let db = BidsDb::new(":memory:")?;

    index(&db, dir.path(), &explaining()).await?;

    assert_eq!(descriptions(&db)?, ["study desc-clean: Cleaned"]);
    Ok(())
}

/// The join that the table is for.
#[tokio::test]
async fn a_file_finds_what_its_label_means() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write(dir.path(), "01_raw.nii.gz", b"");
    let db = BidsDb::new(":memory:")?;
    index(&db, dir.path(), &explaining()).await?;

    let meaning: String = db.conn.query_row(
        "SELECT d.description FROM all_files f JOIN descriptions d \
         ON d.dataset_id = f.dataset_id AND d.desc_id = 'desc-' || f.\"desc\"",
        [],
        |r| r.get(0),
    )?;

    assert_eq!(meaning, "As scanned");
    Ok(())
}

/// A second run leaves one row for a label that files still have, and none for one that no file has
/// any more.
#[tokio::test]
async fn indexing_again_brings_the_descriptions_up_to_date() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write(dir.path(), "01_clean.nii.gz", b"");
    write(dir.path(), "01_raw.nii.gz", b"");
    let db = BidsDb::new(":memory:")?;
    index(&db, dir.path(), &explaining()).await?;

    std::fs::remove_file(dir.path().join("01_raw.nii.gz"))?;
    index(&db, dir.path(), &explaining()).await?;

    assert_eq!(descriptions(&db)?, ["study desc-clean: Cleaned"]);
    Ok(())
}

/// Without the adapter that explained a label, a run cannot say what the label means.
#[tokio::test]
async fn a_run_without_the_adapter_removes_its_descriptions() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write(dir.path(), "01_clean.nii.gz", b"");
    let db = BidsDb::new(":memory:")?;
    index(&db, dir.path(), &explaining()).await?;

    index(&db, dir.path(), &adapter("silent", None)).await?;

    assert!(descriptions(&db)?.is_empty());
    Ok(())
}

/// A dataset may have several roots, and a run sees the files of one. What the files of another
/// need stays.
#[tokio::test]
async fn the_labels_of_another_root_stay_explained() -> anyhow::Result<()> {
    let (first, second) = (tempfile::tempdir()?, tempfile::tempdir()?);
    write(first.path(), "01_clean.nii.gz", b"");
    write(second.path(), "02_raw.nii.gz", b"");
    let db = BidsDb::new(":memory:")?;
    index(&db, first.path(), &explaining()).await?;
    index(&db, second.path(), &explaining()).await?;

    std::fs::rename(
        second.path().join("02_raw.nii.gz"),
        second.path().join("02_spare.nii.gz"),
    )?;
    index(&db, second.path(), &explaining()).await?;

    assert_eq!(
        descriptions(&db)?,
        ["study desc-clean: Cleaned", "study desc-spare: Never used"]
    );
    Ok(())
}

/// What a dataset itself says about a label is a row beside the adapter's, and says which dataset
/// it is about in the same way.
#[tokio::test]
async fn the_datasets_own_descriptions_have_its_id_too() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write(dir.path(), "01_clean.nii.gz", b"");
    write(
        dir.path(),
        "descriptions.tsv",
        b"desc_id\tdescription\ndesc-ours\tA label of ours\n",
    );
    let db = BidsDb::new(":memory:")?;

    index(&db, dir.path(), &explaining()).await?;
    index(&db, dir.path(), &explaining()).await?;

    assert_eq!(
        descriptions(&db)?,
        [
            "study desc-clean: Cleaned",
            "study desc-ours: A label of ours (file)"
        ]
    );
    Ok(())
}

/// A catalog from before `descriptions` had a `dataset_id` gets one, filled in for the rows that
/// are there.
#[tokio::test]
async fn an_older_catalog_gains_the_dataset_id() -> anyhow::Result<()> {
    let (old, new) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let ours = b"desc_id\tdescription\ndesc-ours\tA label of ours\n";
    write(old.path(), "descriptions.tsv", ours);
    let db = BidsDb::new(":memory:")?;
    ingest_into(&db, old.path(), "old").await?;
    db.conn
        .execute("ALTER TABLE descriptions DROP COLUMN dataset_id", [])?;

    ingest_into(&db, new.path(), "new").await?;

    assert_eq!(
        descriptions(&db)?,
        ["old desc-ours: A label of ours (file)"]
    );
    Ok(())
}
