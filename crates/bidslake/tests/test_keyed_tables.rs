//! The keyed tabular tables — `participants`, `samples`, `sessions`, `scans` — and re-ingest.
//!
//! `participants`, `sessions` and `scans` changed shape when every tabular identity was routed
//! through the batched read: they gained a per-file `aux` value, a `__src` source column, and
//! `INSERT OR REPLACE` in place of ordering-derived precedence. Two of the bugs in that change
//! were found by diffing a catalog rather than by the suite, which is what these cover.

mod common;

use anyhow::Result;
use bidslake::{
    db::BidsDb,
    schema::{AppliedOverlay, Schema},
};
use common::{
    assert_same_contents, count, ingest, ingest_inferred_into, ingest_with_schema,
    ingest_with_schema_into, primary_key, texts, write,
};
use rstest::rstest;
use std::path::Path;
use tempfile::TempDir;

const DESCRIPTION: &[u8] = br#"{"Name": "keyed", "BIDSVersion": "1.11.0"}"#;

/// The schema's `index_columns` identify a row within one file. They are the whole key where one
/// file fills the table. A `sessions.tsv` covers one subject, who has to complete the key, and a
/// `scans.tsv` lists files. `phenotype` has `index_columns` too, but a file per questionnaire,
/// each with a row for the same participant.
#[rstest]
#[case::one_file("participants", &["dataset_id", "participant_id"])]
#[case::one_file("samples", &["dataset_id", "sample_id", "participant_id"])]
#[case::a_file_per_subject("sessions", &["dataset_id", "participant_id", "session_id"])]
#[case::lists_files("scans", &["file_id"])]
#[case::many_files("phenotype", &[])]
fn a_table_is_keyed_by_what_identifies_its_rows(
    #[case] table: &str,
    #[case] expected: &[&str],
) -> Result<()> {
    let db = BidsDb::new(":memory:")?;
    db.create_tables(&Schema::load(None)?)?;

    let key = primary_key(&db, table)?;

    assert_eq!(key, expected);
    Ok(())
}

/// BIDS's rule for `phenotype` takes every file in `phenotype/`, whatever it is called. It must not
/// take a file beside that directory, even if there is no other datatype directory: `samples.tsv`
/// has a table of its own, and one that BIDS does not describe has to be reported as skipped.
#[rstest]
#[case::bids_describes_it(
    "samples.tsv",
    "sample_id\tparticipant_id\nsample-A\tsub-01\n",
    "SELECT sample_id FROM samples",
    "sample-A"
)]
#[case::bids_does_not(
    "groups.tsv",
    "group\tlabel\n1\ta\n",
    "SELECT status FROM file_registry WHERE file_path = 'groups.tsv'",
    "skipped"
)]
#[tokio::test]
async fn a_file_beside_phenotype_is_not_phenotype_data(
    #[case] file: &str,
    #[case] tsv: &str,
    #[case] query: &str,
    #[case] expected: &str,
) -> Result<()> {
    let dir = TempDir::new()?;
    write(dir.path(), "dataset_description.json", DESCRIPTION);
    write(
        dir.path(),
        "phenotype/survey.tsv",
        b"participant_id\tq1\nsub-01\t3\n",
    );
    write(dir.path(), file, tsv.as_bytes());

    let db = ingest(dir.path()).await?;

    let found: String = db.conn.query_row(query, [], |r| r.get(0))?;
    assert_eq!(found, expected);
    Ok(())
}

/// A primary key holds no NULL, and violating it would abort the whole index rather than cost
/// one row. So a row that lacks part of its key is left out, and the file's other row stays.
#[rstest]
#[case::participant("participants", "participants.tsv", "participant_id\nsub-01\nn/a\n")]
#[case::sample(
    "samples",
    "samples.tsv",
    "sample_id\tparticipant_id\nsample-A\tsub-01\nn/a\tsub-01\n"
)]
#[case::samples_participant(
    "samples",
    "samples.tsv",
    "sample_id\tparticipant_id\nsample-A\tsub-01\nsample-B\tn/a\n"
)]
#[case::blank_sample(
    "samples",
    "samples.tsv",
    "sample_id\tparticipant_id\nsample-A\tsub-01\n\tsub-01\n"
)]
#[case::session("sessions", "sub-01/sub-01_sessions.tsv", "session_id\nses-1\nn/a\n")]
#[tokio::test]
async fn a_row_without_its_whole_key_is_left_out(
    #[case] table: &str,
    #[case] path: &str,
    #[case] tsv: &str,
) -> Result<()> {
    let dir = TempDir::new()?;
    write(dir.path(), "dataset_description.json", DESCRIPTION);
    write(dir.path(), path, tsv.as_bytes());

    let db = ingest(dir.path()).await?;

    assert_eq!(count(&db, table)?, 1);
    Ok(())
}

