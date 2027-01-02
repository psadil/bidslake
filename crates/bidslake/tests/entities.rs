//! BIDS entities / datatype / suffix / modality are exposed as generated columns
//! on `scans`, so files can be queried by concept instead of by path regex.

mod common;

use common::{bids_example, ingest, texts, write};
use rstest::rstest;

/// A `task-facerecognition` BOLD run in ds000117 exposes every concept column.
#[tokio::test]
async fn generated_columns_populated() -> anyhow::Result<()> {
    let db = ingest(bids_example("ds000117")).await?;

    // Assert all concept columns at once: exactly the facerecognition func-bold
    // runs must have every derived column set as expected.
    let matches: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files \
         WHERE task = 'facerecognition' AND datatype = 'func' AND suffix = 'bold' \
           AND ses = 'mri' AND modality = 'mri' AND extension = '.nii.gz' \
           AND sub IS NOT NULL AND run IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    assert!(
        matches > 0,
        "a ds000117 task-facerecognition func BOLD scan should populate every concept column"
    );
    Ok(())
}

/// A dataset without sessions yields `ses IS NULL` on every scan — the property
/// that lets one query span a pool of session/no-session datasets uniformly.
#[tokio::test]
async fn null_session_for_sessionless_dataset() -> anyhow::Result<()> {
    let db = ingest(bids_example("ds001")).await?;

    let with_ses: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE ses IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(with_ses, 0, "ds001 has no sessions, so ses must be NULL");

    // task/suffix are still populated for its bold runs.
    let bold: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE extension = '.nii.gz' AND suffix = 'bold' AND task = 'balloonanalogrisktask'",
        [],
        |r| r.get(0),
    )?;
    assert!(
        bold > 0,
        "ds001 bold runs should be queryable by task/suffix"
    );
    Ok(())
}

/// BIDS allows a `+` in a label. Cut there, these two tasks would be the same, and the subject
/// would not join `participants`.
#[tokio::test]
async fn a_label_keeps_its_plus() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    for background in ["whitebg", "blackbg"] {
        let file = format!("sub-A+B/func/sub-A+B_task-stroop+{background}_bold.nii.gz");
        write(dir.path(), &file, b"");
    }

    let db = ingest(dir.path()).await?;

    let tasks = texts(
        &db,
        "SELECT f.task FROM all_files f JOIN participants p ON p.participant_id = 'sub-' || f.sub \
         ORDER BY ALL",
    )?;
    assert_eq!(tasks, ["stroop+blackbg", "stroop+whitebg"]);
    Ok(())
}

/// `run = 1` compares numbers, and a `run` that is none stops the query. One script would do that
/// to the whole catalog.
#[tokio::test]
async fn a_run_compares_with_a_number() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let bold = "sub-01/func/sub-01_task-rest_run-01_bold.nii.gz";
    write(dir.path(), bold, b"");
    write(dir.path(), "code/run-all.sh", b"");

    let db = ingest(dir.path()).await?;

    let files = texts(&db, "SELECT file_path FROM all_files WHERE run = 1")?;
    assert_eq!(files, [bold]);
    Ok(())
}

/// The ingest path derives implicit participants/sessions from filename entities —
/// this now goes through the shared `bids_core::entities::read_entities` parser
/// instead of the old ad-hoc regex, so pin that the derivation is still correct on a
/// multi-session dataset (`sub-XX`, `ses-mri`/`ses-meg`).
#[tokio::test]
async fn implicit_sessions_from_filename_entities() -> anyhow::Result<()> {
    let db = ingest(bids_example("ds000117")).await?;

    // Every derived id must be well-formed (`sub-…` / `ses-…`).
    let malformed: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM sessions \
         WHERE session_id NOT LIKE 'ses-%' OR participant_id NOT LIKE 'sub-%'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        malformed, 0,
        "session/participant ids must be derived from filename entities"
    );

    // The `ses-mri` sessions are implied purely by `ses-mri` in filenames.
    let mri_sessions: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM sessions WHERE session_id = 'ses-mri'",
        [],
        |r| r.get(0),
    )?;
    assert!(
        mri_sessions > 0,
        "ds000117 should derive ses-mri sessions from filename entities"
    );
    Ok(())
}

/// An empty label is nobody's. All files with one would otherwise be of the same subject.
#[rstest]
#[case::subject("sub-_T1w.nii.gz", &[])]
#[case::session("sub-01_ses-_T1w.nii.gz", &["sub-01"])]
#[case::session_of_nobody("sub-_ses-1_T1w.nii.gz", &[])]
#[tokio::test]
async fn an_empty_label_adds_no_subject_and_no_session(
    #[case] file: &str,
    #[case] expected: &[&str],
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    write(dir.path(), file, b"");

    let db = ingest(dir.path()).await?;

    let added = texts(
        &db,
        "SELECT participant_id FROM participants UNION ALL SELECT session_id FROM sessions",
    )?;
    assert_eq!(added, expected);
    Ok(())
}

/// Querying by concept reaches datasets with AND without sessions in one shot.
#[tokio::test]
async fn query_by_concept_across_mixed_pool() -> anyhow::Result<()> {
    // ds210 has no sessions; eyetracking_fmri does — both have task-rest bold.
    let db = ingest(bids_example("ds210")).await?;
    {
        use bidslake::{bids::BidsParser, fs::LocalFileSystem, schema::Schema};
        let schema = Schema::load(None).unwrap();
        let fs = Box::new(LocalFileSystem::new(bids_example("eyetracking_fmri")));
        let mut parser = BidsParser::new(
            fs,
            Some("eyetracking_fmri".to_string()),
            schema,
            None,
            true,
            true,
        );
        parser.parse(&db).await?;
    }

    let rest: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM all_files WHERE extension = '.nii.gz' AND task = 'rest' AND datatype = 'func' AND suffix = 'bold'",
        [],
        |r| r.get(0),
    )?;
    assert!(
        rest >= 47,
        "expected rest bold runs from both datasets, got {rest}"
    );

    // The pool genuinely mixes session and no-session datasets.
    let ses_states: i64 = db.conn.query_row(
        "SELECT COUNT(DISTINCT ses IS NULL) FROM all_files WHERE task = 'rest'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        ses_states, 2,
        "pool should contain both session and no-session rest scans"
    );
    Ok(())
}
