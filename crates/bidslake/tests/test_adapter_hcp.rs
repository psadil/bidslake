//! Layout-adapter integration tests for the releases of the Human Connectome Project.
//!
//! Nothing in these releases has a BIDS name. A run is a folder whose name has its task and its
//! phase-encoding direction (`tfMRI_WM_LR/`), and the files inside say how they were processed. A
//! subject's folder has raw scans, processed images, surfaces, task statistics and a whole
//! `recon-all` tree in it.
//!
//! Which labels a path gets is pinned path by path in `bids-schema` (`term_map.rs`). These tests
//! index whole subjects, for what only an ingest can show: that the tables fill, that their rows
//! belong to the right images, and that the queries the labels are for find the right files.
//!
//! The subjects are made up, and so is every value.

mod common;

use bidslake::db::BidsDb;
use common::{
    assert_intended_files_are_linked, assert_same_contents, contents, count, ingest_in_parts_into,
    ingest_with_adapters, ingest_with_adapters_as, ingest_with_adapters_into, texts,
};
use rstest::rstest;
use std::path::Path;

/// The folder of a Young Adult subject.
const YA: &str = "000001";
/// The folder of an Aging subject, which also names the visit.
const HCA: &str = "HCA0000001_V1_MR";
/// How a dataset is indexed whose subjects have a `recon-all` tree inside.
const ADAPTERS: [&str; 2] = ["hcp", "freesurfer"];

/// Two volumes: three translations in mm, three rotations in degrees, and how much each changed.
const REGRESSORS: &str = "\
0 0 0 0 0 0 0 0 0 0 0 0
0.1 -0.2 0.3 1.8 -0.9 0.36 0.1 -0.2 0.3 1.8 -0.9 0.36
";

const ASEG_STATS: &str = "\
# ColHeaders  Index SegId NVoxels Volume_mm3 StructName normMean normStdDev normMin normMax normRange
  1  17   4200   4300.2  Left-Hippocampus         70.0   9.0  40 110  70
";