/// A file that lacks what its table is keyed by can key none of its rows. It is reported as failed
/// instead of aborting the index or passing for ingested. For a `sessions.tsv` that can be the
/// subject, which is in its name only. An empty file has no rows to lose.
#[rstest]
#[case::subject("sessions.tsv", "session_id\nses-1\n", "failed")]
#[case::subject_without_a_label("sub-_sessions.tsv", "session_id\nses-1\n", "failed")]
#[case::participant("participants.tsv", "subject\tage\nsub-01\t30\n", "failed")]
#[case::file(
    "sub-01/sub-01_scans.tsv",
    "file\tacq_time\nanat/sub-01_T1w.nii.gz\tn/a\n",
    "failed"
)]
#[case::subject_empty("sessions.tsv", "", "ingested")]
#[case::participant_empty("participants.tsv", "", "ingested")]
#[tokio::test]
async fn a_file_without_its_tables_key_is_recorded_failed(
    #[case] path: &str,
    #[case] tsv: &str,
    #[case] expected: &str,
) -> Result<()> {
    let dir = TempDir::new()?;
    write(dir.path(), "dataset_description.json", DESCRIPTION);
    write(dir.path(), path, tsv.as_bytes());

    let db = ingest(dir.path()).await?;

    let status: String = db.conn.query_row(
        "SELECT status FROM file_registry WHERE file_path = ?",
        [path],
        |r| r.get(0),
    )?;
    assert_eq!(status, expected);
    Ok(())
}

