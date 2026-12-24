//! Event associations, root_uri reconstruction, and sidecar deduplication —
//! exercised against a real bids-examples dataset (ds001).

mod common;

use anyhow::Result;
use common::{bids_example, ingest};

/// Every ds001 bold resolves the `_events.tsv` sitting beside it.
///
/// `file_associations` is unconditional static DDL created before the parser opens a file, so
/// asking `information_schema` whether the table exists was decided before ds001 was read and
/// would have held for an empty directory. What the table is for is the resolved edge.
#[tokio::test]
async fn every_ds001_bold_resolves_its_events_sibling() -> Result<()> {
    let db = ingest(bids_example("ds001")).await?;

    let (bolds, resolved, mismatched): (i64, i64, i64) = db.conn.query_row(
        "SELECT (SELECT COUNT(*) FROM all_files WHERE extension='.nii.gz' AND suffix='bold'), \
                (SELECT COUNT(*) FROM file_associations a \
                   JOIN all_files f ON f.file_id = a.source_file_id \
                  WHERE f.suffix='bold' AND a.association_type='events' \
                    AND a.target_file_id IS NOT NULL), \
                (SELECT COUNT(*) FROM file_associations a \
                   JOIN all_files f ON f.file_id = a.source_file_id \
                  WHERE f.suffix='bold' AND a.association_type='events' \
                    AND a.target_file_path <> replace(f.file_path, '_bold.nii.gz', '_events.tsv'))",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(bolds, 48, "ds001 ships 16 subjects x 3 runs of bold");
    assert_eq!(
        resolved, bolds,
        "every bold resolves its sibling events.tsv"
    );
    assert_eq!(
        mismatched, 0,
        "and resolves it to the sibling, not some other tsv"
    );
    Ok(())
}

#[tokio::test]
async fn test_root_uri_path_reconstruction() -> Result<()> {
    let db = ingest(bids_example("ds001")).await?;

    let root_uri: Option<String> =
        db.conn
            .query_row("SELECT root_uri FROM dataset_roots", [], |r| r.get(0))?;

    let uri = root_uri.expect("root_uri should be populated");
    assert!(
        uri.starts_with("file://"),
        "local paths should use file:// URI scheme, got {uri}"
    );
    assert!(
        uri.contains("ds001"),
        "root_uri should contain dataset path: {uri}"
    );
    Ok(())
}

#[tokio::test]
async fn test_sidecar_deduplication() -> Result<()> {
    let db = ingest(bids_example("ds001")).await?;

    // Known BIDS metadata fields have dedicated columns and must not also appear
    // in the other_data overflow column.
    let rows: Vec<Option<String>> = db
        .conn
        .prepare("SELECT other_data::VARCHAR FROM sidecars")?
        .query_map([], |r| r.get::<_, Option<String>>(0))?
        .collect::<Result<_, _>>()?;

    assert!(!rows.is_empty(), "ds001 should produce sidecars");

    for other_data in rows.into_iter().flatten() {
        let data: serde_json::Value = serde_json::from_str(&other_data)?;
        let obj = data.as_object().expect("other_data should be an object");
        for dedicated in ["RepetitionTime", "EchoTime", "FlipAngle"] {
            assert!(
                !obj.contains_key(dedicated),
                "{dedicated} should be in its dedicated column, not other_data"
            );
        }
    }
    Ok(())
}

/// DuckDB folds identifier case, so `sidecars` cannot carry two columns whose
/// names differ only in case. BIDS declares exactly one such pair, and since BIDS
/// 1.11.2 one is the deprecated spelling of the other: `MiscChannelCount` is the
/// field in every sidecar that has it, and `MISCChannelCount` — what EEG and motion
/// sidecars were told to use until then — its deprecated alias
/// (bids-standard/bids-specification#2393).
///
/// So the column takes the current name and the alias fills it. An EEG dataset
/// written to the older spelling keeps its count in the typed column rather than
/// having it demoted to `other_data`, which a table that declines to store
/// undeclared columns would turn into silent data loss.
#[tokio::test]
async fn a_deprecated_metadata_spelling_reaches_its_typed_column() -> Result<()> {
    let dir = tempfile::TempDir::new()?;
    let root = dir.path();
    std::fs::write(
        root.join("dataset_description.json"),
        r#"{"Name": "case variants", "BIDSVersion": "1.8.0"}"#,
    )?;
    let eeg = root.join("sub-01/eeg");
    std::fs::create_dir_all(&eeg)?;
    std::fs::write(eeg.join("sub-01_task-t_eeg.edf"), b"fake")?;
    // The spelling BIDS 1.11.1 recommended for EEG, deprecated since 1.11.2.
    std::fs::write(
        eeg.join("sub-01_task-t_eeg.json"),
        r#"{"MISCChannelCount": 7, "SomethingCustom": "keep me"}"#,
    )?;

    let db = ingest(root).await?;

    // Named for the current spelling, whatever DuckDB's case folding lets a query call it.
    let column: String = db.conn.query_row(
        "SELECT column_name FROM information_schema.columns
         WHERE table_name = 'sidecars' AND lower(column_name) = 'miscchannelcount'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(column, "MiscChannelCount");

    let (count, other): (Option<i64>, Option<String>) = db.conn.query_row(
        r#"SELECT "MiscChannelCount", other_data::VARCHAR FROM sidecars
           JOIN all_files USING (file_id) WHERE file_path LIKE '%_eeg.edf'"#,
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    assert_eq!(
        count,
        Some(7),
        "MISCChannelCount must land in the MiscChannelCount column it is an alias of"
    );
    let obj: serde_json::Value = serde_json::from_str(&other.unwrap_or_else(|| "{}".into()))?;
    assert!(
        obj.get("MISCChannelCount").is_none(),
        "an alias that filled its column must not also sit in other_data: {obj}"
    );
    // The genuinely custom field is untouched — this is a case fix, not a filter.
    assert_eq!(
        obj.get("SomethingCustom").and_then(|v| v.as_str()),
        Some("keep me")
    );
    Ok(())
}

/// BIDS defines `DigitizedHeadPoints` in two senses: whether an MEG recording contains head
/// points, and, in its `coordsystem.json`, which file holds them. Files spell both the same way.
/// A path sent to the first sense's column would be lost, since a `BOOLEAN` stores it as NULL and
/// `other_data` keeps no field that has a column.
#[tokio::test]
async fn each_sense_of_digitized_head_points_fills_its_own_column() -> Result<()> {
    let db = ingest(bids_example("ds000246")).await?;

    let stored: Vec<(String, Option<bool>, Option<String>)> = db
        .conn
        .prepare(
            "SELECT file_path, DigitizedHeadPoints, DigitizedHeadPoints__coordsystem
             FROM sidecars JOIN all_files USING (file_id)
             WHERE DigitizedHeadPoints IS NOT NULL
                OR DigitizedHeadPoints__coordsystem IS NOT NULL
             ORDER BY file_path",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;

    let path = "ds000246_R1.0.0/sub-0001/meg/sub-0001_headshape.pos";
    assert_eq!(
        stored,
        [
            ("sub-0001/meg/sub-0001_coordsystem.json", None, Some(path)),
            (
                "sub-0001/meg/sub-0001_task-AEF_run-01_meg.ds",
                Some(true),
                None
            ),
            (
                "sub-0001/meg/sub-0001_task-AEF_run-02_meg.ds",
                Some(true),
                None
            ),
            (
                "sub-emptyroom/meg/sub-emptyroom_task-noise_run-01_meg.ds",
                Some(false),
                None
            ),
        ]
        .map(|(file, flag, path)| (file.to_string(), flag, path.map(str::to_string)))
    );
    Ok(())
}

/// Two senses can also share a type, as `EchoTime`'s do: a number for every image, which for a
/// `phase1` or `phase2` image is when that map's echo was acquired. The value cannot say which it
/// is, so the image has to. The sidecars here sit at the dataset's root, where their own paths say
/// nothing about a fieldmap.
#[tokio::test]
async fn the_image_decides_the_sense_of_an_inherited_field() -> Result<()> {
    let dir = tempfile::TempDir::new()?;
    let root = dir.path();
    let fmap = root.join("sub-01/fmap");
    std::fs::create_dir_all(&fmap)?;
    std::fs::write(
        root.join("dataset_description.json"),
        r#"{"Name": "senses", "BIDSVersion": "1.11.1"}"#,
    )?;
    for suffix in ["phase1", "magnitude1"] {
        std::fs::write(
            root.join(format!("{suffix}.json")),
            r#"{"EchoTime": 0.00492}"#,
        )?;
        std::fs::write(fmap.join(format!("sub-01_{suffix}.nii.gz")), b"")?;
    }

    let db = ingest(root).await?;

    let stored: Vec<(String, Option<f64>, Option<f64>)> = db
        .conn
        .prepare(
            "SELECT suffix, EchoTime, EchoTime__fmap
             FROM sidecars JOIN all_files USING (file_id) ORDER BY suffix",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;

    assert_eq!(
        stored,
        [
            ("magnitude1".to_string(), Some(0.00492), None),
            ("phase1".to_string(), None, Some(0.00492)),
        ]
    );
    Ok(())
}
