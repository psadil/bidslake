//! Schema-augmentation (overlay) integration tests.
//!
//! Builds a tiny synthetic fMRIPrep-style *derivative* dataset and indexes it both
//! with and without the bundled `fmriprep` overlay, proving the overlay is
//! load-bearing: with it, a `desc-confounds_timeseries.tsv` becomes a first-class
//! typed table and the pipeline's non-BIDS `from`/`to`/`mode` transform entities are
//! parsed; without it, the confounds file is recorded `skipped` and no such table
//! exists.

mod common;

use bidslake::db::BidsDb;
use bidslake::schema::{AppliedOverlay, Ingestion, Schema};
use common::{
    Adapter, count, ingest_with_documents_into, ingest_with_schema, ingest_with_schema_into,
    primary_key, texts, write,
};
use rstest::rstest;
use serde_json::json;
use std::fs;
use std::path::Path;

/// Write the synthetic derivative tree under `root`.
fn write_derivative_tree(root: &Path) {
    let func = root.join("sub-01/func");
    let anat = root.join("sub-01/anat");
    fs::create_dir_all(&func).unwrap();
    fs::create_dir_all(&anat).unwrap();

    fs::write(
        root.join("dataset_description.json"),
        r#"{"Name":"fMRIPrep test derivative","BIDSVersion":"1.11.1","DatasetType":"derivative","GeneratedBy":[{"Name":"fMRIPrep","Version":"23.2.0"}]}"#,
    )
    .unwrap();

    // Surface morphometry, named by measure the way fMRIPrep writes it. Undeclared until the
    // always-applied `bep011` overlay, and reachable now without any adapter being named.
    fs::write(anat.join("sub-01_hemi-L_thickness.shape.gii"), b"").unwrap();
    fs::write(anat.join("sub-01_hemi-R_thickness.shape.gii"), b"").unwrap();

    // A preprocessed BOLD scan + sidecar.
    fs::write(func.join("sub-01_task-rest_desc-preproc_bold.nii.gz"), b"").unwrap();
    // A second spatial variant of the *same* run. One confounds file describes both, which
    // is the many-to-many the association exists for: fMRIPrep emits several spaces (and
    // surface GIFTIs) per run and one confounds table covering all of them. Without this
    // file the fan-out would be 1:1 and the test could not tell a re-key from a copy.
    fs::write(
        func.join("sub-01_task-rest_space-MNI152NLin2009cAsym_desc-preproc_bold.nii.gz"),
        b"",
    )
    .unwrap();
    // `SiteSpecificNote` is not a BIDS metadata field, so it has no dedicated column
    // and lands in `other_data` — the custom metadata an undeclared-column policy
    // scoped to *other* files must leave alone.
    fs::write(
        func.join("sub-01_task-rest_desc-preproc_bold.json"),
        r#"{"RepetitionTime":2.0,"SkullStripped":true,"SiteSpecificNote":"keep me"}"#,
    )
    .unwrap();

    // A confounds timeseries: ordered rows (row N == volume N); first FD is n/a.
    // `a_comp_cor_00` stands in for the ~1,700 CompCor regressors the schema does not
    // declare — real files carry hundreds, which is what the undeclared-column policy
    // exists for.
    fs::write(
        func.join("sub-01_task-rest_desc-confounds_timeseries.tsv"),
        "trans_x\ttrans_y\ttrans_z\tframewise_displacement\tglobal_signal\ta_comp_cor_00\n\
         0.10\t0.20\t0.30\tn/a\t100.5\t0.001\n\
         0.11\t0.19\t0.31\t0.05\t100.6\t0.002\n\
         0.12\t0.18\t0.29\t0.04\t100.4\t0.003\n",
    )
    .unwrap();

    // The confounds sidecar: fMRIPrep ships one per run, describing every column.
    // Orphaned (no matching data file), so it reaches `sidecars` via
    // `promote_orphan_sidecars` — the same route as MRIQC's IQMs.
    fs::write(
        func.join("sub-01_task-rest_desc-confounds_timeseries.json"),
        r#"{"SamplingFrequency":0.5,"a_comp_cor_00":{"CumulativeVarianceExplained":0.1}}"#,
    )
    .unwrap();

    // A spatial transform whose from/to/mode entities are not in base BIDS.
    fs::write(
        anat.join("sub-01_from-T1w_to-MNI152NLin2009cAsym_mode-image_xfm.h5"),
        b"",
    )
    .unwrap();
}

fn fmriprep_overlay() -> AppliedOverlay {
    AppliedOverlay {
        source: "fmriprep".to_string(),
        content: bids_schema::overlay::bundled_overlay("fmriprep")
            .expect("bundled fmriprep overlay"),
    }
}

/// A BIDS-named surface map reads its concepts out of its own filename, so this needs no adapter
/// and no `--overlay`: it is what the always-applied vocabulary buys on an ordinary ingest. The
/// extension is the part worth asserting — `.shape.gii` is two dots, and a parser that split on
/// the last one would report `.gii` and a suffix of `thickness.shape`.
#[tokio::test]
async fn a_surface_map_indexes_under_its_measure_suffix() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_derivative_tree(dir.path());
    let db = common::ingest(dir.path()).await?;

    let row: String = db.conn.query_row(
        "SELECT suffix || ' ' || extension || ' ' || hemi FROM all_files \
         WHERE file_path LIKE '%hemi-L_thickness%'",
        [],
        |r| r.get(0),
    )?;

    assert_eq!(row, "thickness .shape.gii L");
    Ok(())
}

