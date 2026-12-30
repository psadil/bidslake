//! Layout-adapter integration tests for FSL's FEAT/MELODIC/FIX output tree.
//!
//! A FEAT directory is named after the BIDS stem of the run it was built from
//! (`sub-01_ses-V1_task-rest_run-01_desc-preproc_bold/`), and everything inside it is
//! identified by *position* rather than by name — `reg/highres.nii.gz`,
//! `filtered_func_data.ica/melodic_mix`. So the unit's entities come from the directory
//! and each file's role comes from the projection.
//!
//! The tree is mostly scratch: a real FIX run leaves ~230 intermediates in `fix/` alone,
//! which is why the ingestion fragment's job here is mainly to `ignore`.

mod common;

use bidslake::db::BidsDb;
use common::{
    assert_same_contents, contents, ingest_in_parts_into, ingest_with_adapters,
    ingest_with_adapters_and_ingestion_into, ingest_with_adapters_as, ingest_with_adapters_into,
    texts, write,
};
use rstest::rstest;
use std::path::Path;

const UNIT: &str = "sub-01_ses-V1_task-rest_run-01_desc-preproc_bold";
/// A second unit, sessionless and runless, to pin the optional groups in the templates.
const BARE: &str = "sub-02_task-cuff_desc-preproc_bold";

/// Where the motion parameters sit inside a unit.
const MCF_PAR_PATH: &str = "mc/prefiltered_func_data_mcf.par";

/// Where the per-component variance table sits inside a unit.
const ICSTATS_PATH: &str = "filtered_func_data.ica/melodic_ICstats";

/// An ingestion fragment that makes `feat_motion` unordered, which no bundled matrix table is.
/// Merged after the adapter's own, it also takes the table out of `timeseries`, because rows
/// without an order have no volume to be listed by.
const UNORDERED_MOTION: &str = r#"{
  "IngestionSchemaVersion": "0.1.0",
  "rules": [],
  "tables": { "feat_motion": { "ordered": false, "describes": { "association": "feat_motion" } } }
}"#;

/// Two components of ICstats in `melodic`'s own output format (double-space separated,
/// trailing pair before the newline), columns in the order its report prints them:
/// % of explained variance, % of total variance, then % signal change at the positive
/// and negative peak voxels. Explained > total (the PCA kept less than everything) and
/// the last column negative — so a read that scrambled the order fails on the values.
const ICSTATS: &[u8] = b"57.2  24.8  12.3  -8.1  \n42.8  18.6  9.9  -5.5  \n";

/// Three volumes of motion in `mcflirt`'s own output format: fields separated by two spaces
/// with a trailing pair before the newline, values at the default `ostream` precision of six
/// significant figures (so a small one prints in scientific notation), and rotations — the
/// first three, in radians — two orders of magnitude smaller than the translations that follow
/// in mm. That last part is the point: a read that swapped the two halves would fail here
/// rather than merely look odd.
const MCF_PAR: &[u8] = b"-0.00123456  0.00234567  -1.23456e-05  0.123456  -0.234567  1.23456  \n\
                         0.000234567  -0.00345678  2.34567e-05  -0.345678  0.456789  -2.34567  \n\
                         0  0  0  0  0  0  \n";