/// One Young Adult subject, with a file of each kind that these tests ask for.
fn write_young_adult(root: &Path) {
    write_files(
        root,
        YA,
        &[
            // -- raw scans ---------------------------------------------------------------
            (
                "unprocessed/3T/tfMRI_WM_LR/000001_3T_tfMRI_WM_LR.nii.gz",
                "",
            ),
            (
                "unprocessed/3T/tfMRI_WM_LR/000001_3T_SpinEchoFieldMap_LR.nii.gz",
                "",
            ),
            (
                "unprocessed/3T/tfMRI_WM_LR/LINKED_DATA/EPRIME/EVs/0bk_body.txt",
                "8\t27.5\t1\n",
            ),
            (
                "unprocessed/3T/tfMRI_WM_LR/LINKED_DATA/EPRIME/EVs/Sync.txt",
                "12.3\n",
            ),
            ("unprocessed/3T/Diffusion/000001_3T_DWI_dir95_LR.nii.gz", ""),
            (
                "unprocessed/3T/Diffusion/000001_3T_DWI_dir95_LR.bval",
                "5 1000\n",
            ),
            (
                "unprocessed/3T/Diffusion/000001_3T_DWI_dir95_LR.bvec",
                "0 1\n0 0\n0 0\n",
            ),
            // -- one processed run, with the text files that describe it ---------------------
            ("MNINonLinear/Results/tfMRI_WM_LR/tfMRI_WM_LR.nii.gz", ""),
            (
                "MNINonLinear/Results/tfMRI_WM_LR/tfMRI_WM_LR_SBRef.nii.gz",
                "",
            ),
            (
                "MNINonLinear/Results/tfMRI_WM_LR/tfMRI_WM_LR_Atlas_MSMAll.dtseries.nii",
                "",
            ),
            (
                "MNINonLinear/Results/tfMRI_WM_LR/Movement_Regressors.txt",
                REGRESSORS,
            ),
            (
                "MNINonLinear/Results/tfMRI_WM_LR/Movement_RelativeRMS.txt",
                "0\n0.05\n",
            ),
            (
                "MNINonLinear/Results/tfMRI_WM_LR/Movement_AbsoluteRMS.txt",
                "0\n0.07\n",
            ),
            (
                "MNINonLinear/Results/tfMRI_WM_LR/tfMRI_WM_LR_CSF.txt",
                "900\n901\n",
            ),
            (
                "MNINonLinear/Results/tfMRI_WM_LR/tfMRI_WM_LR_WM.txt",
                "800\n802\n",
            ),
            (
                "MNINonLinear/Results/tfMRI_WM_LR/EVs/0bk_body.txt",
                "8\t27.5\t1\n",
            ),
            ("MNINonLinear/Results/tfMRI_WM_LR/EVs/Sync.txt", "12.3\n"),
            // -- a cleaned one ---------------------------------------------------------------
            (
                "MNINonLinear/Results/rfMRI_REST1_LR/\
                 rfMRI_REST1_LR_Atlas_MSMAll_hp2000_clean.dtseries.nii",
                "",
            ),
            // -- the statistics of a task ------------------------------------------------------
            (
                "MNINonLinear/Results/tfMRI_WM/tfMRI_WM_hp200_s2_level2_MSMAll.feat/Contrasts.txt",
                "BODY\n2BK-0BK\n",
            ),
            (
                "MNINonLinear/Results/tfMRI_WM/tfMRI_WM_hp200_s2_level2_MSMAll.feat/\
                 GrayordinatesStats/cope1.feat/cope1.dtseries.nii",
                "",
            ),
            (
                "MNINonLinear/Results/tfMRI_WM/tfMRI_WM_hp200_s2_level2_MSMAll.feat/\
                 GrayordinatesStats/cope2.feat/cope1.dtseries.nii",
                "",
            ),
            (
                "MNINonLinear/Results/tfMRI_WM/tfMRI_WM_hp200_s2_level2_MSMAll.feat/\
                 GrayordinatesStats/cope2.feat/zstat1.dtseries.nii",
                "",
            ),
            // -- structure and diffusion ----------------------------------------------------------
            ("MNINonLinear/xfms/acpc_dc2standard.nii.gz", ""),
            (
                "MNINonLinear/fsaverage_LR32k/000001.L.midthickness.32k_fs_LR.surf.gii",
                "",
            ),
            (
                "MNINonLinear/fsaverage_LR32k/000001.thickness.32k_fs_LR.dscalar.nii",
                "",
            ),
            (
                "T1w/fsaverage_LR32k/000001.L.midthickness.32k_fs_LR.surf.gii",
                "",
            ),
            ("T1w/T1w_acpc_dc_restore.nii.gz", ""),
            ("T1w/Diffusion/data.nii.gz", ""),
            ("T1w/Diffusion/bvals", "5 990\n"),
            ("T1w/Diffusion/bvecs", "0 0.9\n0 0.1\n0 0\n"),
            ("T1w/000001/stats/aseg.stats", ASEG_STATS),
            // -- what nobody would look for ----------------------------------------------------
            (
                "MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR_hp2000.ica/\
                 filtered_func_data.ica/report/IC_1.png",
                "",
            ),
            (
                "MNINonLinear/Results/rfMRI_REST1_LR/RestingStateStats/\
                 rfMRI_REST1_LR_Atlas_1_OrigTCS_QC_Summary_Plot.png",
                "",
            ),
            (
                "MEG/Pnoise/datacheck/figures/000001_MEG_2-Pnoise_datacheck_jumps.png",
                "",
            ),
            (
                "MEG/Pnoise/datacheck/provenance/000001_MEG_2-Pnoise_datacheck_info.txt.xml",
                "",
            ),
            ("T1w/Diffusion.bedpostX/logs/000001_bedpostx_gpu.e1-1", ""),
            ("T1w/000001/touch/aparc2aseg.touch", ""),
        ],
    );
}

/// The raw part of an Aging subject. Each scan has its parameters beside it, except one: the first
/// volumes of a run, which are kept one folder down.
fn write_aging_raw(root: &Path) {
    write_files(
        root,
        HCA,
        &[
            (
                "unprocessed/tfMRI_CARIT_PA/HCA0000001_V1_MR_tfMRI_CARIT_PA.nii.gz",
                "",
            ),
            (
                "unprocessed/tfMRI_CARIT_PA/HCA0000001_V1_MR_tfMRI_CARIT_PA.json",
                r#"{"RepetitionTime": 0.8}"#,
            ),
            (
                "unprocessed/tfMRI_CARIT_PA/HCA0000001_V1_MR_SpinEchoFieldMap2_AP.nii.gz",
                "",
            ),
            (
                "unprocessed/tfMRI_CARIT_PA/HCA0000001_V1_MR_SpinEchoFieldMap2_AP.json",
                r#"{"RepetitionTime": 8.0}"#,
            ),
            (
                "unprocessed/tfMRI_CARIT_PA/OTHER_FILES/\
                 HCA0000001_V1_MR_tfMRI_CARIT_PA_InitialFrames.nii.gz",
                "",
            ),
            (
                "unprocessed/tfMRI_CARIT_PA/LINKED_DATA/PSYCHOPY/EVs/go.txt",
                "8\t1\t1\n",
            ),
        ],
    );
}