#[tokio::test]
async fn overlay_makes_confounds_a_typed_ordered_table() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_derivative_tree(dir.path());

    let schema = Schema::load_with_overlays(None, &[fmriprep_overlay()])?;
    let db = ingest_with_schema(dir.path(), schema).await?;

    // The new table exists with the typed confound columns.
    assert_eq!(
        count(&db, "fmriprep_confounds")?,
        3,
        "3 confound rows ingested"
    );
    let cols: Vec<String> = {
        let mut stmt = db.conn.prepare(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = 'fmriprep_confounds' ORDER BY column_name",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<_, _>>()?
    };
    for expected in [
        "trans_x",
        "framewise_displacement",
        "global_signal",
        "row_idx",
    ] {
        assert!(
            cols.contains(&expected.to_string()),
            "missing column {expected}"
        );
    }

    // Rows preserve TSV line order (volume order), and the first FD is NULL (n/a).
    let ordered: Vec<(i64, f64, Option<f64>)> = {
        let mut stmt = db.conn.prepare(
            "SELECT row_idx, trans_x, framewise_displacement FROM fmriprep_confounds ORDER BY row_idx",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, f64>(1)?,
                r.get::<_, Option<f64>>(2)?,
            ))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    assert_eq!(
        ordered.iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(ordered[0].1, 0.10, "trans_x of first volume");
    assert!(
        ordered[0].2.is_none(),
        "first framewise_displacement is n/a -> NULL"
    );

    // The transform's non-BIDS entities are parsed into generated scans columns.
    let (from, to, mode, suffix): (String, String, String, String) = db.conn.query_row(
        r#"SELECT "from", "to", "mode", suffix FROM all_files WHERE "from" IS NOT NULL"#,
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    assert_eq!(
        (from.as_str(), to.as_str(), mode.as_str(), suffix.as_str()),
        ("T1w", "MNI152NLin2009cAsym", "image", "xfm")
    );

    // The confounds file is *linked* to the images it describes, not just stored beside
    // them. Two edges, both to the one TSV: the native-space and MNI variants of one run.
    // (docs/adr/0003 — before this, consumers matched `sub`/`task`/`run` by hand.)
    let (edges, targets): (i64, i64) = db.conn.query_row(
        "SELECT COUNT(*), COUNT(DISTINCT target_file_path) FROM file_associations \
         WHERE association_type = 'fmriprep_confounds'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(edges, 2, "one edge per BOLD variant of the run");
    assert_eq!(targets, 1, "both point at the single confounds file");

    let dangling: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM file_associations \
         WHERE association_type = 'fmriprep_confounds' AND target_file_id IS NULL",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(dangling, 0);

    // The *view* over those edges is not the overlay's doing — it is declared by the
    // ingestion fragment, which this test deliberately does not apply. See
    // `adapter_keys_confounds_rows_to_every_image_of_the_run` for the other half.
    let view_exists: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM duckdb_views() WHERE view_name = 'timeseries'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        view_exists, 0,
        "the overlay supplies the edges; the ingestion fragment supplies the view"
    );

    // The database is self-describing: overlay provenance is stamped.
    assert_eq!(count(&db, "bidslake_schema")?, 1);
    let (idx, source): (i32, String) = db.conn.query_row(
        "SELECT idx, source FROM bidslake_overlays ORDER BY idx LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!((idx, source.as_str()), (0, "fmriprep"));

    Ok(())
}

#[tokio::test]
async fn without_overlay_confounds_is_skipped() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_derivative_tree(dir.path());

    // Control: the *same* tree, indexed with the plain base schema.
    let db = ingest_with_schema(dir.path(), Schema::load(None)?).await?;

    let table_exists: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = 'fmriprep_confounds'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        table_exists, 0,
        "no fmriprep_confounds table without the overlay"
    );

    let status: String = db.conn.query_row(
        "SELECT status FROM file_registry WHERE file_path LIKE '%confounds%.tsv'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        status, "skipped",
        "confounds tsv is skipped without the overlay"
    );

    // The *edges* are overlay-carried too, and inert on plain BIDS. `meta.associations` is
    // a schema document, so a base-schema catalog must not sprout a pipeline's relation —
    // and with no table to key, a `timeseries` view would have nothing to select from.
    let edges: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM file_associations WHERE association_type = 'fmriprep_confounds'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(edges, 0, "no confounds edges without the overlay");
    let view_exists: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM duckdb_views() WHERE view_name = 'timeseries'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(view_exists, 0, "no timeseries view without the overlay");

    // Every database embeds its effective schema, but an un-augmented one records no
    // overlay provenance (NULL digest, and no bidslake_overlays table).
    let digest_is_null: bool = db.conn.query_row(
        "SELECT overlay_digest IS NULL FROM bidslake_schema",
        [],
        |r| r.get(0),
    )?;
    assert!(digest_is_null, "un-augmented DB has no overlay digest");
    let has_overlays_tbl: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = 'bidslake_overlays'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        has_overlays_tbl, 0,
        "no bidslake_overlays table without overlays"
    );

    Ok(())
}