fn write_feat_tree(root: &Path) {
    for (rel, body) in [
        // -- the outputs that matter -------------------------------------------------
        ("filtered_func_data.nii.gz", &b"nii"[..]),
        ("filtered_func_data_clean.nii.gz", b"nii"),
        ("filtered_func_data_clean_vn.nii.gz", b"nii"),
        ("mask.nii.gz", b"nii"),
        ("filtered_func_data.ica/melodic_mix", b"1 2\n3 4\n"),
        ("filtered_func_data.ica/melodic_FTmix", b"1 2\n3 4\n"),
        (ICSTATS_PATH, ICSTATS),
        ("filtered_func_data.ica/melodic_IC.nii.gz", b"nii"),
        ("filtered_func_data.ica/melodic_oIC.nii.gz", b"nii"),
        ("filtered_func_data.ica/mean.nii.gz", b"nii"),
        ("fix/features.csv", b"a,b\n1,2\n"),
        (MCF_PAR_PATH, MCF_PAR),
        // The two settings FIX reads from a FEAT design: the highpass its motion features
        // assume. A tree MELODIC wrote outside FEAT carries only these lines.
        (
            "design.fsf",
            b"set fmri(temphp_yn) 1\nset fmri(paradigm_hp) 100\n",
        ),
        ("fix4melview_UKBiobank_thr1.txt", b"1, Signal\n"),
        ("fix4melview_UKBiobank_thr1_psadil.txt", b"1, Signal\n"),
        // A second automatic labelling, from a training set whose name carries an
        // underscore. 7 of the 9 models FSL ships are spelled this way, so this is the
        // common case rather than the exotic one.
        ("fix4melview_HCP25_hp2000_thr10.txt", b"1, Signal\n"),
        ("reg/example_func.nii.gz", b"nii"),
        ("reg/highres.nii.gz", b"nii"),
        ("reg/standard.nii.gz", b"nii"),
        ("reg/highres_pveseg.nii.gz", b"nii"),
        ("reg/example_func2highres.mat", b"1 0 0 0\n"),
        ("reg/highres2example_func.mat", b"1 0 0 0\n"),
        ("reg/highres2standard.mat", b"1 0 0 0\n"),
        ("reg/standard2highres.mat", b"1 0 0 0\n"),
        ("reg/highres2standard_warp.nii.gz", b"nii"),
        ("reg/example_func2standard_warp.nii.gz", b"nii"),
        // -- scratch: everything below must be ignored --------------------------------
        ("fix/icmap0.nii.gz", b"nii"),
        ("fix/edge1.nii.gz", b"nii"),
        ("mc/prefiltered_func_data_mcf_conf.nii.gz", b"nii"),
        ("filtered_func_data.ica/melodic_pcaD", b"junk"),
        ("filtered_func_data.ica/eigenvalues_percent", b"junk"),
        ("filtered_func_data.ica/Noise__inv.nii.gz", b"nii"),
        ("filtered_func_data.ica/log.txt", b"log"),
        ("pyfix.log", b"log"),
    ] {
        write(root, &format!("{UNIT}/{rel}"), body);
    }
    write(root, &format!("{BARE}/mask.nii.gz"), b"nii");
    write(root, &format!("{BARE}/fix/icmap0.nii.gz"), b"nii");
}

/// The same tree with a different motion file, for the cases where the file's *contents* are
/// what is under test.
fn write_feat_tree_with_par(root: &Path, par: &[u8]) {
    write_feat_tree(root);
    write(root, &format!("{UNIT}/{MCF_PAR_PATH}"), par);
}

/// The same tree with a different ICstats, for the shorter legitimate variants.
fn write_feat_tree_with_icstats(root: &Path, icstats: &[u8]) {
    write_feat_tree(root);
    write(root, &format!("{UNIT}/{ICSTATS_PATH}"), icstats);
}

/// Each FEAT slot is reachable by what it *is*, not by where it sits.
#[rstest]
#[case("bold", "clean", 1)]
#[case("bold", "filtered", 1)]
// The mask is the one slot both units write, so it is the only count above one.
#[case("mask", "brain", 2)]
#[case("mixing", "MELODIC", 1)]
#[case("spectrum", "MELODIC", 1)]
#[case("metrics", "MELODIC", 1)]
#[case("metrics", "fix", 1)]
#[case("timeseries", "motion", 1)]
#[case("design", "FEAT", 1)]
#[case("components", "IC", 1)]
#[case("components", "oIC", 1)]
#[case("boldref", "exfunc", 1)]
#[case("boldref", "mean", 1)]
#[case("dseg", "pveseg", 1)]
#[case("T1w", "standard", 1)]
#[case("T1w", "brain", 1)]
// Two automatic labellings (one per training set), one hand-edited.
#[case("classification", "auto", 2)]
#[case("classification", "manual", 1)]
#[tokio::test]
async fn feat_roles_are_projected_onto_bids_concepts(
    #[case] suffix: &str,
    #[case] desc: &str,
    #[case] want: i64,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let got: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE datatype IS NOT NULL AND suffix = ? AND \"desc\" = ?",
        duckdb::params![suffix, desc],
        |r| r.get(0),
    )?;

    assert_eq!(got, want, "suffix={suffix} desc={desc}");
    Ok(())
}