/// The processed part of the same subject, which is another download.
fn write_aging_processed(root: &Path) {
    write_files(
        root,
        HCA,
        &[
            (
                "MNINonLinear/Results/tfMRI_CARIT_PA/tfMRI_CARIT_PA.nii.gz",
                "",
            ),
            (
                "MNINonLinear/Results/tfMRI_CARIT_PA/Movement_Regressors.txt",
                REGRESSORS,
            ),
            (
                "MNINonLinear/Results/tfMRI_CARIT_PA/EVs/go.txt",
                "8\t1\t1\n",
            ),
        ],
    );
}

fn write_files(root: &Path, folder: &str, files: &[(&str, &str)]) {
    for (path, content) in files {
        common::write(root, &format!("{folder}/{path}"), content.as_bytes());
    }
}

/// A catalog of the Young Adult subject.
async fn young_adult() -> anyhow::Result<BidsDb> {
    let dir = tempfile::tempdir()?;
    write_young_adult(dir.path());
    ingest_with_adapters(dir.path(), &ADAPTERS).await
}

/// What the labels are for: one question in BIDS terms finds one file, whatever HCP calls it.
#[rstest]
#[case::a_cleaned_run_on_the_surface(
    "task = 'rest' AND space = 'fsLR' AND \"desc\" = 'MSMAllhp2000clean' \
     AND extension = '.dtseries.nii'",
    "MNINonLinear/Results/rfMRI_REST1_LR/rfMRI_REST1_LR_Atlas_MSMAll_hp2000_clean.dtseries.nii"
)]
#[case::a_preprocessed_run(
    "suffix = 'bold' AND space = 'MNI152NLin6Asym' AND \"desc\" = 'preproc'",
    "MNINonLinear/Results/tfMRI_WM_LR/tfMRI_WM_LR.nii.gz"
)]
#[case::a_raw_run(
    "suffix = 'bold' AND task = 'WM' AND space IS NULL",
    "unprocessed/3T/tfMRI_WM_LR/000001_3T_tfMRI_WM_LR.nii.gz"
)]
#[case::a_surface_on_the_standard_mesh(
    "suffix = 'midthickness' AND hemi = 'L' AND space = 'fsLR' AND extension = '.surf.gii'",
    "MNINonLinear/fsaverage_LR32k/000001.L.midthickness.32k_fs_LR.surf.gii"
)]
#[case::the_same_in_the_subjects_own_space(
    "suffix = 'midthickness' AND hemi = 'L' AND space = 'T1w' AND extension = '.surf.gii'",
    "T1w/fsaverage_LR32k/000001.L.midthickness.32k_fs_LR.surf.gii"
)]
#[case::a_structural_image(
    "suffix = 'T1w' AND \"desc\" = 'preproc'",
    "T1w/T1w_acpc_dc_restore.nii.gz"
)]
#[case::a_warp(
    "suffix = 'xfm' AND \"from\" = 'T1w' AND \"to\" = 'MNI152NLin6Asym'",
    "MNINonLinear/xfms/acpc_dc2standard.nii.gz"
)]
#[tokio::test]
async fn bids_terms_find_a_file(#[case] question: &str, #[case] path: &str) -> anyhow::Result<()> {
    let db = young_adult().await?;

    let found = texts(
        &db,
        &format!("SELECT file_path FROM all_files WHERE {question}"),
    )?;

    assert_eq!(found, [format!("{YA}/{path}")]);
    Ok(())
}