/// `undeclared: catalog` on a table drops its `other_data` column entirely, so the
/// columns the schema does not declare are never stored — while the declared ones
/// and the file's own registry record are untouched. This is a *column*
/// policy, not a read/skip policy: the file is still parsed.
#[tokio::test]
async fn undeclared_catalog_drops_the_overflow_column() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_derivative_tree(dir.path());

    let ingestion = Ingestion::from_sources(&[
        bids_schema::bundled_ingestion_source("base").expect("base ingestion"),
        r#"{ "IngestionSchemaVersion": "0.1.0",
             "tables": { "fmriprep_confounds": { "undeclared": "catalog" } } }"#,
    ])?;
    let schema = Schema::load_full(None, &[fmriprep_overlay()], ingestion, &[])?;
    let db = ingest_with_schema(dir.path(), schema).await?;

    let has_other_data: bool = db.conn.query_row(
        "SELECT count(*) > 0 FROM information_schema.columns \
         WHERE table_name = 'fmriprep_confounds' AND column_name = 'other_data'",
        [],
        |r| r.get(0),
    )?;
    assert!(
        !has_other_data,
        "a catalog table should have no other_data column at all"
    );

    // Declared columns still populate, and the rows are all there.
    let (rows, trans_x): (i64, Option<f64>) = db.conn.query_row(
        "SELECT count(*), min(trans_x) FROM fmriprep_confounds",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(rows, 3, "the file is still read, just not hoarded");
    assert_eq!(trans_x, Some(0.10));

    // And it is still accounted for, so the file on disk remains findable.
    let status: String = db.conn.query_row(
        "SELECT status FROM file_registry WHERE file_path LIKE '%confounds_timeseries.tsv'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(status, "ingested");

    // The name of what was not stored is recorded, so a user can discover it without
    // opening the file — losslessness by reference, cheaply.
    let names: Vec<String> = db
        .conn
        .prepare("SELECT name FROM tabular_undeclared_columns WHERE table_name = ?")?
        .query_map(["fmriprep_confounds"], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(names, ["a_comp_cor_00"]);

    // Declared columns never appear there — it records what is *missing* from the
    // catalog, not the header.
    let has_declared: bool = db.conn.query_row(
        "SELECT count(*) > 0 FROM tabular_undeclared_columns WHERE name = 'trans_x'",
        [],
        |r| r.get(0),
    )?;
    assert!(!has_declared);
    Ok(())
}

/// `undeclaredWhen` scopes the policy to the files a selector matches. `sidecars` is
/// one table for *every* file in the catalog, so this is what lets a derivative's
/// 366 KB confounds sidecar be dropped while an ordinary BIDS sidecar in the same
/// database keeps its custom metadata.
#[tokio::test]
async fn undeclared_when_scopes_sidecars_per_file() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_derivative_tree(dir.path());

    let ingestion = Ingestion::from_sources(&[
        bids_schema::bundled_ingestion_source("base").expect("base ingestion"),
        r#"{ "IngestionSchemaVersion": "0.1.0",
             "tables": { "sidecars": { "undeclaredWhen": [
                 { "selectors": ["suffix == \"timeseries\"", "extension == \".json\""],
                   "undeclared": "catalog" } ] } } }"#,
    ])?;
    let schema = Schema::load_full(None, &[fmriprep_overlay()], ingestion, &[])?;
    let db = ingest_with_schema(dir.path(), schema).await?;

    // The confounds sidecar: its undeclared per-column descriptions are gone, but the
    // declared `SamplingFrequency` still reaches its typed column.
    let (other, sampling): (Option<String>, Option<f64>) = db.conn.query_row(
        r#"SELECT other_data::VARCHAR, "SamplingFrequency" FROM sidecars
           JOIN all_files USING (file_id) WHERE file_path LIKE '%confounds_timeseries.json'"#,
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(other, None, "confounds sidecar overflow should be dropped");
    assert_eq!(
        sampling,
        Some(0.5),
        "declared fields are unaffected by the policy"
    );

    // The ordinary BOLD sidecar in the same database keeps its custom field — this is
    // the assertion that proves the scope is per-file, not per-table.
    let bold: Option<String> = db.conn.query_row(
        "SELECT other_data::VARCHAR FROM sidecars JOIN all_files USING (file_id) WHERE file_path LIKE '%preproc_bold.nii.gz'",
        [],
        |r| r.get(0),
    )?;
    let obj: serde_json::Value = serde_json::from_str(&bold.expect("bold sidecar has overflow"))?;
    assert_eq!(
        obj.get("SiteSpecificNote").and_then(|v| v.as_str()),
        Some("keep me"),
        "an unmatched file must keep its custom metadata: {obj}"
    );
    Ok(())
}

/// The bundled `fmriprep` adapter, end to end: its overlay makes confounds a typed
/// table and its ingestion fragment keeps that table (and the confounds sidecar) from
/// hoarding the ~1,800 columns the schema does not declare. This is what
/// `--adapter fmriprep` gets a user, with no hand-written policy.
#[rstest]
#[case::the_dataset_itself("")]
// A folder's name can have a dot in it. That is not where a file's extension starts.
#[case::inside_another("derivatives/fmriprep-23.2.0")]
#[tokio::test]
async fn bundled_fmriprep_adapter_catalogs_undeclared_columns(
    #[case] folder: &str,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_derivative_tree(&dir.path().join(folder));

    let ingestion = Ingestion::from_sources(&[
        bids_schema::bundled_ingestion_source("base").expect("base ingestion"),
        bids_schema::bundled_ingestion_source("fmriprep").expect("bundled fmriprep ingestion"),
    ])?;
    let schema = Schema::load_full(None, &[fmriprep_overlay()], ingestion, &[])?;
    let db = ingest_with_schema(dir.path(), schema).await?;

    // Confounds: declared columns kept, undeclared ones recorded but not stored.
    let has_other_data: bool = db.conn.query_row(
        "SELECT count(*) > 0 FROM information_schema.columns \
         WHERE table_name = 'fmriprep_confounds' AND column_name = 'other_data'",
        [],
        |r| r.get(0),
    )?;
    assert!(!has_other_data);
    assert_eq!(count(&db, "fmriprep_confounds")?, 3);
    let recorded: i64 = db.conn.query_row(
        "SELECT count(*) FROM tabular_undeclared_columns WHERE name = 'a_comp_cor_00'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(recorded, 1);

    // The confounds sidecar loses its per-column dictionary...
    let confounds_sidecar: Option<String> = db.conn.query_row(
        "SELECT other_data::VARCHAR FROM sidecars JOIN all_files USING (file_id) WHERE file_path LIKE '%confounds_timeseries.json'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(confounds_sidecar, None);

    // ...while an ordinary sidecar in the same dataset keeps its custom fields.
    let bold_sidecar: Option<String> = db.conn.query_row(
        "SELECT other_data::VARCHAR FROM sidecars JOIN all_files USING (file_id) WHERE file_path LIKE '%preproc_bold.nii.gz'",
        [],
        |r| r.get(0),
    )?;
    assert!(
        bold_sidecar.is_some_and(|s| s.contains("SiteSpecificNote")),
        "the policy is scoped to confounds, not to the whole table"
    );
    Ok(())
}

/// The full adapter — overlay (edges) plus ingestion fragment (the `describes` view) — makes
/// a confounds table readable *by volume of a given image*, which is the whole point of
/// docs/adr/0003. Row N of the TSV is volume N of every BOLD variant the run produced.
///
/// This has to be a synthetic fixture: the vendored `ds000001-fmriprep` confounds files are
/// zero bytes, so the corpus can prove the edges exist but never that the rows line up.
#[tokio::test]
async fn adapter_keys_confounds_rows_to_every_image_of_the_run() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_derivative_tree(dir.path());

    let ingestion = Ingestion::from_sources(&[
        bids_schema::bundled_ingestion_source("base").expect("base ingestion"),
        bids_schema::bundled_ingestion_source("fmriprep").expect("bundled fmriprep ingestion"),
    ])?;
    let schema = Schema::load_full(None, &[fmriprep_overlay()], ingestion, &[])?;
    let db = ingest_with_schema(dir.path(), schema).await?;

    let aligned: Vec<(String, i64, f64)> = {
        let mut stmt = db.conn.prepare(
            "SELECT f.file_path, t.volume_idx, t.trans_x \
             FROM timeseries t JOIN all_files f USING (file_id) \
             ORDER BY f.file_path, t.volume_idx",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    };

    // 2 images x 3 volumes. The native-space variant sorts first (no `space-` entity).
    assert_eq!(aligned.len(), 6, "both BOLD variants see all three volumes");
    assert_eq!(
        aligned.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![0, 1, 2, 0, 1, 2]
    );
    assert_eq!(
        aligned.iter().map(|r| r.2).collect::<Vec<_>>(),
        vec![0.10, 0.11, 0.12, 0.10, 0.11, 0.12],
        "row N of the TSV is volume N of each image it describes"
    );
    assert!(
        aligned[3].0.contains("space-MNI152NLin2009cAsym"),
        "the second variant is the MNI one, not a duplicate of the first"
    );

    // Stored once, read twice: the fan-out belongs to the view, not to the table. This is
    // the property that makes an inherited describing file cheap — ds114's one `dwi.bval`
    // covers 20 images without 20 copies.
    assert_eq!(count(&db, "fmriprep_confounds")?, 3);
    let sources: i64 = db.conn.query_row(
        "SELECT COUNT(DISTINCT source_file_id) FROM timeseries",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(sources, 1, "the view records which file the rows came from");

    // `volume_idx`, not `row_idx`: the stored column records line order, the view records
    // what that line order means (the declaration's `axis`).
    let has_volume_idx: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM information_schema.columns \
         WHERE table_name = 'timeseries' AND column_name = 'volume_idx'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(has_volume_idx, 1);
    Ok(())
}

#[test]
fn conflicting_overlay_is_rejected() {
    // An overlay that tries to *change* an existing base entity (subject's short
    // name) rather than add — additive-only merge must reject it.
    let overlay = AppliedOverlay {
        source: "bad".to_string(),
        content: serde_json::json!({
            "objects": { "entities": { "subject": { "name": "SUBJECT_RENAMED" } } }
        }),
    };
    let err = Schema::load_with_overlays(None, &[overlay]).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("conflict") || msg.contains("additive"),
        "expected an additive-only conflict error, got: {msg}"
    );
}

/// fMRIPrep and QSIPrep both name their confounds file `*_desc-confounds_timeseries.tsv`,
/// and `TabularRule::identity_key` drops the non-identity `DatasetType` selector — so before
/// the two rules were narrowed by `datatype`, applying both adapters collapsed them into one
/// table and QSIPrep's rows landed in `fmriprep_confounds` while `qsiprep_confounds` stayed
/// empty. Adding the edges made that newly visible: a join through `qsiprep_confounds` would
/// have returned nothing while correctly-labelled edges pointed at rows in the other table.
///
/// `datatype` is bound at the `Tabular::route` call site, so one selector per rule separates
/// them completely. This pins that, and that each gets its own re-keying view.
/// The derivative tree with a diffusion run beside the functional one, indexed with both
/// pipelines' adapters applied — QSIPrep's confounds file is named exactly like fMRIPrep's.
async fn ingest_both_pipelines(dir: &Path) -> anyhow::Result<bidslake::db::BidsDb> {
    write_derivative_tree(dir);

    let dwi = dir.join("sub-01/dwi");
    fs::create_dir_all(&dwi).unwrap();
    fs::write(dwi.join("sub-01_desc-preproc_dwi.nii.gz"), b"").unwrap();
    fs::write(
        dwi.join("sub-01_desc-confounds_timeseries.tsv"),
        "trans_x\tframewise_displacement\n0.90\t0.5\n0.91\t0.6\n",
    )
    .unwrap();

    let ingestion = Ingestion::from_sources(&[
        bids_schema::bundled_ingestion_source("base").expect("base ingestion"),
        bids_schema::bundled_ingestion_source("fmriprep").expect("fmriprep ingestion"),
        bids_schema::bundled_ingestion_source("qsiprep").expect("qsiprep ingestion"),
    ])?;
    let qsiprep = AppliedOverlay {
        source: "qsiprep".to_string(),
        content: bids_schema::overlay::bundled_overlay("qsiprep").expect("bundled qsiprep overlay"),
    };
    let schema = Schema::load_full(None, &[fmriprep_overlay(), qsiprep], ingestion, &[])?;
    ingest_with_schema(dir, schema).await
}

#[tokio::test]
async fn fmriprep_and_qsiprep_confounds_do_not_collapse() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = ingest_both_pipelines(dir.path()).await?;

    // Each pipeline's rows land in its own table — 3 functional volumes, 2 diffusion ones.
    assert_eq!(count(&db, "fmriprep_confounds")?, 3);
    assert_eq!(count(&db, "qsiprep_confounds")?, 2);

    // ...and each is reachable by volume of its own image, through its own view.
    let bold: Vec<f64> = {
        let mut stmt = db
            .conn
            .prepare("SELECT trans_x FROM timeseries ORDER BY file_id, volume_idx LIMIT 3")?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?
    };
    assert_eq!(bold, vec![0.10, 0.11, 0.12]);

    let (dwi_rows, dwi_images): (i64, i64) = db.conn.query_row(
        "SELECT COUNT(*), COUNT(DISTINCT file_id) FROM dwi_timeseries",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!((dwi_rows, dwi_images), (2, 1));

    let dwi_first: f64 = db.conn.query_row(
        "SELECT trans_x FROM dwi_timeseries WHERE volume_idx = 0",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(dwi_first, 0.90, "the dwi view reads the dwi file's rows");
    Ok(())
}

/// The documents of a made-up pipeline that writes one TSV of confounds per run, and lists its rows
/// in the view `timeseries`. Its files have the given suffix, which is what tells two pipelines'
/// tables apart, and `column` is the schema key of the one column it declares. Its association
/// covers the images that `images` selects.
fn pipeline(suffix: &str, column: &str, images: &[&str]) -> Adapter {
    let table = format!("{suffix}_confounds");
    let mut columns = serde_json::Map::new();
    columns.insert(
        column.to_string(),
        json!({
            "name": column.split("__").next().unwrap(),
            "display_name": column,
            "description": format!("What the overlay means by `{column}`.\n"),
            "type": "number"
        }),
    );
    Adapter {
        name: suffix.to_string(),
        overlay: Some(json!({
            "objects": {
                "suffixes": { suffix: {
                    "value": suffix,
                    "display_name": suffix,
                    "description": "One row per volume of an image.\n"
                } },
                "columns": columns
            },
            "rules": { "tabular_data": { suffix: { &table: {
                "selectors": [format!("suffix == \"{suffix}\"")],
                "columns": { column: "optional" },
                "additional_columns": "allowed"
            } } } },
            "meta": { "associations": { &table: {
                "selectors": images,
                "target": { "suffix": suffix, "extension": ".tsv" },
                "inherit": true
            } } }
        })),
        term_map: None,
        ingestion: Some(json!({
            "IngestionSchemaVersion": "0.1.0",
            "tables": { &table: {
                "describes": { "association": &table, "axis": "volume", "view": "timeseries" }
            } }
        })),
        descriptions: None,
    }
}

const BOLD_ONLY: &[&str] = &["suffix == 'bold'", "extension != '.json'"];

/// Two pipelines that measure the same kind of thing each keep a table of their own, and a view
/// that both name lists the rows of both (docs/adr/0003). A column that one of them lacks is NULL
/// in its rows.
#[tokio::test]
async fn tables_that_name_one_view_are_listed_together() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let run = "sub-01/func/sub-01_task-rest";
    write(dir.path(), &format!("{run}_bold.nii.gz"), b"");
    write(
        dir.path(),
        &format!("{run}_timeseries.tsv"),
        b"rmsd\n0.1\n0.2\n",
    );
    write(dir.path(), &format!("{run}_regressors.tsv"), b"dvars\n30\n");
    let adapters = [
        pipeline("timeseries", "rmsd__confounds", BOLD_ONLY),
        pipeline("regressors", "dvars__confounds", BOLD_ONLY),
    ];
    let db = BidsDb::new(":memory:")?;

    ingest_with_documents_into(&db, dir.path(), &adapters, None, &[]).await?;

    assert_eq!(count(&db, "timeseries_confounds")?, 2);
    assert_eq!(count(&db, "regressors_confounds")?, 1);
    let rows: Vec<(String, i64, Option<f64>, Option<f64>)> = db
        .conn
        .prepare(
            "SELECT f.file_path, t.volume_idx, t.rmsd, t.dvars \
             FROM timeseries t JOIN file_registry f USING (file_id) ORDER BY ALL",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let bold = format!("{run}_bold.nii.gz");
    assert_eq!(
        rows,
        [
            (bold.clone(), 0, Some(0.1), None),
            (bold.clone(), 0, None, Some(30.0)),
            (bold, 1, Some(0.2), None),
        ]
    );
    Ok(())
}

/// A catalog may be filled by several runs, each with the adapter for its own dataset. Every run
/// makes the shared view again, and it goes on listing the rows that an earlier one wrote.
#[tokio::test]
async fn a_shared_view_keeps_the_table_of_an_adapter_that_a_run_was_not_given() -> anyhow::Result<()>
{
    let (first, second) = (tempfile::tempdir()?, tempfile::tempdir()?);
    write_derivative_tree(first.path());
    let run = "sub-01/func/sub-01_task-rest";
    write(second.path(), &format!("{run}_bold.nii.gz"), b"");
    write(
        second.path(),
        &format!("{run}_regressors.tsv"),
        b"dvars\n30\n",
    );
    let db = BidsDb::new(":memory:")?;
    let fmriprep = Adapter::bundled("fmriprep");
    let regressors = pipeline("regressors", "dvars__confounds", BOLD_ONLY);

    ingest_with_documents_into(&db, first.path(), &[fmriprep], Some("first"), &[]).await?;
    let before = rows_by_dataset(&db)?;
    ingest_with_documents_into(&db, second.path(), &[regressors], Some("second"), &[]).await?;

    assert!(before[0].1 > 0, "{before:?}");
    assert_eq!(
        rows_by_dataset(&db)?,
        [before[0].clone(), ("second".to_string(), 1)]
    );
    Ok(())
}

/// A run may have an adapter and still leave its table out of the view, through a policy of its
/// own. The table is then in the catalog like one that an earlier run left there, but this run has
/// said what to do with it.
#[tokio::test]
async fn a_run_can_leave_its_own_table_out_of_a_shared_view() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_derivative_tree(dir.path());
    let run = "sub-01/func/sub-01_task-rest";
    write(
        dir.path(),
        &format!("{run}_regressors.tsv"),
        b"pressure\n30\n",
    );
    let adapters = [
        Adapter::bundled("fmriprep"),
        pipeline("regressors", "pressure__regressors", BOLD_ONLY),
    ];
    let policy = json!({
        "IngestionSchemaVersion": "0.1.0",
        "tables": { "fmriprep_confounds": {
            "describes": { "association": "fmriprep_confounds" }
        } }
    })
    .to_string();
    let db = BidsDb::new(":memory:")?;

    ingest_with_documents_into(&db, dir.path(), &adapters, None, &[&policy]).await?;

    let listed = texts(
        &db,
        "SELECT DISTINCT file_path FROM timeseries t \
         JOIN file_registry f ON f.file_id = t.source_file_id",
    )?;
    assert_eq!(listed, [format!("{run}_regressors.tsv")]);
    Ok(())
}

/// How many rows of `timeseries` are about the images of each dataset.
fn rows_by_dataset(db: &BidsDb) -> anyhow::Result<Vec<(String, i64)>> {
    Ok(db
        .conn
        .prepare(
            "SELECT f.dataset_id, count(*) FROM timeseries t JOIN file_registry f USING (file_id) \
             GROUP BY ALL ORDER BY ALL",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?)
}

/// A shared view has one name for its images and one for each column, so tables that mean
/// something else by either cannot share it.
#[rstest]
#[case::other_images(
    pipeline("regressors", "dvars__confounds", &["suffix == 'dwi'"]),
    "describe different images"
)]
#[case::another_definition_of_a_column(
    pipeline("regressors", "rmsd__other", BOLD_ONLY),
    "define the column `rmsd` differently"
)]
fn tables_that_disagree_cannot_share_a_view(#[case] other: Adapter, #[case] why: &str) {
    let adapters = [pipeline("timeseries", "rmsd__confounds", BOLD_ONLY), other];
    let overlays: Vec<AppliedOverlay> = adapters
        .iter()
        .map(|a| AppliedOverlay {
            source: a.name.clone(),
            content: a.overlay.clone().unwrap(),
        })
        .collect();
    let fragments: Vec<String> = adapters
        .iter()
        .map(|a| a.ingestion.as_ref().unwrap().to_string())
        .collect();
    let ingestion = Ingestion::from_sources(&[&fragments[0], &fragments[1]]).unwrap();

    let error = Schema::load_full(None, &overlays, ingestion, &[]).unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains(why), "{message}");
    assert!(message.contains("`timeseries`"), "name the view: {message}");
}

