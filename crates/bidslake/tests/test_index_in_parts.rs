//! A large dataset is indexed one part after the other, so that not all of it is held in memory
//! (`BidsParser::with_part_files`). What the catalog says must not depend on how it was divided.
//!
//! Files are looked for from each other's place in the dataset: a sidecar above, an image in
//! another session, a table that lists files of every folder. So these tests index a dataset whole
//! and in parts so small that nearly every folder is one, and compare all rows of all tables.

mod common;

use bidslake::db::BidsDb;
use common::{
    all_datasets, assert_intended_files_are_linked, assert_same_contents, bids_examples_dir, count,
    ingest_in_parts_into, write,
};
use rstest::rstest;
use std::path::Path;

/// More files than any dataset here has.
const WHOLE: usize = 1_000_000;

/// A new catalog of `root`, indexed in parts of `part_files`.
async fn index(root: &Path, part_files: usize) -> anyhow::Result<BidsDb> {
    let db = BidsDb::new(":memory:")?;
    ingest_in_parts_into(&db, root, &[], part_files).await?;
    Ok(db)
}

/// A dataset in which files need others of another folder in every way there is.
fn write_dataset(root: &Path) {
    let text = |path: &str, content: &str| write(root, path, content.as_bytes());
    text(
        "dataset_description.json",
        r#"{"Name": "study", "BIDSVersion": "1.10.0", "SourceDatasets": [{"DOI": "doi:10.1/x"}]}"#,
    );
    text(".bidsignore", "*_hidden.nii.gz\n");
    text("README", "");

    // Above every image, for all of them.
    text(
        "task-rest_bold.json",
        r#"{"TaskName": "rest", "RepetitionTime": 2.0}"#,
    );
    text("task-rest_events.tsv", "onset\tduration\n0\t1\n2\t1\n");
    text("dwi.bval", "0 1000\n");
    text("dwi.bvec", "0 1\n0 0\n1 0\n");
    text(
        "task-rest_physio.json",
        r#"{"Columns": ["cardiac"], "SamplingFrequency": 10, "StartTime": 0}"#,
    );

    // Rows about files, subjects and sessions of any folder.
    text(
        "participants.tsv",
        "participant_id\tage\nsub-01\t30\nsub-02\t40\n",
    );
    text(
        "sub-01/sub-01_sessions.tsv",
        "session_id\tnote\nses-1\tfirst\nses-2\tsecond\n",
    );
    text(
        "sub-01/ses-1/sub-01_ses-1_scans.tsv",
        "filename\tacq_time\nfunc/sub-01_ses-1_task-rest_bold.nii.gz\t2020-01-01T00:00:00\n\
         anat/sub-01_ses-1_T1w.nii.gz\t2020-01-01T00:10:00\n",
    );

    // Above the images of one session: one level of metadata between others, and a table whose
    // datatype is that of the folder below it.
    text(
        "sub-01/ses-1/sub-01_ses-1_task-rest_bold.json",
        r#"{"EchoTime": 0.03}"#,
    );
    text(
        "sub-01/ses-1/sub-01_ses-1_task-rest_channels.tsv",
        "name\ttype\tunits\nFz\tEEG\tuV\nCz\tEEG\tuV\n",
    );
    text(
        "sub-01/ses-1/sub-01_ses-1_electrodes.tsv",
        "name\tx\ty\tz\nFz\t0\t1\t2\n",
    );
    // What those positions mean, in two levels of metadata. The picture further down has the same
    // suffix, as the data file of a sidecar does, and can be in another part.
    text("coordsystem.json", r#"{"EEGCoordinateSystem": "CapTrak"}"#);
    text(
        "sub-01/ses-1/sub-01_ses-1_coordsystem.json",
        r#"{"EEGCoordinateUnits": "mm"}"#,
    );
    text("sub-01/ses-1/eeg/sub-01_ses-1_coordsystem.png", "");

    text("sub-01/ses-1/anat/sub-01_ses-1_T1w.nii.gz", "");
    text(
        "sub-01/ses-1/anat/sub-01_ses-1_T1w.json",
        r#"{"FlipAngle": 9}"#,
    );
    text("sub-01/ses-1/eeg/sub-01_ses-1_task-rest_eeg.edf", "");
    text(
        "sub-01/ses-1/eeg/sub-01_ses-1_task-rest_eeg.json",
        r#"{"SamplingFrequency": 500}"#,
    );
    text("sub-01/ses-1/func/sub-01_ses-1_task-rest_bold.nii.gz", "");
    text(
        "sub-01/ses-1/func/sub-01_ses-1_task-rest_bold.json",
        r#"{"RepetitionTime": 1.5}"#,
    );
    text("sub-01/ses-1/func/sub-01_ses-1_task-rest_physio.tsv.gz", "");
    text("sub-01/ses-2/func/sub-01_ses-2_task-rest_bold.nii.gz", "");
    text("sub-01/ses-2/func/sub-01_ses-2_task-rest_hidden.nii.gz", "");
    text("sub-01/ses-2/dwi/sub-01_ses-2_dwi.nii.gz", "");
    text("sub-02/dwi/sub-02_dwi.nii.gz", "");
    text("sub-02/func/sub-02_task-rest_bold.nii.gz", "");
    text(
        "sub-02/func/sub-02_task-rest_events.tsv",
        "onset\tduration\textra\n1\t1\ta\n",
    );
    text(
        "sub-02/motion/sub-02_task-walk_tracksys-imu_motion.tsv",
        "0.1\t0.2\n0.3\t0.4\n",
    );
    text(
        "sub-02/motion/sub-02_task-walk_tracksys-imu_channels.tsv",
        "name\tcomponent\ttype\ttracked_point\tunits\nacc_x\tx\tACCEL\tfoot\tm/s^2\n\
         acc_y\ty\tACCEL\tfoot\tm/s^2\n",
    );

    // A recording whose columns are named by a sidecar in a folder above.
    text("sub-02/func/sub-02_task-rest_physio.tsv", "7\n8\n");

    // Field maps for files of a folder that comes later, of one that came before, and for ones
    // that the catalog doesn't have.
    text("sub-01/ses-1/fmap/sub-01_ses-1_dir-AP_epi.nii.gz", "");
    text(
        "sub-01/ses-1/fmap/sub-01_ses-1_dir-AP_epi.json",
        r#"{"IntendedFor": [
            "ses-2/func/sub-01_ses-2_task-rest_bold.nii.gz",
            "ses-2/func/sub-01_ses-2_task-rest_hidden.nii.gz",
            "ses-1/../ses-2/func/sub-01_ses-2_task-rest_bold.nii.gz",
            "ses-9/func/sub-01_ses-9_task-rest_bold.nii.gz",
            "bids::sub-02/func/sub-02_task-rest_events.tsv"
        ]}"#,
    );
    text(
        "epi.json",
        r#"{"IntendedFor": ["README", "task-rest_bold.json", ".bidsignore", "sub-1", "sub-1.html",
            "derivatives/quality/sub-02/func/sub-02_task-rest_desc-qc_bold.json"]}"#,
    );
    text("sub-02/fmap/sub-02_dir-AP_epi.nii.gz", "");
    text(
        "sub-02/fmap/sub-02_dir-AP_epi.json",
        r#"{"IntendedFor": "bids::sub-01/ses-1/func/sub-01_ses-1_task-rest_bold.nii.gz"}"#,
    );

    // Another dataset inside, with a table about the same subjects, and records without an image.
    let inside = "derivatives/quality";
    text(
        &format!("{inside}/dataset_description.json"),
        r#"{"Name": "quality", "BIDSVersion": "1.10.0", "DatasetType": "derivative"}"#,
    );
    text(
        &format!("{inside}/participants.tsv"),
        "participant_id\tage\tsex\nsub-02\t41\tF\n",
    );
    text(&format!("{inside}/T1w.json"), r#"{"Units": "arbitrary"}"#);
    text(
        &format!("{inside}/sub-01/ses-1/anat/sub-01_ses-1_desc-qc_T1w.json"),
        r#"{"snr": 1.5}"#,
    );
    text(
        &format!("{inside}/sub-02/func/sub-02_task-rest_desc-qc_bold.json"),
        r#"{"tsnr": 2.5}"#,
    );
    text(
        &format!("{inside}/sub-02/func/sub-02_task-rest_desc-smooth_bold.nii.gz"),
        "",
    );
    // Its atlas is described by the closest `dataset_description.json`.
    text(
        &format!("{inside}/sub-02/func/sub-02_task-rest_atlas-A_timeseries.tsv"),
        "a\tb\n1\t2\n",
    );

    // One in a folder that has the name of a datatype. A record there without an image can only be
    // told by looking at every folder below.
    let inside = "derivatives/eeg";
    text(
        &format!("{inside}/eeg.json"),
        r#"{"SoftwareFilters": "n/a"}"#,
    );
    for (subject, images) in [("sub-01", 2), ("sub-02", 0)] {
        text(
            &format!("{inside}/{subject}_task-rest_eeg.json"),
            r#"{"PowerLineFrequency": 50}"#,
        );
        for run in 1..=images {
            text(
                &format!("{inside}/{subject}/eeg/{subject}_task-rest_run-{run}_eeg.edf"),
                "",
            );
        }
    }

    // Folders that sort in another order than their paths do, one with many files, and a subject
    // that `participants.tsv` doesn't have.
    text("sub-1.html", "");
    text("sub-1-x/anat/sub-1x_T1w.nii.gz", "");
    text("sub-1/sub-1_T1w.json", r#"{"FlipAngle": 7}"#);
    text(
        "sub-1/sub-1_sessions.tsv",
        "session_id\tnote\nses-1\tonly\n",
    );
    text("sub-1/anat/sub-1_T1w.nii.gz", "");
    for run in 1..=15 {
        text(
            &format!("sub-1/func/sub-1_task-rest_run-{run}_bold.nii.gz"),
            "",
        );
        text(
            &format!("sub-1/func/sub-1_task-rest_run-{run}_bold.json"),
            &format!(r#"{{"EchoTime": 0.0{run}}}"#),
        );
    }
}

#[rstest]
#[tokio::test]
async fn what_files_say_of_each_other_is_found(
    #[values(1, 2, 3, 5, 8, 13, 21)] part_files: usize,
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());

    let parts = index(dir.path(), part_files).await?;

    assert_same_contents(&index(dir.path(), WHOLE).await?, &parts)?;
    // Of the ones that `write_dataset` names in an `IntendedFor`, by whether it writes them.
    assert_eq!(assert_intended_files_are_linked(&parts)?, (7, 5));
    // Both have the rows of a table that needs other folders than its own: below it for its
    // datatype, or anywhere for the files or subjects that it lists.
    for (table, rows) in [
        ("eeg_channels", 2),
        ("eeg_electrodes", 1),
        ("scans", 2),
        ("sessions", 3),
        ("participants", 4),
    ] {
        assert_eq!(count(&parts, table)?, rows, "{table}");
    }
    Ok(())
}

/// A run clears what earlier ones wrote before its first part, and not again before each. It does
/// not matter how the earlier ones were divided, nor what has become of the dataset since.
#[rstest]
#[tokio::test]
async fn a_dataset_can_be_indexed_again_in_other_parts(
    #[values((WHOLE, 2), (2, WHOLE), (3, 5))] part_files: (usize, usize),
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write_dataset(dir.path());
    let whole = index(dir.path(), WHOLE).await?;
    let parts = index(dir.path(), part_files.0).await?;

    ingest_in_parts_into(&parts, dir.path(), &[], part_files.1).await?;
    assert_same_contents(&whole, &parts)?;

    // One less that others inherit from, one that a field map is for, one more to be ignored, and
    // other rows about files of several parts.
    let change = |path: &str, content: &str| write(dir.path(), path, content.as_bytes());
    std::fs::remove_file(dir.path().join("task-rest_bold.json"))?;
    std::fs::remove_file(
        dir.path()
            .join("sub-01/ses-2/func/sub-01_ses-2_task-rest_bold.nii.gz"),
    )?;
    change(".bidsignore", "*_hidden.nii.gz\n*_physio.*\n");
    change("participants.tsv", "participant_id\tage\nsub-01\t31\n");
    change(
        "sub-01/ses-1/sub-01_ses-1_scans.tsv",
        "filename\tacq_time\nanat/sub-01_ses-1_T1w.nii.gz\t2020-01-02T00:00:00\n",
    );
    ingest_in_parts_into(&whole, dir.path(), &[], WHOLE).await?;
    ingest_in_parts_into(&parts, dir.path(), &[], part_files.1).await?;
    assert_same_contents(&whole, &parts)
}

/// Datasets with what [`write_dataset`] doesn't have: atlases, microscopy and its samples, blood
/// samples, eye tracking, phenotypes, and scans that several files make up.
#[rstest]
#[tokio::test]
async fn an_example_dataset_is_the_same_in_parts(
    #[values(
        "atlas-4S",
        "dwi_deriv",
        "eyetracking_fmri",
        "ieeg_filtered_speech",
        "micr_SPIM",
        "pet002",
        "pheno004",
        "qmri_mpm"
    )]
    name: &str,
) -> anyhow::Result<()> {
    let root = bids_examples_dir().join(name);
    assert_same_contents(&index(&root, WHOLE).await?, &index(&root, 1).await?)
}

#[tokio::test]
#[ignore = "takes minutes without optimizations"]
async fn every_example_dataset_is_the_same_in_parts() -> anyhow::Result<()> {
    for (name, root) in all_datasets() {
        eprintln!("== {name}");
        assert_same_contents(&index(&root, WHOLE).await?, &index(&root, 1).await?)?;
    }
    Ok(())
}
