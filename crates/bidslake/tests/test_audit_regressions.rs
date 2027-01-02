//! Regressions for four defects found by the 2026-08 ingest performance audit.
//!
//! Grouped in one file because they were found together and share the same shape: each is a
//! thing the catalog *claimed* that was not so, and none was caught by an existing test.

mod common;

use common::{bids_example, ingest};
use rstest::rstest;

/// A file is never its own association.
///
/// `find_associated_file` searches the source file's own directory first, and the schema's
/// `events` and `physio` entries select on `extension != '.json'` alone — so every
/// `*_events.tsv` matched itself on suffix, extension and entities and was written as an
/// `events` association pointing at itself. On a raw 4,000-subject tree that was 16,000 of
/// 32,000 rows: half the table. ADR 0003's `describes` views join through it, so a file
/// described itself.
#[tokio::test]
async fn no_file_is_its_own_association() -> anyhow::Result<()> {
    let db = ingest(bids_example("ds001")).await?;

    let self_edges: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM file_associations WHERE source_file_id = target_file_id",
        [],
        |r| r.get(0),
    )?;

    assert_eq!(self_edges, 0, "a file was recorded as its own association");
    Ok(())
}

/// Removing the self-edges did not remove the real ones: `ds001` still resolves its
/// `bold` → `events` associations. Paired with the test above, which alone would pass if
/// association resolution stopped working entirely.
#[tokio::test]
async fn real_event_associations_survive() -> anyhow::Result<()> {
    let db = ingest(bids_example("ds001")).await?;

    let events: i64 = db.conn.query_row(
        "SELECT COUNT(*) FROM file_associations a \
         JOIN all_files src ON src.file_id = a.source_file_id \
         WHERE a.association_type = 'events' AND src.file_path LIKE '%_bold.nii.gz'",
        [],
        |r| r.get(0),
    )?;

    assert!(
        events > 0,
        "BOLD runs should still resolve their events.tsv; got {events}"
    );
    Ok(())
}

/// The provenance stamp describes the catalog as it *is*, not as the first run left it.
///
/// `stamp_schema` inserted only when `bidslake_schema` was empty, so the stamp froze at the
/// first `index`. Tables are created `IF NOT EXISTS`, so indexing one root plainly and a
/// second with `--adapter fmriprep` left the catalog physically holding `fmriprep_confounds`
/// while `effective_schema` still reported base-only and `overlay_digest` was NULL. ADR 0002
/// makes the adapter set a statement about the catalog, and `check_registry_shape` does not
/// catch this.
#[tokio::test]
async fn the_schema_stamp_reflects_the_latest_run_not_the_first() -> anyhow::Result<()> {
    let db = bidslake::db::BidsDb::new(":memory:")?;
    common::ingest_into(&db, bids_example("ds001"), "plain").await?;
    common::ingest_with_adapters_into(
        &db,
        bids_example("ds001"),
        &["fmriprep"],
        Some("with-adapter"),
    )
    .await?;

    let has_digest: bool = db.conn.query_row(
        "SELECT overlay_digest IS NOT NULL FROM bidslake_schema",
        [],
        |r| r.get(0),
    )?;

    assert!(
        has_digest,
        "a run that applied an overlay left the stamp claiming none was applied"
    );
    Ok(())
}

/// The stamp is one row, not one per run — a re-index replaces it rather than appending.
#[tokio::test]
async fn the_schema_stamp_stays_a_single_row_across_runs() -> anyhow::Result<()> {
    let db = bidslake::db::BidsDb::new(":memory:")?;
    common::ingest_into(&db, bids_example("ds001"), "first").await?;
    common::ingest_into(&db, bids_example("ds002"), "second").await?;

    let rows: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM bidslake_schema", [], |r| r.get(0))?;

    assert_eq!(
        rows, 1,
        "each index run appended a stamp instead of replacing it"
    );
    Ok(())
}

/// `read_first_line` returns a *complete* first line, however many reads that takes, and nothing of
/// its ending. `read` may legally return fewer bytes than asked for, and does so routinely over
/// NFS. The batched tabular ingest groups files by this line and takes the column names from it,
/// so a part of it would make a wrong catalog rather than an error.
///
/// The lengths are those at which a buffer of 8 KiB ends before, in and after the line ending, and
/// one that no buffer holds.
#[rstest]
#[tokio::test]
async fn read_first_line_returns_the_whole_line(
    #[values("\n0\t1\n", "\r\n0\t1\r\n", "\r0\t1\r", "")] rest: &str,
    #[values(0, 1, 8190, 8191, 8192, 100_000)] length: usize,
) -> anyhow::Result<()> {
    use bidslake::fs::{BidsFileSystem, LocalFileSystem};

    let dir = tempfile::tempdir()?;
    let line: String = ('a'..='z').cycle().take(length).collect();
    std::fs::write(dir.path().join("events.tsv"), format!("{line}{rest}"))?;
    let fs = LocalFileSystem::new(dir.path().to_path_buf());

    let read = fs
        .read_first_line(std::path::Path::new("events.tsv"), None)
        .await?;

    assert!(read == line, "{} bytes instead of {length}", read.len());
    Ok(())
}

/// The directory walk issues its `readdir`s concurrently.
///
/// This is the one cost no other injection point can reach: `stat_many` and the body reads
/// both happen after the walk has finished, so a serial walk was invisible to every benchmark
/// in the repo. On a parallel filesystem it is also the largest single term of an ingest —
/// measured at 1 ms/directory, a 43,500-file FreeSurfer tree took 16 s to walk serially and
/// about 1 s concurrently.
///
/// The width is pinned rather than inherited, and that is what makes the assertion meaningful
/// on a machine of any size. Left to the automatic choice it tracks `available_parallelism`, so
/// the expected time depends on the host: this test was calibrated on an 18-core machine and
/// then failed on a 4-core CI runner at 351 ms — a walk overlapping perfectly well, against a
/// threshold that had quietly become the ideal. Pinning makes the prediction exact, and it
/// costs nothing in fidelity because the injected delay is a *sleep*: eight sleeping threads
/// overlap on two cores as readily as on eighteen, which is also true of the `readdir` latency
/// they stand in for.
///
/// The assertion is still deliberately loose. It is not measuring the speedup, it is failing if
/// the walk ever becomes sequential again: serial costs `dirs × delay`, the pinned width should
/// cost an eighth of that, and the bound sits between them with room for a loaded runner.
#[tokio::test]
async fn the_walk_overlaps_its_directory_reads() -> anyhow::Result<()> {
    use bidslake::fs::{BidsFileSystem, LocalFileSystem};
    use std::time::{Duration, Instant};

    let dirs = 64;
    let threads: u32 = 8;
    let delay = Duration::from_millis(20);
    bids_core::filetree::set_walk_threads(threads as usize);
    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join("dataset_description.json"),
        br#"{"Name": "walk-overlap", "BIDSVersion": "1.8.0"}"#,
    )?;
    for i in 0..dirs {
        std::fs::create_dir_all(root.path().join(format!("sub-{i:03}")))?;
    }

    let fs = LocalFileSystem::with_walk_latency(root.path().to_path_buf(), delay);
    let started = Instant::now();
    fs.walk(&[], true).await?;
    let elapsed = started.elapsed();

    let serial = delay * dirs;
    let overlapped = serial / threads;
    assert!(
        elapsed < serial / 2,
        "the walk looks sequential: {elapsed:?} against a serial cost of {serial:?} \
         (about {overlapped:?} expected at {threads} threads)"
    );
    Ok(())
}