/// Both adapters ship `undeclared: catalog`, so neither table hoards the ~1,800 undeclared
/// regressors as per-row JSON (docs/adr/0004).
#[rstest]
#[case("fmriprep_confounds")]
#[case("qsiprep_confounds")]
#[tokio::test]
async fn a_confounds_table_has_no_other_data_column(#[case] table: &str) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = ingest_both_pipelines(dir.path()).await?;

    let has_other_data: bool = db.conn.query_row(
        "SELECT count(*) > 0 FROM information_schema.columns \
         WHERE table_name = ? AND column_name = 'other_data'",
        [table],
        |r| r.get(0),
    )?;

    assert!(!has_other_data, "{table} should have no other_data column");
    Ok(())
}

/// BIDS describes `motion` and `stim` but declares no columns for them, so without an overlay
/// their tables are *bare* (`file_id`, `row_idx`, `other_data`). A column that an overlay declares
/// arrives in that same table, whatever the overlay calls its rule.
///
/// `table_definitions` is keyed by table name and the last writer wins, so where the rule has the
/// table's own name, generating the bare table after the declared one would drop the column.
#[rstest]
#[case::motion("LabMotion", "motion")]
#[case::stim("LabStim", "stim")]
#[case::named_like_the_table("stim", "stim")]
fn an_overlay_may_declare_columns_for_a_recording_table(#[case] rule: &str, #[case] suffix: &str) {
    let selector = format!("suffix == \"{suffix}\"");
    let overlay = lab_score_overlay("alab", rule, &[&selector]);

    let schema = Schema::load_with_overlays(None, &[overlay]).expect("overlay loads");

    assert!(schema.declares(suffix, "lab_score"));
}