/// FIX's noise map has the name of the cleaned run and one more part (`_vn`), but it is a single
/// volume: the standard deviation of the noise over time. A query for the run in its `bold` forms
/// would take it for a third one.
#[tokio::test]
async fn the_noise_map_is_not_a_bold_image() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let suffix: Option<String> = db.conn.query_row(
        "SELECT suffix FROM all_files WHERE \"desc\" = 'cleanvn'",
        [],
        |r| r.get(0),
    )?;

    assert_ne!(suffix.as_deref(), Some("bold"));
    Ok(())
}

/// The unit's entities come from the directory name, not from any file inside it.
#[tokio::test]
async fn unit_entities_come_from_the_directory_name() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let (sub, ses, task, run): (String, String, String, String) = db.conn.query_row(
        "SELECT sub, ses, task, run FROM all_files WHERE datatype IS NOT NULL AND suffix = 'mixing'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;

    assert_eq!(
        (sub.as_str(), ses.as_str(), task.as_str(), run.as_str()),
        ("01", "V1", "rest", "01")
    );
    Ok(())
}

/// ...and the optional groups in the templates hold, so a directory naming neither a
/// session nor a run still resolves rather than failing to match.
#[tokio::test]
async fn a_sessionless_runless_unit_still_resolves() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let bare: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE datatype IS NOT NULL AND sub = '02' AND ses IS NULL AND run IS NULL \
         AND task = 'cuff' AND suffix = 'mask'",
        [],
        |r| r.get(0),
    )?;

    assert_eq!(bare, 1, "sessionless/runless FEAT dir still resolves");
    Ok(())
}

/// FSL names transforms `<from>2<to>`, which is exactly the `from`/`to` pair BIDS
/// derivatives use — so a FEAT registration directory becomes queryable by direction
/// rather than by filename, with the affine and the warp distinguished by extension.
#[rstest]
#[case("exfunc", "highres", ".mat")]
#[case("highres", "exfunc", ".mat")]
#[case("highres", "standard", ".mat")]
#[case("standard", "highres", ".mat")]
// The same direction as an affine above, told apart by extension alone.
#[case("highres", "standard", ".nii.gz")]
#[case("exfunc", "standard", ".nii.gz")]
#[tokio::test]
async fn registration_transforms_carry_from_and_to(
    #[case] from: &str,
    #[case] to: &str,
    #[case] ext: &str,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let got: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE datatype IS NOT NULL AND suffix = 'xfm' \
         AND \"from\" = ? AND \"to\" = ? AND extension = ? AND mode = 'image'",
        duckdb::params![from, to, ext],
        |r| r.get(0),
    )?;

    assert_eq!(got, 1, "{from} -> {to} ({ext})");
    Ok(())
}

/// A hand-edited classification is the scientifically valuable artifact in this tree, and it
/// differs from the automatic one only by a trailing `_<rater>`. BIDS has no entity for a
/// rater, so the distinction lands in `desc` instead: `desc-manual` is a reviewed unit, and
/// its absence is what marks one as not yet reviewed. That is a closed two-value vocabulary,
/// so the query needs no advance knowledge of the site's rater labels.
#[tokio::test]
async fn desc_separates_hand_classification_from_automatic() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let reviewed: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE datatype IS NOT NULL AND suffix = 'classification' \
         AND \"desc\" = 'manual'",
        [],
        |r| r.get(0),
    )?;
    let automatic: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE datatype IS NOT NULL AND suffix = 'classification' \
         AND \"desc\" = 'auto'",
        [],
        |r| r.get(0),
    )?;

    assert_eq!((reviewed, automatic), (1, 2));
    Ok(())
}

/// The training set and the threshold stay in the filename and reach no entity, because
/// neither can be one: a BIDS label is alphanumeric, and 7 of the 9 models FSL ships spell
/// their name with an underscore. Matching the model name *without* capturing it is what
/// makes those seven classify — bound to `desc`, the alphanumeric capture matched none of
/// them, so the common case was the unrecognized one.
#[tokio::test]
async fn an_underscored_training_set_still_classifies() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let got: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE datatype IS NOT NULL AND suffix = 'classification' \
         AND \"desc\" = 'auto' AND file_path LIKE '%/fix4melview_HCP25_hp2000_thr10.txt'",
        [],
        |r| r.get(0),
    )?;

    assert_eq!(got, 1);
    Ok(())
}