/// The ids in `samples` always carry their prefix, as they do in `participants`, so a file that
/// leaves it out still joins there. `derived_from` names another row's `sample_id`, so it has to
/// be spelled the same way.
#[tokio::test]
async fn sample_ids_are_stored_with_their_prefixes() -> Result<()> {
    let dir = TempDir::new()?;
    write(dir.path(), "dataset_description.json", DESCRIPTION);
    write(dir.path(), "participants.tsv", b"participant_id\n01\n");
    write(
        dir.path(),
        "samples.tsv",
        b"sample_id\tparticipant_id\tderived_from\nA\t01\tn/a\nB\t01\tA\n",
    );

    let db = ingest(dir.path()).await?;

    let derived: Vec<String> = db
        .conn
        .prepare(
            "SELECT concat_ws(' ', s.sample_id, parent.sample_id, p.participant_id) \
             FROM samples s \
             JOIN samples parent ON s.derived_from = parent.sample_id \
             JOIN participants p ON s.participant_id = p.participant_id",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(derived, ["sample-B sample-A sub-01"]);
    Ok(())
}

/// Two subjects, two sessions each, with a `sessions.tsv` per subject and imaging files so the
/// walk synthesizes its stub rows first.
fn write_dataset(root: &Path) -> Result<()> {
    std::fs::write(
        root.join("dataset_description.json"),
        r#"{"Name": "keyed", "BIDSVersion": "1.8.0"}"#,
    )?;
    std::fs::write(
        root.join("participants.tsv"),
        "participant_id\tage\tsex\thandedness\n\
         sub-01\t34\tF\tr\n\
         sub-02\t51\tM\tl\n",
    )?;
    for sub in ["01", "02"] {
        for ses in ["pre", "post"] {
            let anat = root.join(format!("sub-{sub}/ses-{ses}/anat"));
            std::fs::create_dir_all(&anat)?;
            std::fs::write(anat.join(format!("sub-{sub}_ses-{ses}_T1w.nii.gz")), b"nii")?;
        }
        // `session_id` unprefixed on purpose: the batch normalizes it to `ses-…`.
        std::fs::write(
            root.join(format!("sub-{sub}/sub-{sub}_sessions.tsv")),
            "session_id\tacq_time\tsome_custom\n\
             pre\t2026-08-01T10:00:00\tx\n\
             post\t2026-08-08T10:00:00\ty\n",
        )?;
    }
    Ok(())
}

/// A `sessions.tsv` carries no subject of its own — the subject is in its *filename*, and the
/// batch stamps it from the per-file `aux` value. Nothing covered that: no test writes a
/// `sessions.tsv`, and the corpus datasets that have one are named by no test, so losing the
/// stamp would NULL every session's `participant_id` with the suite green.
#[tokio::test]
async fn sessions_tsv_stamps_the_subject_from_its_filename() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path().join("ds");
    std::fs::create_dir_all(&root)?;
    write_dataset(&root)?;
    let db = common::ingest(&root).await?;

    // Every session row is attributed to the subject whose file it came from.
    let rows: Vec<(String, String)> = db
        .conn
        .prepare("SELECT participant_id, session_id FROM sessions ORDER BY 1, 2")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    assert_eq!(
        rows,
        vec![
            ("sub-01".to_string(), "ses-post".to_string()),
            ("sub-01".to_string(), "ses-pre".to_string()),
            ("sub-02".to_string(), "ses-post".to_string()),
            ("sub-02".to_string(), "ses-pre".to_string()),
        ],
        "sessions keyed by (subject from filename, normalized session)"
    );

    let orphans: i64 = db.conn.query_row(
        "SELECT count(*) FROM sessions WHERE participant_id IS NULL",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(orphans, 0, "no session may lose its subject");

    // The TSV's own columns won over the walk's bare stub, and the undeclared one overflowed.
    // `acq_time` is schema-typed TIMESTAMP here, so assert it parsed and landed rather than
    // reading it back as text.
    let (has_acq, custom): (bool, Option<String>) = db.conn.query_row(
        "SELECT acq_time IS NOT NULL, json_extract_string(other_data, '$.some_custom') \
         FROM sessions WHERE participant_id = 'sub-01' AND session_id = 'ses-pre'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert!(has_acq, "acq_time from sessions.tsv must be stored");
    assert_eq!(custom.as_deref(), Some("x"), "undeclared column overflowed");
    Ok(())
}

/// `participants.tsv` also arrives after the walk's stubs, so its values only survive because
/// the keyed insert replaces rather than ignores.
#[tokio::test]
async fn participants_tsv_wins_over_the_walk_stub() -> Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path().join("ds");
    std::fs::create_dir_all(&root)?;
    write_dataset(&root)?;
    let db = common::ingest(&root).await?;

    let rows: Vec<(String, Option<f64>, Option<String>)> = db
        .conn
        .prepare("SELECT participant_id, age, sex FROM participants ORDER BY 1")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    assert_eq!(rows.len(), 2, "one row per subject, not one per source");
    assert_eq!(rows[0].0, "sub-01");
    assert_eq!(rows[0].1, Some(34.0), "age from participants.tsv");
    assert_eq!(rows[0].2.as_deref(), Some("F"));
    Ok(())
}

/// A column may have been taken out of a file because nobody else may see it. So a second index has
/// to leave what a first one of the changed file does, and nothing of the old row.
#[rstest]
#[case::participants(
    "participants.tsv",
    "participant_id\tage\tgroup\nsub-01\t34\tpatient\n",
    "participant_id\tsex\nsub-01\tF\n"
)]
#[case::sessions_date_and_time_zone(
    "sub-01/sub-01_sessions.tsv",
    "session_id\tacq_time\nses-1\t2026-08-01T10:00:00+02:00\n",
    "session_id\tmood\nses-1\tgood\n"
)]
#[case::samples_all_but_the_key(
    "samples.tsv",
    "sample_id\tparticipant_id\tsample_type\tstain\nsample-A\tsub-01\ttissue\tNissl\n",
    "sample_id\tparticipant_id\nsample-A\tsub-01\n"
)]
#[tokio::test]
async fn a_reindex_clears_the_columns_that_a_file_has_lost(
    #[case] path: &str,
    #[case] before: &str,
    #[case] after: &str,
) -> Result<()> {
    let dir = TempDir::new()?;
    write(dir.path(), "dataset_description.json", DESCRIPTION);
    write(dir.path(), path, before.as_bytes());
    let db = ingest(dir.path()).await?;
    write(dir.path(), path, after.as_bytes());

    ingest_inferred_into(&db, dir.path()).await?;

    assert_same_contents(&ingest(dir.path()).await?, &db)
}