/// An overlay with one rule, which adds a `lab_score` column to the files `selectors` pick.
fn lab_score_overlay(group: &str, rule: &str, selectors: &[&str]) -> AppliedOverlay {
    AppliedOverlay {
        source: "labtest".to_string(),
        content: serde_json::json!({
            "objects": {
                "columns": {
                    "lab_score": {
                        "name": "lab_score",
                        "display_name": "Lab score",
                        "description": "A score only this lab records.\n",
                        "type": "integer"
                    }
                }
            },
            "rules": {
                "tabular_data": {
                    group: {
                        rule: {
                            "selectors": selectors,
                            "columns": { "lab_score": "optional" },
                            "additional_columns": "allowed"
                        }
                    }
                }
            }
        }),
    }
}

/// An overlay may add a column to a BIDS file with a rule of its own, and need not repeat the
/// `index_columns` that BIDS already declares for that file, nor select it the way BIDS does.
/// Taking the key from that rule alone would leave `participants` without one, and `sessions`
/// with one row per subject.
#[rstest]
#[case::participants(
    "Participants",
    &["path == \"/participants.tsv\""],
    &["dataset_id", "participant_id"]
)]
#[case::participants_by_suffix(
    "Participants",
    &["suffix == \"participants\""],
    &["dataset_id", "participant_id"]
)]
#[case::samples(
    "Samples",
    &["path == \"/samples.tsv\""],
    &["dataset_id", "sample_id", "participant_id"]
)]
#[case::sessions(
    "Sessions",
    &["suffix == \"sessions\"", "extension == \".tsv\""],
    &["dataset_id", "participant_id", "session_id"]
)]
fn an_overlay_may_add_a_column_without_repeating_the_key(
    #[case] rule: &str,
    #[case] selectors: &[&str],
    #[case] expected: &[&str],
) -> anyhow::Result<()> {
    let overlay = lab_score_overlay("labtest", rule, selectors);
    let db = BidsDb::new(":memory:")?;
    db.create_tables(&Schema::load_with_overlays(None, &[overlay])?)?;

    let key = primary_key(&db, &rule.to_lowercase())?;

    assert_eq!(key, expected);
    Ok(())
}