/// Most of a FEAT tree is intermediates. They must be recognized (so they are not treated
/// as stray BIDS files) and then dropped — otherwise a single run contributes hundreds of
/// meaningless registry rows.
#[rstest]
#[case("%/fix/icmap0.nii.gz")]
#[case("%/fix/edge1.nii.gz")]
#[case("%/mc/prefiltered_func_data_mcf_conf.nii.gz")]
#[case("%/melodic_pcaD")]
#[case("%/eigenvalues_percent")]
#[case("%/Noise__inv.nii.gz")]
#[case("%/filtered_func_data.ica/log.txt")]
#[case("%/pyfix.log")]
#[tokio::test]
async fn scratch_is_ignored_not_cataloged(#[case] pattern: &str) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let got: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE datatype IS NOT NULL AND file_path LIKE ?",
        duckdb::params![pattern],
        |r| r.get(0),
    )?;

    assert_eq!(got, 0, "scratch should not be cataloged: {pattern}");
    Ok(())
}

/// The motion parameters are a table, not a path: one row per volume, read by the `matrix`
/// engine from a file with no header at all.
#[tokio::test]
async fn motion_parameters_are_read_into_a_table() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let rows: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM feat_motion", [], |r| r.get(0))?;

    assert_eq!(rows, 3, "one row per volume in the .par");
    Ok(())
}

/// Nothing in the file says which column is which — `mcflirt` writes six bare numbers — so the
/// mapping comes from the order the schema declares, and that order is FSL's: three rotations
/// (radians), then three translations (mm). The reverse of fMRIPrep's confounds, which is
/// exactly why it is worth pinning value by value.
#[rstest]
#[case("rot_x", -0.00123456)]
#[case("rot_y", 0.00234567)]
#[case("rot_z", -1.23456e-05)]
#[case("trans_x", 0.123456)]
#[case("trans_y", -0.234567)]
#[case("trans_z", 1.23456)]
#[tokio::test]
async fn motion_columns_follow_mcflirts_order(
    #[case] column: &str,
    #[case] want: f64,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    // `line` is what the reader calls the text of a line. A folder's name must not replace it.
    let root = dir.path().join("line=9");
    write_feat_tree(&root);
    let db = ingest_with_adapters(&root, &["feat"]).await?;

    let got: f64 = db.conn.query_row(
        &format!("SELECT {column} FROM feat_motion WHERE row_idx = 0"),
        [],
        |r| r.get(0),
    )?;

    assert!((got - want).abs() < 1e-12, "{column}: {got} != {want}");
    Ok(())
}

/// `row_idx` is the volume ordinal, so it runs densely from zero in file order — which is what
/// makes the table joinable to the image frame by frame.
#[tokio::test]
async fn row_idx_is_the_volume_ordinal() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let trace: Vec<(i64, f64)> = db
        .conn
        .prepare("SELECT row_idx, trans_z FROM feat_motion ORDER BY row_idx")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;

    assert_eq!(trace, vec![(0, 1.23456), (1, -2.34567), (2, 0.0)]);
    Ok(())
}

/// A line that is too short, or that is not numbers at all, becomes a NULL row rather than no
/// row. Dropping it would slide every later volume one frame earlier against the image the rows
/// describe — a silent error, where a hole in the trace is a visible one.
#[rstest]
#[case::too_short("1  2  3\n")]
#[case::not_numbers("not  a  number  at  all  here\n")]
#[tokio::test]
async fn a_malformed_line_keeps_its_ordinal(#[case] bad: &str) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let par = format!("1  2  3  4  5  6\n{bad}7  8  9  10  11  12\n");
    write_feat_tree_with_par(dir.path(), par.as_bytes());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let trace: Vec<Option<f64>> = db
        .conn
        .prepare("SELECT trans_z FROM feat_motion ORDER BY row_idx")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;

    assert_eq!(trace, vec![Some(6.0), None, Some(12.0)]);
    Ok(())
}

/// Blank lines are not volumes. A trailing newline is the common case and must not add a row
/// of NULLs at the end of every motion trace.
#[tokio::test]
async fn blank_lines_are_not_volumes() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree_with_par(dir.path(), b"\n1  2  3  4  5  6\n\n7  8  9  10  11  12\n\n");
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let rows: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM feat_motion", [], |r| r.get(0))?;

    assert_eq!(rows, 2, "two data lines amongst three blanks");
    Ok(())
}