/// Five files of a run become one row per volume. The rotations are in radians, as fMRIPrep has
/// them: 1.8 degrees is a hundredth of a half turn.
#[tokio::test]
async fn a_volume_has_the_motion_of_all_five_files() -> anyhow::Result<()> {
    let db = young_adult().await?;

    let second: [f64; 6] = db.conn.query_row(
        "SELECT trans_z, rot_x, rmsd, absolute_rms, csf, white_matter \
         FROM hcp_confounds WHERE row_idx = 1",
        [],
        |r| {
            Ok([
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ])
        },
    )?;

    let expected = [0.3, std::f64::consts::PI / 100.0, 0.05, 0.07, 901.0, 802.0];
    for (got, want) in second.iter().zip(expected) {
        assert!((got - want).abs() < 1e-12, "{second:?} is not {expected:?}");
    }
    Ok(())
}

/// The view lists the motion by the images it was estimated from: the run in each of its forms, and
/// neither its reference image, which is one volume, nor the raw run, which has another folder.
#[tokio::test]
async fn motion_is_listed_for_each_image_of_the_run() -> anyhow::Result<()> {
    let db = young_adult().await?;

    let volumes = texts(
        &db,
        "SELECT concat_ws(': ', file_path, count(*)) \
         FROM timeseries JOIN file_registry USING (file_id) GROUP BY file_path ORDER BY ALL",
    )?;

    assert_eq!(
        volumes,
        [
            "000001/MNINonLinear/Results/tfMRI_WM_LR/tfMRI_WM_LR.nii.gz: 2",
            "000001/MNINonLinear/Results/tfMRI_WM_LR/tfMRI_WM_LR_Atlas_MSMAll.dtseries.nii: 2",
        ]
    );
    Ok(())
}