/// An overlay may have a file of its own and call the rule for it `Events` or `Motion`. The rule
/// joins the table that BIDS fills from every run. The `index_columns` that identify a row in the
/// overlay's file do not key the rows of the runs: one row would be left of two events with the
/// same score, and none of a motion recording.
#[rstest]
#[case::events(
    "Events",
    "sub-01/func/sub-01_task-rest_events.tsv",
    "onset\tduration\tlab_score\n1.0\t0.5\t7\n2.0\t0.5\t7\n"
)]
#[case::motion(
    "Motion",
    "sub-01/motion/sub-01_task-walk_tracksys-imu_motion.tsv",
    "1.0\t7\n3.0\t7\n"
)]
#[tokio::test]
async fn an_overlays_key_for_its_own_file_costs_bids_no_rows(
    #[case] rule: &str,
    #[case] file: &str,
    #[case] tsv: &str,
) -> anyhow::Result<()> {
    let table = rule.to_lowercase();
    let mut overlay = lab_score_overlay("alab", rule, &[&format!("path == \"/lab_{table}.tsv\"")]);
    overlay.content["rules"]["tabular_data"]["alab"][rule]["index_columns"] =
        serde_json::json!(["lab_score"]);
    let schema = Schema::load_with_overlays(None, &[overlay])?;
    let dir = tempfile::tempdir()?;
    write(
        dir.path(),
        "dataset_description.json",
        br#"{"Name": "labtest", "BIDSVersion": "1.11.0"}"#,
    );
    write(
        dir.path(),
        "sub-01/motion/sub-01_task-walk_tracksys-imu_channels.tsv",
        b"name\tcomponent\ttype\ttracked_point\tunits\n\
          x\tx\tPOS\tfoot\tm\n\
          lab_score\tn/a\tMISC\tn/a\tn/a\n",
    );
    write(dir.path(), file, tsv.as_bytes());

    let db = ingest_with_schema(dir.path(), schema).await?;

    assert_eq!(count(&db, &table)?, 2);
    Ok(())
}

/// An overlay's rule may have any name, and its group may come before BIDS's in name order. The
/// column still arrives in the table BIDS names, which is where a query looks for it. The walk
/// writes to `participants` by that name too, so without that table the whole index aborts.
#[rstest]
#[case::events("LabEvents", "suffix == \"events\"", "events")]
#[case::participants("LabParticipants", "path == \"/participants.tsv\"", "participants")]
#[tokio::test]
async fn an_overlay_adds_its_column_to_the_table_bids_names(
    #[case] rule: &str,
    #[case] selector: &str,
    #[case] table: &str,
) -> anyhow::Result<()> {
    let schema = Schema::load_with_overlays(None, &[lab_score_overlay("alab", rule, &[selector])])?;
    let dir = tempfile::tempdir()?;
    write(
        dir.path(),
        "dataset_description.json",
        br#"{"Name": "labtest", "BIDSVersion": "1.11.0"}"#,
    );
    write(
        dir.path(),
        "participants.tsv",
        b"participant_id\tlab_score\nsub-01\t7\n",
    );
    write(
        dir.path(),
        "sub-01/func/sub-01_task-rest_events.tsv",
        b"onset\tduration\tlab_score\n1.0\t0.5\t7\n",
    );

    let db = ingest_with_schema(dir.path(), schema).await?;

    let score: i64 = db
        .conn
        .query_row(&format!("SELECT lab_score FROM {table}"), [], |r| r.get(0))?;
    assert_eq!(score, 7);
    Ok(())
}