/// The rows carry no subject of their own — they key on the `.par` file, and the file's
/// concepts come from the registry (docs/adr/0006). So the question "whose motion is this?" is
/// a join, and it is the same join for any producer's timeseries table.
#[tokio::test]
async fn motion_rows_reach_their_subject_through_the_registry() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let (sub, ses, task, run, desc): (String, String, String, String, String) = db.conn.query_row(
        "SELECT f.sub, f.ses, f.task, f.run, f.\"desc\" \
         FROM feat_motion m JOIN all_files f USING (file_id) WHERE m.row_idx = 0",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;

    assert_eq!(
        (
            sub.as_str(),
            ses.as_str(),
            task.as_str(),
            run.as_str(),
            desc.as_str()
        ),
        ("01", "V1", "rest", "01", "motion")
    );
    Ok(())
}

/// `timeseries` lists the motion by the images it was estimated from: the run before FIX cleaned it
/// and after. The other images of the unit are single volumes, so no row is about them.
#[tokio::test]
async fn motion_is_listed_for_each_series_of_the_run() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let volumes = texts(
        &db,
        "SELECT concat_ws(': ', file_path, count(*)) \
         FROM timeseries JOIN file_registry USING (file_id) GROUP BY file_path ORDER BY ALL",
    )?;

    assert_eq!(
        volumes,
        [
            format!("{UNIT}/filtered_func_data.nii.gz: 3"),
            format!("{UNIT}/filtered_func_data_clean.nii.gz: 3"),
        ]
    );
    Ok(())
}

/// Two FEAT directories can be of one run, say with other smoothing. The term map gives their files
/// the same labels, so it is the directory that says whose motion a file has.
#[tokio::test]
async fn an_image_has_the_motion_of_its_own_directory() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    for (unit, par) in [
        ("sub-01_task-rest_desc-a_bold", "0 0 0 0 0 1\n"),
        ("sub-01_task-rest_desc-b_bold", "0 0 0 0 0 2\n"),
    ] {
        write(
            dir.path(),
            &format!("{unit}/filtered_func_data.nii.gz"),
            b"nii",
        );
        write(
            dir.path(),
            &format!("{unit}/{MCF_PAR_PATH}"),
            par.as_bytes(),
        );
    }
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let motion = texts(
        &db,
        "SELECT concat_ws(': ', file_path, trans_z) \
         FROM timeseries JOIN file_registry USING (file_id) ORDER BY ALL",
    )?;

    assert_eq!(
        motion,
        [
            "sub-01_task-rest_desc-a_bold/filtered_func_data.nii.gz: 1.0",
            "sub-01_task-rest_desc-b_bold/filtered_func_data.nii.gz: 2.0",
        ]
    );
    Ok(())
}

/// What the view is for: a question about head motion does not have to name the pipeline. Here
/// fMRIPrep and FEAT made the same estimate, which fMRIPrep writes under a header and FEAT as bare
/// numbers.
///
/// The second run is given only FEAT's adapter, and the view keeps the rows of fMRIPrep's table.
#[tokio::test]
async fn one_question_covers_feat_and_fmriprep() -> anyhow::Result<()> {
    let (fmriprep, feat) = (tempfile::tempdir()?, tempfile::tempdir()?);
    write(
        fmriprep.path(),
        "dataset_description.json",
        br#"{"Name": "fMRIPrep", "BIDSVersion": "1.11.1", "DatasetType": "derivative"}"#,
    );
    let run = "sub-01/ses-V1/func/sub-01_ses-V1_task-rest_run-01";
    write(
        fmriprep.path(),
        &format!("{run}_desc-preproc_bold.nii.gz"),
        b"nii",
    );
    write(
        fmriprep.path(),
        &format!("{run}_desc-confounds_timeseries.tsv"),
        b"trans_z\trot_y\n1.23456\t0.00234567\n-2.34567\t-0.00345678\n0\t0\n",
    );
    write_feat_tree(feat.path());
    let db =
        ingest_with_adapters_as(fmriprep.path(), &["fmriprep", "feat"], "from-fmriprep").await?;

    ingest_with_adapters_into(&db, feat.path(), &["feat"], Some("from-feat")).await?;

    let motion = texts(
        &db,
        "SELECT concat_ws(' ', dataset_id, \"desc\", min(trans_z), max(rot_y)) \
         FROM timeseries JOIN all_files USING (file_id) \
         WHERE sub = '01' AND ses = 'V1' AND task = 'rest' AND run = '01' \
         GROUP BY dataset_id, \"desc\" ORDER BY ALL",
    )?;
    assert_eq!(
        motion,
        [
            "from-feat clean -2.34567 0.00234567",
            "from-feat filtered -2.34567 0.00234567",
            "from-fmriprep preproc -2.34567 0.00234567",
        ]
    );
    Ok(())
}