/// The file's name is the only place where the condition is, and BIDS has a column for it. FSL's
/// third number has none, so it is kept with the rest of what BIDS does not define.
#[tokio::test]
async fn a_timing_file_becomes_events_of_its_condition() -> anyhow::Result<()> {
    let db = young_adult().await?;

    let events = texts(
        &db,
        "SELECT concat_ws(' ', trial_type, onset, duration, other_data) \
         FROM events JOIN file_registry USING (file_id) WHERE file_path LIKE '%/MNINonLinear/%'",
    )?;

    assert_eq!(events, [r#"0bk_body 8.0 27.5 {"weight":1.0}"#]);
    Ok(())
}

/// HCP keeps the timing of a run with the raw scan and again with the processed one. An image has
/// the copy in its own folder, so its events are not counted twice.
#[tokio::test]
async fn an_image_has_one_copy_of_its_events() -> anyhow::Result<()> {
    let db = young_adult().await?;

    let events = texts(
        &db,
        "SELECT image.file_path || ' <- ' || timing.file_path FROM file_associations a \
         JOIN all_files image ON image.file_id = a.source_file_id \
         JOIN file_registry timing ON timing.file_id = a.target_file_id \
         WHERE a.association_type = 'events' AND image.suffix = 'bold' \
           AND image.extension = '.nii.gz' ORDER BY ALL",
    )?;

    assert_eq!(
        events,
        [
            "000001/MNINonLinear/Results/tfMRI_WM_LR/tfMRI_WM_LR.nii.gz <- \
             000001/MNINonLinear/Results/tfMRI_WM_LR/EVs/0bk_body.txt",
            "000001/unprocessed/3T/tfMRI_WM_LR/000001_3T_tfMRI_WM_LR.nii.gz <- \
             000001/unprocessed/3T/tfMRI_WM_LR/LINKED_DATA/EPRIME/EVs/0bk_body.txt",
        ]
    );
    Ok(())
}

/// `Sync.txt` is among the timing files and is not one: it has the time of the scanner's first
/// pulse and no more.
#[tokio::test]
async fn the_time_of_the_first_pulse_is_not_an_event() -> anyhow::Result<()> {
    let db = young_adult().await?;

    let status = texts(
        &db,
        "SELECT DISTINCT status FROM file_registry WHERE file_path LIKE '%/Sync.txt'",
    )?;

    assert_eq!(status, ["on_disk"]);
    Ok(())
}

/// A map has the number of its contrast, and `Contrasts.txt` has the name of each number.
#[tokio::test]
async fn a_map_is_found_by_the_name_of_its_contrast() -> anyhow::Result<()> {
    let db = young_adult().await?;

    let maps = texts(
        &db,
        "SELECT m.file_path FROM hcp_contrasts n \
         JOIN all_files c USING (file_id) \
         JOIN all_files m USING (dataset_id, sub, task, \"desc\") \
         WHERE n.contrast_name = '2BK-0BK' AND m.contrast = n.contrast AND m.stat = 'cope'",
    )?;

    assert_eq!(
        maps,
        [
            "000001/MNINonLinear/Results/tfMRI_WM/tfMRI_WM_hp200_s2_level2_MSMAll.feat/\
          GrayordinatesStats/cope2.feat/cope1.dtseries.nii"
        ]
    );
    Ok(())
}

/// Processing turns the directions along with the head, so a raw image and the processed one have
/// gradients of their own.
#[tokio::test]
async fn an_image_has_its_own_gradients() -> anyhow::Result<()> {
    let db = young_adult().await?;

    let gradients = texts(
        &db,
        "SELECT concat_ws(' ', file_path, bval, bvec_x, bvec_y) \
         FROM diffusion JOIN file_registry USING (file_id) WHERE volume_idx = 1 ORDER BY ALL",
    )?;

    assert_eq!(
        gradients,
        [
            "000001/T1w/Diffusion/data.nii.gz 990.0 0.9 0.1",
            "000001/unprocessed/3T/Diffusion/000001_3T_DWI_dir95_LR.nii.gz 1000.0 1.0 0.0",
        ]
    );
    Ok(())
}

/// The `recon-all` tree in `T1w/` belongs to the `freesurfer` adapter, which reads it as it would
/// any other. Neither adapter takes files from the other, so their order does not matter.
#[rstest]
#[case::hcp_first(["hcp", "freesurfer"])]
#[case::freesurfer_first(["freesurfer", "hcp"])]
#[tokio::test]
async fn both_adapters_fill_their_tables_in_either_order(
    #[case] adapters: [&str; 2],
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_young_adult(dir.path());

    let db = ingest_with_adapters(dir.path(), &adapters).await?;

    let volumes = texts(
        &db,
        "SELECT concat_ws(' ', sub, StructName, Volume_mm3) FROM freesurfer_aseg",
    )?;
    assert_eq!(volumes, ["000001 Left-Hippocampus 4300.2"]);
    assert_eq!(count(&db, "hcp_confounds")?, 2);
    Ok(())
}

/// Without that adapter the tree is still labelled, and nothing in it is read.
#[tokio::test]
async fn the_hcp_adapter_alone_labels_the_recon_all_tree() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_young_adult(dir.path());

    let db = ingest_with_adapters(dir.path(), &["hcp"]).await?;

    let files = texts(
        &db,
        "SELECT file_path || ': ' || coalesce(status, 'not read') FROM all_files \
         WHERE suffix = 'segstats' AND seg = 'aseg' AND sub = '000001'",
    )?;
    assert_eq!(files, ["000001/T1w/000001/stats/aseg.stats: not read"]);
    Ok(())
}

/// Figures, logs and time stamps are most of the files of a subject with many components. They are
/// known, so that nothing reports them as strays, and they have no place in a catalog.
#[rstest]
#[case::the_report_of_melodic("%/filtered_func_data.ica/report/%")]
#[case::plots_of_quality_control("%_QC_Summary_Plot.png")]
#[case::figures_of_meg("%/MEG/%/figures/%")]
#[case::provenance_of_meg("%/MEG/%/provenance/%")]
#[case::logs_of_bedpostx("%/Diffusion.bedpostX/logs/%")]
#[case::time_stamps_of_recon_all("%/touch/%")]
#[tokio::test]
async fn files_of_no_use_are_left_out(#[case] pattern: &str) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_young_adult(dir.path());
    let written = common::walk_all(dir.path());

    let db = ingest_with_adapters(dir.path(), &ADAPTERS).await?;

    let matching = |paths: &[String]| -> anyhow::Result<usize> {
        let like = "SELECT ? LIKE ?";
        let mut found = 0;
        for path in paths {
            let hit: bool = db.conn.query_row(like, [path, pattern], |r| r.get(0))?;
            found += usize::from(hit);
        }
        Ok(found)
    };
    let cataloged = texts(&db, "SELECT file_path FROM file_registry")?;
    assert_eq!((matching(&written)?, matching(&cataloged)?), (1, 0));
    Ok(())
}

/// The folder of a scan has several `.json` files. Read as BIDS names, all of them would apply to
/// every image in it, and also to the image one folder down, whose parameters nobody wrote.
#[tokio::test]
async fn a_raw_scan_has_the_parameters_of_its_own_json() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_aging_raw(dir.path());

    let db = ingest_with_adapters(dir.path(), &ADAPTERS).await?;

    let parameters = texts(
        &db,
        "SELECT concat_ws(' ', parse_filename(file_path), RepetitionTime) \
         FROM all_files LEFT JOIN sidecars USING (file_id) \
         WHERE extension = '.nii.gz' ORDER BY ALL",
    )?;
    assert_eq!(
        parameters,
        [
            "HCA0000001_V1_MR_SpinEchoFieldMap2_AP.nii.gz 8.0",
            "HCA0000001_V1_MR_tfMRI_CARIT_PA.nii.gz 0.8",
            "HCA0000001_V1_MR_tfMRI_CARIT_PA_InitialFrames.nii.gz",
        ]
    );
    Ok(())
}