/// An overlay that only one of two runs had gives `samples` a column that the schema of the other
/// does not know. The columns to clear are those of the table in the catalog.
#[rstest]
#[case::only_the_first_run(true)]
#[case::only_the_second_run(false)]
#[tokio::test]
async fn a_reindex_clears_lost_columns_whichever_run_had_an_overlay(
    #[case] first_run_has_it: bool,
) -> Result<()> {
    let overlay = AppliedOverlay {
        source: "lab".to_string(),
        content: serde_json::json!({
            "objects": { "columns": { "batch": {
                "name": "batch",
                "display_name": "Batch",
                "description": "The batch in which the sample was stained.\n",
                "type": "integer"
            } } },
            "rules": { "tabular_data": { "lab": { "LabSamples": {
                "selectors": ["path == \"/samples.tsv\""],
                "columns": { "batch": "optional" },
                "additional_columns": "allowed"
            } } } }
        }),
    };
    let with_overlay = Schema::load_with_overlays(None, &[overlay])?;
    let (first, second) = match first_run_has_it {
        true => (with_overlay, Schema::load(None)?),
        false => (Schema::load(None)?, with_overlay),
    };
    let dir = TempDir::new()?;
    write(dir.path(), "dataset_description.json", DESCRIPTION);
    write(
        dir.path(),
        "samples.tsv",
        b"sample_id\tparticipant_id\tsample_type\tbatch\nsample-A\tsub-01\ttissue\t7\n",
    );
    let db = ingest_with_schema(dir.path(), first).await?;
    write(
        dir.path(),
        "samples.tsv",
        b"sample_id\tparticipant_id\nsample-A\tsub-01\n",
    );

    ingest_with_schema_into(&db, dir.path(), second).await?;

    let rows = texts(&db, "SELECT concat_ws(' ', *COLUMNS(*)) FROM samples")?;
    assert_eq!(rows, ["keyed sample-A sub-01"]);
    Ok(())
}