/// The motion file lies below the images it is about (`mc/`), so with parts this small it is not in
/// the part of its images.
#[rstest]
#[tokio::test]
async fn indexing_in_parts_changes_nothing(
    #[values(1, 4, 9)] part_files: usize,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let (whole, parts) = (BidsDb::new(":memory:")?, BidsDb::new(":memory:")?);
    ingest_in_parts_into(&whole, dir.path(), &["feat"], 1_000_000).await?;

    ingest_in_parts_into(&parts, dir.path(), &["feat"], part_files).await?;

    assert_same_contents(&whole, &parts)
}

/// A second run over the same files leaves the catalog as it was, the links from the images to
/// their motion included.
#[tokio::test]
async fn indexing_again_changes_nothing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters_as(dir.path(), &["feat"], "feat").await?;
    let before = contents(&db)?;

    ingest_with_adapters_into(&db, dir.path(), &["feat"], Some("feat")).await?;

    assert_eq!(contents(&db)?, before);
    Ok(())
}

/// A file whose contents were read says so in the registry. It used to be cataloged, and the
/// status is the only place the difference shows.
#[tokio::test]
async fn a_read_par_is_recorded_ingested() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let status: String = db.conn.query_row(
        "SELECT status FROM file_registry WHERE file_path LIKE ?",
        duckdb::params![format!("%/{MCF_PAR_PATH}")],
        |r| r.get(0),
    )?;

    assert_eq!(status, "ingested");
    Ok(())
}

/// `feat_motion` is per-row and so carries no primary key: a second ingest does not conflict,
/// it doubles the table. The `matrix` engine clears the file's rows first, and this is what
/// says so.
#[tokio::test]
async fn reindexing_does_not_duplicate_motion_rows() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = BidsDb::new(":memory:")?;
    ingest_with_adapters_into(&db, dir.path(), &["feat"], None).await?;
    ingest_with_adapters_into(&db, dir.path(), &["feat"], None).await?;

    let rows: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM feat_motion", [], |r| r.get(0))?;

    assert_eq!(rows, 3, "a re-index replaces the file's rows");
    Ok(())
}

/// One unreadable motion file must cost only its own rows, not the ingest. A window of `.par`
/// files is checked as one read before its batched insert, and a window whose read will not open
/// falls back to the per-file path — because the batched insert, failing on a file DuckDB cannot
/// open, would abort the whole ingest transaction. So the check has to reach every file, and a
/// check that stopped after the first rows let an unreadable file further down through. Here it
/// sits 50th of 60, for both read shapes. A check that stopped early missed it in the unordered
/// read on every run with DuckDB on 18 threads, and in the ordered read on every run on 2 or 4.
/// No bundled matrix table is unordered, so a fragment makes `feat_motion` one. A full window,
/// where an early stop missed the last file at every thread count tried up to 64, is too slow to
/// ingest here; the check's reach across one is pinned in
/// `the_matrix_preflight_reaches_the_last_file_of_a_window`.
///
/// The registry has to name the file that lost its rows: it used to stay `ingested`, with nothing
/// on stderr, so the loss looked like an empty file that was read. Unix-only: the file is made
/// unreadable through its permissions.
#[cfg(unix)]
#[rstest]
#[case::ordered(&[])]
#[case::unordered(&[UNORDERED_MOTION])]
#[tokio::test]
async fn an_unreadable_par_costs_only_its_own_rows(
    #[case] ingestion: &[&str],
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    let units: Vec<String> = (1..=60)
        .map(|i| format!("sub-{i:02}_task-rest_desc-preproc_bold"))
        .collect();
    for unit in &units {
        write(dir.path(), &format!("{unit}/{MCF_PAR_PATH}"), MCF_PAR);
    }
    let unreadable = dir.path().join(&units[49]).join(MCF_PAR_PATH);
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))?;
    if std::fs::File::open(&unreadable).is_ok() {
        // Permissions do not bind this user (root), so the file is not unreadable after all.
        return Ok(());
    }

    let db = BidsDb::new(":memory:")?;
    ingest_with_adapters_and_ingestion_into(&db, dir.path(), &["feat"], None, ingestion).await?;

    let (rows, files): (i64, i64) = db.conn.query_row(
        "SELECT COUNT(*), COUNT(DISTINCT file_id) FROM feat_motion",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(
        (rows, files),
        (59 * 3, 59),
        "every readable .par keeps its rows"
    );

    let failed: Vec<String> = db
        .conn
        .prepare("SELECT file_path FROM file_registry WHERE status = 'failed'")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(
        failed,
        [format!("{}/{MCF_PAR_PATH}", units[49])],
        "the unreadable .par is recorded failed, and nothing else is"
    );
    let ingested: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM file_registry WHERE status = 'ingested' AND file_path LIKE ?",
        duckdb::params![format!("%/{MCF_PAR_PATH}")],
        |r| r.get(0),
    )?;
    assert_eq!(ingested, 59, "every readable .par is recorded ingested");
    Ok(())
}