/// Aging and Development come as two downloads with the same folder names in both. Indexed under
/// one id they are one dataset, with one subject, and each part has its own copy of the events.
#[tokio::test]
async fn both_downloads_of_a_subject_are_one_dataset() -> anyhow::Result<()> {
    let (raw, processed) = (tempfile::tempdir()?, tempfile::tempdir()?);
    write_aging_raw(raw.path());
    write_aging_processed(processed.path());
    let db = ingest_with_adapters_as(raw.path(), &ADAPTERS, "aging").await?;

    ingest_with_adapters_into(&db, processed.path(), &ADAPTERS, Some("aging")).await?;

    let runs = texts(
        &db,
        "SELECT concat_ws(' ', image.dataset_id, image.sub, image.ses, image.task, image.\"desc\", \
                          parse_dirpath(timing.file_path)) \
         FROM all_files image \
         LEFT JOIN file_associations a \
           ON a.source_file_id = image.file_id AND a.association_type = 'events' \
         LEFT JOIN file_registry timing ON timing.file_id = a.target_file_id \
         WHERE image.suffix = 'bold' AND image.extension = '.nii.gz' ORDER BY ALL",
    )?;
    let processed = "HCA0000001_V1_MR/MNINonLinear/Results/tfMRI_CARIT_PA/EVs";
    let raw = "HCA0000001_V1_MR/unprocessed/tfMRI_CARIT_PA/LINKED_DATA/PSYCHOPY/EVs";
    assert_eq!(
        runs,
        [
            format!("aging HCA0000001 V1 CARIT {raw}"),
            "aging HCA0000001 V1 CARIT InitialFrames".to_string(),
            format!("aging HCA0000001 V1 CARIT preproc {processed}"),
        ]
    );
    Ok(())
}

/// HCP has no `descriptions.tsv`, so the adapter says what its labels mean, for all that a dataset
/// uses.
#[tokio::test]
async fn every_desc_label_is_explained() -> anyhow::Result<()> {
    let db = young_adult().await?;

    let unexplained = texts(
        &db,
        "SELECT DISTINCT f.\"desc\" FROM all_files f \
         WHERE f.\"desc\" IS NOT NULL AND NOT EXISTS ( \
             SELECT 1 FROM descriptions d \
             WHERE d.dataset_id = f.dataset_id AND d.desc_id = 'desc-' || f.\"desc\")",
    )?;

    assert_eq!(unexplained, [""; 0]);
    assert!(count(&db, "descriptions")? > 0, "no label was explained");
    Ok(())
}

/// HCP's files look for each other within a folder and in those above it, as BIDS files do. With
/// parts this small, the timing files of a run are not in the part of its images, which lie above
/// them.
#[rstest]
#[tokio::test]
async fn indexing_in_parts_changes_nothing(
    #[values(1, 4, 9)] part_files: usize,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_young_adult(dir.path());
    write_aging_raw(dir.path());
    write_aging_processed(dir.path());
    // One that is intended for everything there is, for a link to each file.
    let files = common::walk_all(dir.path());
    let field_map = serde_json::json!({ "IntendedFor": files }).to_string();
    common::write(dir.path(), "epi.json", field_map.as_bytes());

    let (whole, parts) = (BidsDb::new(":memory:")?, BidsDb::new(":memory:")?);
    ingest_in_parts_into(&whole, dir.path(), &ADAPTERS, 1_000_000).await?;
    ingest_in_parts_into(&parts, dir.path(), &ADAPTERS, part_files).await?;

    assert_same_contents(&whole, &parts)?;
    // All but the six that `files_of_no_use_are_left_out` is about.
    let linked = assert_intended_files_are_linked(&parts)?;
    assert_eq!(linked, (files.len() - 6, 6));
    Ok(())
}