/// A re-index clears the rows of `scans` that are about an image it finds. The row of an image that
/// is gone is only replaced, by what the `scans.tsv` that still lists it says now.
#[tokio::test]
async fn a_reindex_clears_lost_columns_of_an_image_that_is_gone() -> Result<()> {
    let (image, scans) = ("sub-01/anat/sub-01_T1w.nii.gz", "sub-01/sub-01_scans.tsv");
    let dir = TempDir::new()?;
    write(dir.path(), "dataset_description.json", DESCRIPTION);
    write(dir.path(), image, b"");
    write(
        dir.path(),
        scans,
        b"filename\tacq_time\nanat/sub-01_T1w.nii.gz\t2020-01-01T10:00:00Z\n",
    );
    let db = ingest(dir.path()).await?;
    std::fs::remove_file(dir.path().join(image))?;
    write(
        dir.path(),
        scans,
        b"filename\tnote\nanat/sub-01_T1w.nii.gz\tgood\n",
    );

    ingest_inferred_into(&db, dir.path()).await?;

    let rows = texts(
        &db,
        "SELECT concat_ws(' ', *COLUMNS(* EXCLUDE (file_id))) FROM scans",
    )?;
    assert_eq!(rows, [r#"{"note":"good"}"#]);
    Ok(())
}

/// Several files can list one session. Its row is what the last of them says, and nothing is left of
/// the others, whether they have the same header or not. A session that only an earlier file lists
/// has the row of that one. There are ten subjects with headers of their own, because chance would
/// be right about some.
#[tokio::test]
async fn the_last_of_several_files_gives_a_session_its_whole_row() -> Result<()> {
    let dir = TempDir::new()?;
    write(dir.path(), "dataset_description.json", DESCRIPTION);
    for sub in 10..20 {
        let mood = format!("mood_{sub}");
        for (folder, column, rows) in [
            ("derivatives/a/", "pathology", "ses-1\tflu\nses-2\tflu\n"),
            ("derivatives/b/", &mood, "ses-1\tsad\n"),
            ("", &mood, "ses-1\tcalm\n"),
        ] {
            let path = format!("{folder}sub-{sub}/sub-{sub}_sessions.tsv");
            let tsv = format!("session_id\t{column}\n{rows}");
            write(dir.path(), &path, tsv.as_bytes());
        }
    }

    let db = ingest(dir.path()).await?;

    let rows = texts(
        &db,
        "SELECT DISTINCT concat_ws(' ', session_id, pathology, other_data->>'$.*') \
         FROM sessions ORDER BY ALL",
    )?;
    assert_eq!(rows, ["ses-1 calm", "ses-2 flu"]);
    Ok(())
}

/// Re-ingesting a dataset must **rebuild** it: no duplicate rows, and no rows missing.
///
/// Comparing counts before and after is not enough on its own, and an earlier version of this
/// test proved it — a re-ingest whose transaction aborts writes nothing at all, so the counts
/// match and the test passes while the run has in fact failed. So this deletes rows first and
/// requires the re-ingest to restore them, which a failed run cannot fake.
///
/// The tables here are the ones written through the bulk `Appender`, which runs no primary-key
/// check: `scans`, `sidecars`, `events`, `file_associations`. Dedup is the caller's job, and
/// each of them does it differently — a read-back `seen` set, a per-dataset clear, a per-file
/// `DELETE`.
#[tokio::test]
async fn reingesting_the_same_dataset_rebuilds_it() -> Result<()> {
    // A real dataset, because the point is to leave *survivors*: rows that stay behind and
    // must not be collided with. A fixture small enough that deleting one row empties its
    // table would pass no matter what the writers do.
    let root = common::bids_example("ds001");
    // Not `scans`: ds001 ships no `scans.tsv`, and since docs/adr/0006 that table is the
    // satellite of that file rather than a row per data file, so it is legitimately empty
    // here and would fail the "more than one row" precondition below.
    let tables = [
        "sidecars",
        "events",
        "file_associations",
        "participants",
        "file_registry",
    ];
    let counts = |db: &bidslake::db::BidsDb| -> Result<Vec<(String, i64)>> {
        tables
            .iter()
            .map(|t| {
                let n: i64 = db
                    .conn
                    .query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))?;
                Ok((t.to_string(), n))
            })
            .collect()
    };

    let db = common::ingest_as(&root, "ds001").await?;
    let first = counts(&db)?;
    assert!(
        first.iter().all(|(_, n)| *n > 1),
        "need more than one row per table so deletes leave survivors: {first:?}"
    );

    // Knock a hole in each Appender-written table, leaving the rest in place. A re-ingest that
    // silently fails leaves these missing; one that rebuilds restores them without colliding
    // with the survivors.
    for sql in [
        "DELETE FROM sidecars WHERE file_id IN \
          (SELECT file_id FROM all_files WHERE file_path LIKE '%run-01%')",
        "DELETE FROM events WHERE file_id IN \
          (SELECT file_id FROM all_files WHERE file_path LIKE '%run-01%')",
        "DELETE FROM file_associations WHERE source_file_id IN \
          (SELECT file_id FROM all_files WHERE file_path LIKE '%run-01%')",
        "DELETE FROM scans WHERE file_id IN \
          (SELECT file_id FROM all_files WHERE file_path LIKE '%run-01%' \
           AND file_path LIKE '%.nii.gz')",
    ] {
        db.conn.execute(sql, [])?;
    }
    let holed = counts(&db)?;
    assert_ne!(first, holed, "the deletes must actually remove rows");

    common::ingest_into(&db, &root, "ds001").await?;
    let second = counts(&db)?;
    assert_eq!(
        first, second,
        "a re-ingest must restore what was deleted and duplicate nothing"
    );

    // Values too, not just counts: a row restored empty would keep the count honest.
    let n: i64 = db.conn.query_row(
        "SELECT count(*) FROM sidecars WHERE RepetitionTime IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    assert!(n > 0, "restored sidecars must carry their metadata");
    Ok(())
}