/// A `.par` that turns unreadable before a re-index keeps none of the rows the earlier index read
/// from it. Its status now says `failed`, and old rows under that status would pass for what
/// this run read. Unix-only, as above.
#[cfg(unix)]
#[tokio::test]
async fn a_par_unreadable_on_reindex_keeps_no_stale_rows() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = BidsDb::new(":memory:")?;
    ingest_with_adapters_into(&db, dir.path(), &["feat"], None).await?;
    let par = dir.path().join(UNIT).join(MCF_PAR_PATH);
    std::fs::set_permissions(&par, std::fs::Permissions::from_mode(0o000))?;
    if std::fs::File::open(&par).is_ok() {
        // Permissions do not bind this user (root), so the file is not unreadable after all.
        return Ok(());
    }

    ingest_with_adapters_into(&db, dir.path(), &["feat"], None).await?;

    let (status, rows): (String, i64) = db.conn.query_row(
        "SELECT r.status, COUNT(m.file_id) FROM file_registry r \
         LEFT JOIN feat_motion m USING (file_id) WHERE r.file_path = ? GROUP BY r.status",
        duckdb::params![format!("{UNIT}/{MCF_PAR_PATH}")],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!((status.as_str(), rows), ("failed", 0));
    Ok(())
}

/// A window whose batched insert fails records all of its files `failed`, as a failed tabular
/// batch does. Here the catalog has lost a column of `feat_motion` since its first index, as one
/// built under an older schema could lack it. Both files read fine, so the window's preflight
/// passes, and DuckDB then refuses the insert at bind time. A binder error leaves the ingest
/// transaction usable, so the run can still record the loss.
#[tokio::test]
async fn a_failed_batched_insert_records_its_window_failed() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    write(dir.path(), &format!("{BARE}/{MCF_PAR_PATH}"), MCF_PAR);
    let db = BidsDb::new(":memory:")?;
    ingest_with_adapters_into(&db, dir.path(), &["feat"], None).await?;
    db.conn
        .execute_batch("ALTER TABLE feat_motion DROP COLUMN trans_x")?;

    ingest_with_adapters_into(&db, dir.path(), &["feat"], None).await?;

    let statuses: Vec<String> = db
        .conn
        .prepare("SELECT status FROM file_registry WHERE file_path LIKE ? ORDER BY file_path")?
        .query_map(duckdb::params![format!("%/{MCF_PAR_PATH}")], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(statuses, ["failed", "failed"]);
    let rows: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM feat_motion", [], |r| r.get(0))?;
    assert_eq!(
        rows, 0,
        "the window's earlier rows are cleared, and no new ones land"
    );
    Ok(())
}

/// The per-component variance table is a table too: `melodic_ICstats` is read by the same
/// `matrix` engine as the motion parameters, one row per component.
#[tokio::test]
async fn icstats_are_read_into_a_table() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let rows: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM feat_icstats", [], |r| r.get(0))?;

    assert_eq!(rows, 2, "one row per component in melodic_ICstats");
    Ok(())
}