/// A second run over the same files leaves the catalog as it was.
#[tokio::test]
async fn indexing_again_changes_nothing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_young_adult(dir.path());
    let db = ingest_with_adapters_as(dir.path(), &ADAPTERS, "hcp").await?;
    let before = contents(&db)?;

    ingest_with_adapters_into(&db, dir.path(), &ADAPTERS, Some("hcp")).await?;

    assert_eq!(contents(&db)?, before);
    Ok(())
}

/// A run that is not given the adapter does not know these files, so what an earlier run read from
/// them is removed rather than left to grow old. That includes FreeSurfer's tables: its own adapter
/// expects a `recon-all` tree where HCP has the subject, and does not look for one inside.
#[tokio::test]
async fn a_run_without_the_adapter_removes_what_it_had_added() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_young_adult(dir.path());
    let db = ingest_with_adapters_as(dir.path(), &ADAPTERS, "hcp").await?;

    ingest_with_adapters_into(&db, dir.path(), &["freesurfer"], Some("hcp")).await?;

    for table in [
        "hcp_confounds",
        "hcp_contrasts",
        "events",
        "descriptions",
        "timeseries",
        "freesurfer_aseg",
    ] {
        assert_eq!(count(&db, table)?, 0, "{table}");
    }
    Ok(())
}

/// A catalog of two datasets: a run and a map of fMRIPrep's, and the Young Adult subject.
///
/// The second run is given only HCP's adapter, and the views keep what fMRIPrep's added.
async fn fmriprep_and_hcp() -> anyhow::Result<BidsDb> {
    let (fmriprep, hcp) = (tempfile::tempdir()?, tempfile::tempdir()?);
    common::write(
        fmriprep.path(),
        "dataset_description.json",
        br#"{"Name": "fMRIPrep", "BIDSVersion": "1.11.1", "DatasetType": "derivative"}"#,
    );
    write_files(
        fmriprep.path(),
        "sub-01",
        &[
            (
                "func/sub-01_task-WM_space-MNI152NLin6Asym_res-2_desc-preproc_bold.nii.gz",
                "",
            ),
            (
                "func/sub-01_task-WM_desc-confounds_timeseries.tsv",
                "rmsd\nn/a\n0.4\n0.6\n",
            ),
            ("anat/sub-01_space-fsLR_den-91k_thickness.dscalar.nii", ""),
        ],
    );
    write_young_adult(hcp.path());
    let db =
        ingest_with_adapters_as(fmriprep.path(), &["hcp", "fmriprep"], "from-fmriprep").await?;
    ingest_with_adapters_into(&db, hcp.path(), &ADAPTERS, Some("from-hcp")).await?;
    Ok(db)
}

/// The reason for giving HCP's runs the labels and units that fMRIPrep's have: a question about
/// both needs to know of neither.
#[tokio::test]
async fn one_question_covers_the_runs_of_hcp_and_fmriprep() -> anyhow::Result<()> {
    let db = fmriprep_and_hcp().await?;

    let motion = texts(
        &db,
        "SELECT concat_ws(' ', dataset_id, sub, avg(rmsd)) \
         FROM timeseries JOIN all_files USING (file_id) \
         WHERE task = 'WM' AND space = 'MNI152NLin6Asym' AND res = '2' AND \"desc\" = 'preproc' \
         GROUP BY dataset_id, sub ORDER BY ALL",
    )?;

    assert_eq!(motion, ["from-fmriprep 01 0.5", "from-hcp 000001 0.025"]);
    Ok(())
}

/// The same for a map of the cortex, though HCP names it by its mesh and fMRIPrep by its grid.
#[tokio::test]
async fn one_question_covers_the_maps_of_hcp_and_fmriprep() -> anyhow::Result<()> {
    let db = fmriprep_and_hcp().await?;

    let maps = texts(
        &db,
        "SELECT file_path FROM all_files \
         WHERE suffix = 'thickness' AND space = 'fsLR' AND den = '91k' \
         AND extension = '.dscalar.nii' ORDER BY ALL",
    )?;

    assert_eq!(
        maps,
        [
            "000001/MNINonLinear/fsaverage_LR32k/000001.thickness.32k_fs_LR.dscalar.nii",
            "sub-01/anat/sub-01_space-fsLR_den-91k_thickness.dscalar.nii",
        ]
    );
    Ok(())
}
