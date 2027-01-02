//! Regression coverage for the batched tabular ingest (Lever 1b).
//!
//! Per-row tables are ingested by grouping files whose headers name the same columns
//! into a single `read_csv([...])`. Three properties that batching could silently
//! break — and that the per-file path guaranteed for free — are checked here against
//! the raw TSVs, because [`tabular_coverage`](../tabular_coverage.rs) only checks
//! *that* a file was ingested, not that its rows are right:
//!
//! 1. **No rows dropped.** Each file's DB row count equals its raw data-line count
//!    (a `filename`↔path join that failed to match would silently drop rows).
//! 2. **`row_idx` order policy.** A table has the column only when its line order is
//!    load-bearing. Positional tables (`*_channels`/…) are declared ordered, so their
//!    `row_idx` must reproduce TSV line order although the batch is read in parallel —
//!    consumers reconstruct channel order via `ORDER BY row_idx`. `events` is declared
//!    order-insensitive, so it has **no** `row_idx` at all: its rows must still match as
//!    a multiset, and are addressed by `onset`.
//! 3. **`other_data` is exact.** Grouping by header (not `union_by_name`) folds in
//!    exactly each file's non-schema columns — no NULL fillers from siblings.
//!
//! Datasets: `ds001` (many same-header events → real batches) and
//! `xeeg_hed_score`, whose events files mix CRLF and LF line endings under one
//! header — the case that broke while a batch was read in the dialect sniffed from
//! its first file, and that shares a batch now. A generated dataset adds files that
//! start with a BOM.

mod common;

use bidslake::db::BidsDb;
use common::{bids_example, count, ingest, texts, walk_tabular, write};
use std::path::Path;

/// Parse a raw TSV: `(header, data_rows)`, each row split on tab.
fn read_tsv(path: &Path) -> (Vec<String>, Vec<Vec<String>>) {
    let text = std::fs::read_to_string(path).unwrap();
    let mut lines = text.lines();
    let header = lines
        .next()
        .unwrap()
        .split('\t')
        .map(|s| s.trim_end_matches('\r').to_string())
        .collect();
    let rows = lines
        .filter(|l| !l.is_empty())
        .map(|l| l.split('\t').map(str::to_string).collect())
        .collect();
    (header, rows)
}

fn rel_of(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .to_string()
}

/// For every `_events.tsv` in `root`, assert the batched ingest reproduced the raw file: same
/// row count and same `onset` multiset. Not the *sequence* — `events` is declared
/// order-insensitive, so its files are read concurrently and it carries no `row_idx` to order by.
fn check_events(db: &BidsDb, root: &Path) -> anyhow::Result<usize> {
    let files: Vec<std::path::PathBuf> = walk_tabular(root)
        .into_iter()
        .filter(|p| p.ends_with("_events.tsv"))
        .map(|p| root.join(p))
        .collect();

    for file in &files {
        let rel = rel_of(root, file);
        let (header, rows) = read_tsv(file);
        let onset_col = header.iter().position(|c| c == "onset").unwrap();

        let raw: Vec<Option<f64>> = rows
            .iter()
            .map(|r| match r.get(onset_col).map(String::as_str) {
                Some("n/a") | None => None,
                Some(v) => v.parse().ok(),
            })
            .collect();

        let mut db_onset: Vec<Option<f64>> = db
            .conn
            .prepare("SELECT onset FROM events JOIN all_files USING (file_id) WHERE file_path = ?")?
            .query_map([&rel], |r| r.get::<_, Option<f64>>(0))?
            .collect::<Result<_, _>>()?;

        assert_eq!(
            db_onset.len(),
            rows.len(),
            "row count must match raw file for {rel} (no rows dropped)"
        );
        // Compare the onset *multiset*: a concurrent read fixes no row order, which is why
        // this table has no `row_idx` to compare a sequence by.
        let mut raw_sorted = raw.clone();
        let cmp = |a: &Option<f64>, b: &Option<f64>| {
            a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
        };
        db_onset.sort_by(cmp);
        raw_sorted.sort_by(cmp);
        assert_eq!(
            db_onset, raw_sorted,
            "onset values must match raw for {rel}"
        );
    }
    Ok(files.len())
}

/// An order-insensitive table has no `row_idx` column at all — the point of the policy. A
/// column of arbitrary labels invites `ORDER BY row_idx`, which would silently return rows in
/// an order that differs between two ingests of the same dataset.
fn assert_no_row_idx(db: &BidsDb, table: &str) -> anyhow::Result<()> {
    let n: i64 = db.conn.query_row(
        "SELECT count(*) FROM information_schema.columns \
         WHERE table_name = ? AND column_name = 'row_idx'",
        [table],
        |r| r.get(0),
    )?;
    assert_eq!(
        n, 0,
        "{table} is order-insensitive and must have no row_idx"
    );
    Ok(())
}