/// Nothing in the file says which column is which, so the mapping is the declared order —
/// which is the order MELODIC's own report prints (melreport.cc): % of explained variance,
/// % of total variance, then the % signal change at the positive and negative peak voxels.
#[rstest]
#[case("explained_variance", 57.2)]
#[case("total_variance", 24.8)]
#[case("signal_change_pos", 12.3)]
#[case("signal_change_neg", -8.1)]
#[tokio::test]
async fn icstats_columns_follow_melodics_report_order(
    #[case] column: &str,
    #[case] want: f64,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let got: f64 = db.conn.query_row(
        &format!("SELECT {column} FROM feat_icstats WHERE row_idx = 0"),
        [],
        |r| r.get(0),
    )?;

    assert!((got - want).abs() < 1e-12, "{column}: {got} != {want}");
    Ok(())
}

/// `row_idx` is the component ordinal (IC number − 1) — the key that joins a row to the
/// component's spatial map and mixing-matrix column.
#[tokio::test]
async fn icstats_row_idx_is_the_component_ordinal() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let trace: Vec<(i64, f64)> = db
        .conn
        .prepare("SELECT row_idx, explained_variance FROM feat_icstats ORDER BY row_idx")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;

    assert_eq!(trace, vec![(0, 57.2), (1, 42.8)]);
    Ok(())
}

/// MELODIC writes the signal-change pair only when the data are still in memory
/// (`meldata.cc` guards on `Data.Storage()`), so a two-column file is a legitimate
/// variant, not a malformed one: the missing trailing fields read as NULL and the
/// row keeps its variance columns.
#[tokio::test]
async fn a_two_column_icstats_leaves_the_conditional_pair_null() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree_with_icstats(dir.path(), b"57.2  24.8  \n42.8  18.6  \n");
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let (total, sig_pos): (f64, Option<f64>) = db.conn.query_row(
        "SELECT total_variance, signal_change_pos FROM feat_icstats WHERE row_idx = 0",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    assert_eq!((total, sig_pos), (24.8, None));
    Ok(())
}

/// `fix/features.csv` shares the `metrics` suffix but carries a header and a site-varying
/// column set; the extension selector is what keeps it cataloged on disk rather than read
/// into `feat_icstats`.
#[tokio::test]
async fn fix_features_stay_cataloged_not_read() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let status: String = db.conn.query_row(
        "SELECT status FROM file_registry WHERE file_path LIKE '%/fix/features.csv'",
        [],
        |r| r.get(0),
    )?;

    assert_eq!(status, "on_disk");
    Ok(())
}

/// FEAT's motion parameters and fMRIPrep's confounds are the same measurement under different
/// producers, so they are declared from one vocabulary: `trans_x` is one column definition, and
/// a query for it needs no advance knowledge of which tool wrote the run.
#[rstest]
#[case("feat_motion")]
#[case("fmriprep_confounds")]
#[tokio::test]
async fn trans_x_is_one_column_across_producers(#[case] table: &str) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat", "fmriprep"]).await?;

    let sql_type: String = db.conn.query_row(
        "SELECT data_type FROM information_schema.columns \
         WHERE table_name = ? AND column_name = 'trans_x'",
        duckdb::params![table],
        |r| r.get(0),
    )?;

    assert_eq!(sql_type, "DOUBLE", "{table}.trans_x");
    Ok(())
}

/// `mc/`, `fix/` and `filtered_func_data.ica/` hold keepers amongst the scratch, so the
/// ignore rules must discriminate within a directory rather than by prefix alone.
#[rstest]
#[case("%/mc/prefiltered_func_data_mcf.par")]
#[case("%/melodic_mix")]
#[case("%/melodic_FTmix")]
#[case("%/melodic_ICstats")]
#[case("%/filtered_func_data.ica/mean.nii.gz")]
#[case("%/fix/features.csv")]
#[tokio::test]
async fn a_keeper_beside_the_scratch_survives(#[case] keeper: &str) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_feat_tree(dir.path());
    let db = ingest_with_adapters(dir.path(), &["feat"]).await?;

    let got: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE datatype IS NOT NULL AND file_path LIKE ?",
        duckdb::params![keeper],
        |r| r.get(0),
    )?;

    assert_eq!(got, 1, "keeper should survive: {keeper}");
    Ok(())
}