/// The same for a file that a bundled adapter describes, whichever of the two overlays is listed
/// first. The adapter's ingestion policy asks for the `timeseries` view by the table's name, so a
/// renamed table would lose that view too.
#[rstest]
#[case::first_by_id(
    "alab",
    &["suffix == \"timeseries\"", "datatype == \"func\"", "extension == \".tsv\"",
      "dataset.dataset_description.DatasetType == \"derivative\""]
)]
#[case::fewest_selectors(
    "zlab",
    &["suffix == \"timeseries\"", "datatype == \"func\"", "extension == \".tsv\""]
)]
#[tokio::test]
async fn an_overlay_adds_its_column_to_the_table_an_adapter_names(
    #[case] group: &str,
    #[case] selectors: &[&str],
    #[values(false, true)] adapter_first: bool,
) -> anyhow::Result<()> {
    let lab = lab_score_overlay(group, "LabConfounds", selectors);
    let mut overlays = [lab, fmriprep_overlay()];
    if adapter_first {
        overlays.reverse();
    }
    let ingestion = Ingestion::from_sources(&[
        bids_schema::bundled_ingestion_source("base").expect("base ingestion"),
        bids_schema::bundled_ingestion_source("fmriprep").expect("fmriprep ingestion"),
    ])?;
    let schema = Schema::load_full(None, &overlays, ingestion, &[])?;
    let dir = tempfile::tempdir()?;
    write_derivative_tree(dir.path());
    write(
        dir.path(),
        "sub-01/func/sub-01_task-rest_desc-confounds_timeseries.tsv",
        b"trans_x\tlab_score\n0.10\t7\n",
    );

    let db = ingest_with_schema(dir.path(), schema).await?;

    let scores: (i64, i64) = db.conn.query_row(
        "SELECT c.lab_score, t.lab_score FROM fmriprep_confounds c, timeseries t",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(scores, (7, 7));
    Ok(())
}

/// An overlay's column stays in the catalog when the next dataset is indexed without the overlay.
/// That dataset has no value there, and the first one keeps its own.
#[rstest]
#[case::participants(
    "Participants",
    "path == \"/participants.tsv\"",
    "participants.tsv",
    "participant_id\tgroup\nsub-01\t7\n"
)]
#[case::sessions(
    "Sessions",
    "suffix == \"sessions\"",
    "sub-01/sub-01_sessions.tsv",
    "session_id\tgroup\nses-1\t7\n"
)]
#[tokio::test]
async fn a_dataset_without_the_overlay_joins_its_catalog(
    #[case] rule: &str,
    #[case] selector: &str,
    #[case] file: &str,
    #[case] tsv: &str,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    for dataset in ["with", "without"] {
        let root = dir.path().join(dataset);
        write(
            &root,
            "dataset_description.json",
            format!(r#"{{"Name": "{dataset}", "BIDSVersion": "1.11.0"}}"#).as_bytes(),
        );
        write(&root, "sub-01/ses-1/anat/sub-01_ses-1_T1w.nii.gz", b"");
        write(&root, "sub-02/ses-1/anat/sub-02_ses-1_T1w.nii.gz", b"");
    }
    write(&dir.path().join("with"), file, tsv.as_bytes());
    let mut overlay = lab_score_overlay("alab", rule, &[selector]);
    // A name that files use, and that SQL reserves.
    overlay.content["objects"]["columns"]["lab_score"]["name"] = json!("group");
    let schema = Schema::load_with_overlays(None, &[overlay])?;
    let db = ingest_with_schema(dir.path().join("with"), schema).await?;

    ingest_with_schema_into(&db, dir.path().join("without"), Schema::load(None)?).await?;

    let rows = texts(
        &db,
        &format!(
            "SELECT concat_ws(' ', dataset_id, participant_id, \"group\") FROM {} ORDER BY ALL",
            rule.to_lowercase()
        ),
    )?;
    assert_eq!(
        rows,
        [
            "with sub-01 7",
            "with sub-02",
            "without sub-01",
            "without sub-02"
        ]
    );
    Ok(())
}

/// A table keeps the columns that the first run gave it. A run with an overlay that has one more
/// stops there. If it went on, the rows of `participants.tsv` would be lost, with only a warning.
#[tokio::test]
async fn a_column_that_the_catalog_lacks_stops_the_run() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write(
        dir.path(),
        "dataset_description.json",
        br#"{"Name": "labtest", "BIDSVersion": "1.11.0"}"#,
    );
    write(dir.path(), "sub-01/anat/sub-01_T1w.nii.gz", b"");
    write(
        dir.path(),
        "participants.tsv",
        b"participant_id\tlab_score\nsub-01\t7\n",
    );
    let overlay = lab_score_overlay("alab", "Participants", &["path == \"/participants.tsv\""]);
    let schema = Schema::load_with_overlays(None, &[overlay])?;
    let db = BidsDb::new(":memory:")?;
    db.create_tables(&Schema::load(None)?)?;

    let error = ingest_with_schema_into(&db, dir.path(), schema)
        .await
        .expect_err("`participants` has no such column");

    let error = format!("{error:#}");
    assert!(error.contains("\"lab_score\""), "{error}");
    Ok(())
}

/// The first line of a `_motion.tsv` is a sample: the names of its columns are in the
/// `_channels.tsv` beside it. An overlay that declares one of those columns does not make that
/// line a header, which would lose the sample without a word.
#[tokio::test]
async fn an_overlay_leaves_a_recording_its_first_sample() -> anyhow::Result<()> {
    let overlay = lab_score_overlay("alab", "LabMotion", &["suffix == \"motion\""]);
    let schema = Schema::load_with_overlays(None, &[overlay])?;
    let dir = tempfile::tempdir()?;
    write(
        dir.path(),
        "dataset_description.json",
        br#"{"Name": "labtest", "BIDSVersion": "1.11.0"}"#,
    );
    write(
        dir.path(),
        "sub-01/motion/sub-01_task-walk_tracksys-imu_channels.tsv",
        b"name\tcomponent\ttype\ttracked_point\tunits\n\
          x\tx\tPOS\tfoot\tm\n\
          lab_score\tn/a\tMISC\tn/a\tn/a\n",
    );
    write(
        dir.path(),
        "sub-01/motion/sub-01_task-walk_tracksys-imu_motion.tsv",
        b"1.0\t7\n3.0\t8\n5.0\t9\n",
    );

    let db = ingest_with_schema(dir.path(), schema).await?;

    let samples: Vec<(String, i64)> = db
        .conn
        .prepare("SELECT other_data->>'x', lab_score FROM motion ORDER BY row_idx")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    assert_eq!(
        samples,
        [("1.0".into(), 7), ("3.0".into(), 8), ("5.0".into(), 9)]
    );
    Ok(())
}