#[tokio::test]
async fn ds001_batched_events_and_other_data() -> anyhow::Result<()> {
    let root = bids_example("ds001");
    let db = ingest(&root).await?;

    let n = check_events(&db, &root)?;
    assert!(n >= 40, "expected the ds001 submodule (many events files)");
    assert_no_row_idx(&db, "events")?;

    // other_data holds exactly the non-schema header columns: `cash_demean` is not
    // a BIDS events column (→ other_data), `onset` is (→ not).
    let rel = walk_tabular(&root)
        .into_iter()
        .find(|p| p.ends_with("_events.tsv"))
        .unwrap();
    let (has_extra, has_onset): (bool, bool) = db.conn.query_row(
        "SELECT list_contains(json_keys(other_data), 'cash_demean'), \
                list_contains(json_keys(other_data), 'onset') \
         FROM events JOIN all_files USING (file_id) WHERE file_path = ? LIMIT 1",
        [&rel],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert!(has_extra, "non-schema column must be in other_data");
    assert!(!has_onset, "schema column must not be in other_data");
    Ok(())
}

/// A header with a trailing tab yields an empty-string column name. Left in the
/// `other_data` extras it emits `json_object('', raw."")`, whose zero-length
/// delimited identifier is a DuckDB parser error — and because the batched path has
/// no per-file fallback, that error drops every file in the group. Real datasets do
/// ship such headers, so both SQL builders filter empty names out.
///
/// Two files with the same trailing-tab header so this exercises the *batched* path
/// (a lone file would fall to the single-file builder).
#[tokio::test]
async fn trailing_tab_header_still_ingests() -> anyhow::Result<()> {
    let dir = tempfile::TempDir::new()?;
    let root = dir.path();
    std::fs::write(
        root.join("dataset_description.json"),
        r#"{"Name": "trailing tab", "BIDSVersion": "1.8.0"}"#,
    )?;
    let func = root.join("sub-01/func");
    std::fs::create_dir_all(&func)?;
    for run in ["01", "02"] {
        std::fs::write(
            func.join(format!("sub-01_task-t_run-{run}_bold.nii.gz")),
            b"fake",
        )?;
        // Note the trailing tab on the header line, and the extra `custom` column.
        std::fs::write(
            func.join(format!("sub-01_task-t_run-{run}_events.tsv")),
            "onset\tduration\tcustom\t\n1.0\t0.5\tx\t\n2.0\t0.5\ty\t\n",
        )?;
    }

    let db = ingest(root).await?;

    let (n, failed): (i64, i64) = db.conn.query_row(
        "SELECT count(*), count(*) FILTER (WHERE status = 'failed') FROM file_registry \
         WHERE file_path LIKE '%_events.tsv'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(n, 2, "both events files must be recorded");
    assert_eq!(failed, 0, "a trailing-tab header must not fail the batch");
    assert_eq!(
        count(&db, "events")?,
        4,
        "both files' rows must land (2 rows each)"
    );

    // The real extra column still reaches other_data; the empty name does not.
    let (has_custom, has_empty): (bool, bool) = db.conn.query_row(
        "SELECT list_contains(json_keys(other_data), 'custom'), \
                list_contains(json_keys(other_data), '') \
         FROM events LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert!(has_custom, "genuine extra column must be in other_data");
    assert!(!has_empty, "empty column name must not be in other_data");
    Ok(())
}

/// The header of fMRIPrep's confounds has about 25 KB, and this one 100 KB.
#[tokio::test]
async fn a_long_header_names_all_of_its_columns() -> anyhow::Result<()> {
    let dir = tempfile::TempDir::new()?;
    let names: Vec<String> = (0..100).map(|i| format!("{i:01000}")).collect();
    let zeros = "\t0".repeat(names.len());
    write(
        dir.path(),
        "sub-01/func/sub-01_task-rest_events.tsv",
        format!("onset\tduration\t{}\n1\t1{zeros}\n", names.join("\t")).as_bytes(),
    );

    let db = ingest(dir.path()).await?;

    let stored = texts(&db, "SELECT unnest(json_keys(other_data)) FROM events")?;
    assert!(stored == names, "{} of {}", stored.len(), names.len());
    Ok(())
}

/// Positional tables (`*_channels`/`*_electrodes`/`*_optodes`) must keep TSV line
/// order in `row_idx` — the channel/sensor order maps to a recording's columns, so
/// each file's rows are numbered in line order (unlike events), although the batch is
/// read in parallel. `eeg_matchingpennies` has a `_channels.tsv` per subject; each
/// `name` column, read back `ORDER BY row_idx`, must equal the file's physical line order.
#[tokio::test]
async fn channels_preserve_line_order() -> anyhow::Result<()> {
    let root = bids_example("eeg_matchingpennies");
    let db = ingest(&root).await?;

    let files: Vec<std::path::PathBuf> = walk_tabular(&root)
        .into_iter()
        .filter(|p| p.ends_with("_channels.tsv"))
        .map(|p| root.join(p))
        .collect();
    assert!(
        !files.is_empty(),
        "expected the eeg_matchingpennies submodule"
    );

    for file in &files {
        let rel = rel_of(&root, file);
        let (header, rows) = read_tsv(file);
        let name_col = header.iter().position(|c| c == "name").unwrap();
        let raw: Vec<String> = rows.iter().map(|r| r[name_col].clone()).collect();

        let db_names: Vec<String> = db
            .conn
            .prepare("SELECT name FROM eeg_channels JOIN all_files USING (file_id) WHERE file_path = ? ORDER BY row_idx")?
            .query_map([&rel], |r| r.get(0))?
            .collect::<Result<_, _>>()?;

        assert_eq!(
            db_names, raw,
            "channel order (row_idx) must match TSV line order for {rel}"
        );
    }
    Ok(())
}

/// `xeeg_hed_score` mixes CRLF and LF events files under one header, in both orders: its
/// `annotation_type` events list two LF files and then a CRLF one, and its `seizure_info`
/// events a CRLF file and then three LF ones. While a batch was read in the dialect sniffed
/// from its first file, grouping them together failed the whole dataset's ingest, so batches
/// were keyed on the raw header line. They are keyed on the column names now
/// (psadil/bidslake#56), so each header's files share one declared read, and every file must
/// still read right.
#[tokio::test]
async fn xeeg_mixed_line_endings_batch_correctly() -> anyhow::Result<()> {
    let root = bids_example("xeeg_hed_score");
    let db = ingest(&root).await?;
    let n = check_events(&db, &root)?;
    assert!(n > 0, "expected xeeg_hed_score events files");

    // `check_events` compares `onset`, the first column, but a CRLF file read under an LF
    // file's line ending would keep its `\r` in the last one. Both headers whose files mix
    // line endings end in `channel`, a declared text column, so compare that too.
    let mut checked = 0;
    for rel in walk_tabular(&root)
        .into_iter()
        .filter(|p| p.ends_with("_events.tsv"))
    {
        let (header, rows) = read_tsv(&root.join(&rel));
        if header.last().map(String::as_str) != Some("channel") {
            continue;
        }
        let last = header.len() - 1;
        let mut raw: Vec<Option<String>> = rows
            .iter()
            .map(|r| match r[last].as_str() {
                "n/a" => None,
                v => Some(v.to_string()),
            })
            .collect();
        let mut stored: Vec<Option<String>> = db
            .conn
            .prepare(
                "SELECT channel FROM events JOIN all_files USING (file_id) WHERE file_path = ?",
            )?
            .query_map([&rel], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        raw.sort();
        stored.sort();
        assert_eq!(stored, raw, "channel values must match raw for {rel}");
        checked += 1;
    }
    assert_eq!(
        checked, 7,
        "expected the seven events files ending in `channel`, CRLF and LF"
    );

    // sub-ieegModulator's electrodes.tsv has mixed line endings *within* the file
    // (166 CRLF rows + a final bare-LF row) — valid per bids-validator-rs, but
    // rejected by DuckDB's strict CSV parser. `strict_mode=false` ingests it; guard
    // that it stays ingested (all 166 rows), not silently skipped.
    let electrodes: i64 = db.conn.query_row(
        "SELECT count(*) FROM ieeg_electrodes JOIN all_files USING (file_id) \
                  WHERE file_path LIKE '%sub-ieegModulator%electrodes.tsv'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        electrodes, 166,
        "mixed-line-ending electrodes.tsv must ingest under strict_mode=false"
    );
    Ok(())
}

/// Files whose headers name the same columns share one batch whatever their line endings, and
/// whether or not they start with a BOM (psadil/bidslake#56), so one `read_csv` reads CRLF, LF,
/// bare CR and BOM-prefixed files together. Each must read as it would alone: every row once, the
/// header never a row, and no `\r` left in its last column, where a file read under another
/// file's line ending would keep it.
///
/// Two headers, so that one batch opens with a CRLF file and the other with an LF one (files
/// are listed in path order). One header ends in a declared text column, read back as itself,
/// and the other in an undeclared one, read back from `other_data`.
#[tokio::test]
async fn a_batch_reads_crlf_lf_cr_and_bom_files_alike() -> anyhow::Result<()> {
    // Line endings for (header, first row, second row).
    const CRLF: [&str; 3] = ["\r\n"; 3];
    const LF: [&str; 3] = ["\n"; 3];
    const CR: [&str; 3] = ["\r"; 3];
    // CRLF lines and then a bare LF, as in `xeeg_hed_score`'s electrodes file.
    const MIXED: [&str; 3] = ["\r\n", "\r\n", "\n"];
    // (task, last column, how to read it back, files in run order as (BOM?, line endings)).
    let batches = [
        (
            "a",
            "trial_type",
            "trial_type",
            [
                (false, CRLF),
                (false, LF),
                (true, CRLF),
                (true, LF),
                (false, MIXED),
                (false, CR),
                (true, CR),
            ],
        ),
        (
            "b",
            "note",
            "other_data->>'note'",
            [
                (false, LF),
                (false, CRLF),
                (true, LF),
                (true, CRLF),
                (false, MIXED),
                (false, CR),
                (true, CR),
            ],
        ),
    ];

    let dir = tempfile::TempDir::new()?;
    let root = dir.path();
    std::fs::write(
        root.join("dataset_description.json"),
        r#"{"Name": "line endings", "BIDSVersion": "1.8.0"}"#,
    )?;
    let func = root.join("sub-01/func");
    std::fs::create_dir_all(&func)?;
    for (task, last, _, files) in &batches {
        for (run, (bom, nl)) in (1..).zip(files) {
            let stem = format!("sub-01_task-{task}_run-{run}");
            std::fs::write(func.join(format!("{stem}_bold.nii.gz")), b"fake")?;
            let bom = if *bom { "\u{feff}" } else { "" };
            let [header_nl, x_nl, y_nl] = nl;
            std::fs::write(
                func.join(format!("{stem}_events.tsv")),
                format!(
                    "{bom}onset\tduration\t{last}{header_nl}\
                     1.0\t0.5\t{task}{run}x{x_nl}\
                     2.0\t0.5\t{task}{run}y{y_nl}"
                ),
            )?;
        }
    }

    let db = ingest(root).await?;

    let (n, failed): (i64, i64) = db.conn.query_row(
        "SELECT count(*), count(*) FILTER (WHERE status = 'failed') FROM file_registry \
         WHERE file_path LIKE '%_events.tsv'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(n, 14, "every events file must be recorded");
    assert_eq!(failed, 0, "mixed line endings must not fail the batch");
    for (task, _, read_back, files) in &batches {
        for run in 1..=files.len() {
            let rel = format!("sub-01/func/sub-01_task-{task}_run-{run}_events.tsv");
            let rows: Vec<(f64, Option<String>)> = db
                .conn
                .prepare(&format!(
                    "SELECT onset, {read_back} FROM events JOIN all_files USING (file_id) \
                     WHERE file_path = ? ORDER BY onset"
                ))?
                .query_map([&rel], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            assert_eq!(
                rows,
                [
                    (1.0, Some(format!("{task}{run}x"))),
                    (2.0, Some(format!("{task}{run}y")))
                ],
                "{rel} must read as it would alone"
            );
        }
    }
    Ok(())
}

/// DuckDB takes a folder called `name=value` for the value of a column, unless it is told not to
/// (`hive_partitioning=false` in `non_poisoning_read_flags!`). Then the folder says what is in that
/// column of all tables below it, and not the tables.
#[tokio::test]
async fn a_folder_does_not_fill_the_column_that_it_is_named_after() -> anyhow::Result<()> {
    let dir = tempfile::TempDir::new()?;
    let events = "derivatives/x/trial_type=both/sub-01/func/sub-01_task-a_events.tsv";
    write(
        dir.path(),
        events,
        b"onset\tduration\ttrial_type\n1\t1\tleft\n2\t1\tright\n",
    );

    let db = ingest(dir.path()).await?;

    let types: Vec<String> = db
        .conn
        .prepare("SELECT trial_type FROM events ORDER BY onset")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(types, ["left", "right"]);
    Ok(())
}

/// DuckDB takes a name that is only text for a pattern (see `sql_file`). `ds00[1]` then stands for
/// `ds001`, and the files of that folder are read if it lies beside this one. `ds*1` and `ds00?`
/// stand for both folders. Tables with a header, recordings and matrix files are read by statements
/// of their own.
#[rstest::rstest]
#[case::brackets("ds00[1]")]
#[case::star("ds*1")]
#[case::question_mark("ds00?")]
#[case::other_characters("it's {a,b} \\ é")]
#[tokio::test]
async fn a_folder_name_is_not_a_pattern(#[case] folder: &str) -> anyhow::Result<()> {
    let dir = tempfile::TempDir::new()?;
    for (name, value) in [(folder, "1"), ("ds001", "2")] {
        for (path, content) in [
            ("participants.tsv", "participant_id\tage\nsub-01\tV\n"),
            ("sub-01/func/sub-01_task-a_bold.nii.gz", ""),
            (
                "sub-01/sub-01_scans.tsv",
                "filename\tnote\nfunc/sub-01_task-a_bold.nii.gz\tV\n",
            ),
            (
                "sub-01/func/sub-01_task-a_events.tsv",
                "onset\tduration\nV\t1\n",
            ),
            (
                "sub-01/motion/sub-01_task-a_tracksys-b_channels.tsv",
                "name\nx\n",
            ),
            ("sub-01/motion/sub-01_task-a_tracksys-b_motion.tsv", "V\n"),
            (
                "sub-01_task-a_bold/mc/prefiltered_func_data_mcf.par",
                "V  0  0  0  0  0  \n",
            ),
        ] {
            let content = content.replace('V', value);
            write(dir.path(), &format!("{name}/{path}"), content.as_bytes());
        }
    }

    let db = common::ingest_with_adapters(dir.path().join(folder), &["feat"]).await?;

    let values = common::texts(
        &db,
        "SELECT concat('age ', age::INT) FROM participants \
         UNION ALL SELECT concat('note ', other_data->>'note') FROM scans \
         UNION ALL SELECT concat('onset ', onset::INT) FROM events \
         UNION ALL SELECT concat('x ', other_data->>'x') FROM motion \
         UNION ALL SELECT concat('rot_x ', rot_x::INT) FROM feat_motion ORDER BY 1",
    )?;
    assert_eq!(values, ["age 1", "note 1", "onset 1", "rot_x 1", "x 1"]);
    Ok(())
}

/// Python's `csv` module and spreadsheets put a value that has a line break in quotes. DuckDB
/// cannot divide such a file among threads, and if it tries, it refuses the whole read
/// (`parallel=false` in `build_tabular_batch_select`). So the files that share a read with this
/// one are checked too.
#[tokio::test]
async fn a_line_break_inside_quotes_costs_no_file_its_rows() -> anyhow::Result<()> {
    let dir = tempfile::TempDir::new()?;
    let root = dir.path();
    let text = |path: &str, content: &str| write(root, path, content.as_bytes());
    text(
        "dataset_description.json",
        r#"{"Name": "line breaks", "BIDSVersion": "1.10.0"}"#,
    );
    text(
        "participants.tsv",
        "participant_id\tnote\nsub-01\t\"left\nearly\"\nsub-02\tstayed\n",
    );
    let events = |run: usize| format!("sub-01/func/sub-01_task-a_run-{run}_events.tsv");
    for run in 1..=3 {
        text(
            &events(run),
            "onset\tduration\ttrial_type\n1\t1\tleft\n2\t1\tright\n",
        );
    }
    text(
        &events(2),
        "onset\tduration\ttrial_type\n1\t1\t\"left\nhand\"\n2\t1\tright\n",
    );

    let db = ingest(root).await?;

    let rows = |sql: &str| -> anyhow::Result<Vec<(String, String)>> {
        let mut stmt = db.conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let expected = |rows: &[(&str, &str)]| -> Vec<(String, String)> {
        let row = |(a, b): &(&str, &str)| (a.to_string(), b.to_string());
        rows.iter().map(row).collect()
    };
    assert_eq!(
        rows(
            "SELECT run, string_agg(trial_type, ', ' ORDER BY onset) \
             FROM events JOIN all_files USING (file_id) GROUP BY run ORDER BY run"
        )?,
        expected(&[
            ("1", "left, right"),
            ("2", "left\nhand, right"),
            ("3", "left, right"),
        ])
    );
    assert_eq!(
        rows("SELECT participant_id, other_data->>'note' FROM participants ORDER BY ALL")?,
        expected(&[("sub-01", "left\nearly"), ("sub-02", "stayed")])
    );
    Ok(())
}