/// BIDS stores a `_motion.tsv` only under `motion/`. Elsewhere the name belongs to whoever wrote
/// the file, such as a pipeline that lists the head motion it estimated, and an overlay can
/// describe it like any table with a header.
#[rstest]
#[case::under_another_datatype("sub-01/func/sub-01_task-rest_motion.tsv")]
#[case::above_the_datatypes("group_motion.tsv")]
#[tokio::test]
async fn an_overlay_may_describe_a_motion_table_with_a_header(
    #[case] file: &str,
) -> anyhow::Result<()> {
    let overlay = lab_score_overlay("alab", "LabMotion", &["suffix == \"motion\""]);
    let schema = Schema::load_with_overlays(None, &[overlay])?;
    let dir = tempfile::tempdir()?;
    write(
        dir.path(),
        "dataset_description.json",
        br#"{"Name": "labtest", "BIDSVersion": "1.11.0"}"#,
    );
    write(dir.path(), file, b"rot_x\tlab_score\n0.1\t7\n0.2\t8\n");

    let db = ingest_with_schema(dir.path(), schema).await?;

    let scores: Vec<i64> = db
        .conn
        .prepare("SELECT lab_score FROM motion ORDER BY row_idx")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(scores, [7, 8]);
    Ok(())
}

/// A `channels.tsv` above the datatype folders applies to the EEG runs below it, however far, so
/// its rows belong with their channels. An overlay's rule may match it under `anat` too, or only
/// there, and that must neither draw the file into the overlay's table nor leave it out of the
/// catalog.
#[rstest]
#[case::under_every_datatype(&["suffix == \"channels\""])]
#[case::under_another_datatype(&["suffix == \"channels\"", "datatype == \"anat\""])]
#[tokio::test]
async fn an_inherited_file_goes_to_the_table_bids_names(
    #[case] selectors: &[&str],
    #[values("eeg", "anat/eeg")] eeg: &str,
) -> anyhow::Result<()> {
    let overlay = lab_score_overlay("alab", "LabChannels", selectors);
    let schema = Schema::load_with_overlays(None, &[overlay])?;
    let dir = tempfile::tempdir()?;
    write(
        dir.path(),
        "dataset_description.json",
        br#"{"Name": "labtest", "BIDSVersion": "1.11.0"}"#,
    );
    let run = format!("sub-01/{eeg}/sub-01_task-rest_eeg.edf");
    write(dir.path(), &run, b"");
    write(dir.path(), "sub-01/anat/sub-01_T1w.nii.gz", b"");
    write(
        dir.path(),
        "sub-01/sub-01_task-rest_channels.tsv",
        b"name\ttype\tunits\nCz\tEEG\tuV\n",
    );

    let db = ingest_with_schema(dir.path(), schema).await?;

    assert_eq!(count(&db, "eeg_channels")?, 1);
    Ok(())
}

/// An overlay's table is keyed the way the base schema's are, because the key comes from the
/// rule's `index_columns` and not from the table's name. So the second row for group 2 adds
/// none. The key here is a number under a header that SQL reserves, so it has to be typed and
/// quoted like any other column, and a value that is no number leaves its row without a key.
/// Where the other columns of the file are not stored, the table has no column but its key.
#[rstest]
#[case::with_other_data("store")]
#[case::with_nothing_but_the_key("catalog")]
#[tokio::test]
async fn an_overlay_may_declare_a_table_keyed_by_its_index_columns(
    #[case] undeclared: &str,
) -> anyhow::Result<()> {
    let overlay = AppliedOverlay {
        source: "labtest".to_string(),
        content: serde_json::json!({
            "objects": {
                "columns": {
                    "group__labtest": {
                        "name": "group",
                        "display_name": "Group",
                        "description": "The number of a study group.\n",
                        "type": "integer"
                    }
                }
            },
            "rules": {
                "tabular_data": {
                    "labtest": {
                        "Groups": {
                            "selectors": ["path == \"/groups.tsv\""],
                            "columns": { "group__labtest": "required" },
                            "index_columns": ["group__labtest"],
                            "additional_columns": "allowed"
                        }
                    }
                }
            }
        }),
    };
    let ingestion = Ingestion::from_sources(&[
        bids_schema::bundled_ingestion_source("base").unwrap(),
        &format!(
            r#"{{ "IngestionSchemaVersion": "0.1.0",
                 "tables": {{ "groups": {{ "undeclared": "{undeclared}" }} }} }}"#
        ),
    ])?;
    let schema = Schema::load_full(None, &[overlay], ingestion, &[])?;
    let dir = tempfile::tempdir()?;
    write(
        dir.path(),
        "dataset_description.json",
        br#"{"Name": "labtest", "BIDSVersion": "1.11.0"}"#,
    );
    write(
        dir.path(),
        "groups.tsv",
        b"group\tlabel\n1\ta\n2\tb\n2\tc\nx\td\n",
    );

    let db = ingest_with_schema(dir.path(), schema).await?;

    let groups: Vec<i64> = db
        .conn
        .prepare("SELECT \"group\" FROM groups ORDER BY 1")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(groups, [1, 2]);
    Ok(())
}

/// An overlay that declares a field for `dataset_description.json` gives it a column there. The
/// rule is one of the overlay's own, because what makes a rule count is the file it selects and
/// not what it or its group is called.
#[test]
fn an_overlay_may_declare_a_dataset_description_field() {
    let overlay = AppliedOverlay {
        source: "labtest".to_string(),
        content: serde_json::json!({
            "objects": {
                "metadata": {
                    "LabProtocol": {
                        "name": "LabProtocol",
                        "display_name": "Lab protocol",
                        "description": "The protocol the dataset was acquired under.\n",
                        "type": "string"
                    }
                }
            },
            "rules": {
                "json": {
                    "labtest": {
                        "lab_description": {
                            "selectors": ["path == \"/dataset_description.json\""],
                            "fields": { "LabProtocol": "optional" }
                        }
                    }
                }
            }
        }),
    };

    let schema = Schema::load_with_overlays(None, &[overlay]).expect("overlay loads");

    assert!(schema.declares("dataset_description", "LabProtocol"));
}
