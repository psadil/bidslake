//! The command line: which trees it builds, and what `--explain` says about a list of file names.

use std::path::Path;
use std::process::{Command, Output};

/// Run the binary with `args`, building into `out`.
fn synth(out: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bidslake-synth"))
        .arg(out)
        .args(args)
        .output()
        .expect("the binary runs")
}

/// A list of file names on disk, and the directory that holds it.
fn names(text: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("names.txt");
    std::fs::write(&path, text).expect("writes the list");
    let path = path.to_str().expect("a UTF-8 path").to_string();
    (dir, path)
}

/// The words of the report's line about `path`.
fn reported<'o>(output: &'o Output, path: &str) -> Vec<&'o str> {
    let report = std::str::from_utf8(&output.stdout).expect("a UTF-8 report");
    report
        .lines()
        .find(|line| line.split_whitespace().next() == Some(path))
        .unwrap_or_else(|| panic!("no line for {path} in:\n{report}"))
        .split_whitespace()
        .skip(1)
        .collect()
}

/// Everything there is to know about a file before indexing it: whether the adapter knows the
/// name, what it takes the file for, and where the rows go.
#[test]
fn a_list_of_names_is_explained_file_by_file() {
    let (dir, list) =
        names("./bert/stats/aseg.stats\n./bert/scripts/recon-all.log\n./bert/mri/wmparc.mgz\n");
    let out = dir.path().join("tree");

    let output = synth(
        &out,
        &["--paths", &list, "--adapter", "freesurfer", "--explain"],
    );

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        reported(&output, "bert/stats/aseg.stats"),
        [
            "projected",
            "anat",
            "segstats",
            ".stats",
            "read/fs_stats",
            "freesurfer_aseg",
            "seg=aseg",
            "sub=bert"
        ]
    );
    assert_eq!(
        reported(&output, "bert/scripts/recon-all.log"),
        ["projected", "-", "-", ".log", "unmatched", "-", "sub=bert"]
    );
    // An image whose labels are those of a table's files. It is not read, so it has no rows there.
    assert_eq!(
        reported(&output, "bert/mri/wmparc.mgz")[..6],
        ["projected", "anat", "dseg", ".mgz", "catalog", "-"]
    );
    assert!(!out.exists(), "--explain wrote {}", out.display());
}

/// One command has to do for every tree in the catalog, and `feat` takes the func and anat files
/// that no adapter before it has claimed.
#[test]
fn the_printed_commands_name_feat_last() {
    let dir = tempfile::tempdir().expect("tempdir");

    let output = synth(
        &dir.path().join("tree"),
        &[
            "--producer",
            "feat",
            "--producer",
            "freesurfer",
            "--print-index",
        ],
    );

    assert_eq!(output.status.code(), Some(0));
    let commands = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        commands
            .matches("--adapter freesurfer --adapter feat")
            .count(),
        2,
        "{commands}"
    );
}

/// The report is of an index with the printed command, in whatever order the adapters were named.
#[test]
fn the_report_has_feat_last_too() {
    let (dir, list) = names("bert/stats/aseg.stats\n");

    let output = synth(
        &dir.path().join("tree"),
        &[
            "--paths",
            &list,
            "--adapter",
            "feat",
            "--adapter",
            "freesurfer",
            "--explain",
        ],
    );

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        reported(&output, "bert/stats/aseg.stats")[4..6],
        ["read/fs_stats", "freesurfer_aseg"]
    );
}

/// A script that checks an adapter against a dataset needs the exit code, and its author needs
/// the name.
#[test]
fn a_name_that_the_adapter_does_not_know_fails_the_report() {
    let (dir, list) = names("bert/stats/aseg.stats\nbert/no/such/file.txt\n");

    let output = synth(
        &dir.path().join("tree"),
        &["--paths", &list, "--adapter", "freesurfer", "--explain"],
    );

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(reported(&output, "bert/no/such/file.txt")[0], "UNKNOWN");
    let summary = String::from_utf8_lossy(&output.stderr);
    assert!(
        summary.contains("2 files, 1 that nothing claims"),
        "{summary}"
    );
}

/// `find` lists hidden files, and an ingest skips them. So the report neither promises them a row
/// in the catalog nor holds it against an adapter that it does not know them.
#[test]
fn a_hidden_file_is_reported_as_one_that_an_index_skips() {
    let (dir, list) = names("bert/stats/aseg.stats\n./.DS_Store\n./bert/.snapshot/x.txt\n");

    let output = synth(
        &dir.path().join("tree"),
        &["--paths", &list, "--adapter", "freesurfer", "--explain"],
    );

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(reported(&output, ".DS_Store"), ["hidden"]);
    assert_eq!(reported(&output, "bert/.snapshot/x.txt"), ["hidden"]);
    let summary = String::from_utf8_lossy(&output.stderr);
    assert!(
        summary.contains("3 files, 0 that nothing claims, 2 hidden"),
        "{summary}"
    );
}

#[test]
fn a_list_of_names_needs_an_adapter_that_knows_them() {
    let (dir, list) = names("bert/stats/aseg.stats\n");

    let output = synth(&dir.path().join("tree"), &["--paths", &list, "--explain"]);

    assert_ne!(output.status.code(), Some(0));
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("pass --adapter"), "{message}");
}

/// The tree is called after the list, and the list is all of it: asking for a tree by its file
/// names does not also build the raw one.
#[test]
fn a_list_of_names_is_built_by_itself() {
    let (dir, list) = names("bert/stats/aseg.stats\n");
    let out = dir.path().join("tree");

    let output = synth(&out, &["--paths", &list, "--adapter", "freesurfer"]);

    assert_eq!(output.status.code(), Some(0));
    let built: Vec<_> = std::fs::read_dir(&out)
        .expect("the tree was written")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    assert_eq!(built, ["names"]);
    assert!(out.join("names/bert/stats/aseg.stats").is_file());
}

#[test]
fn raw_bids_is_built_when_nothing_else_is_asked_for() {
    let dir = tempfile::tempdir().expect("tempdir");

    let output = synth(dir.path(), &["--dry-run"]);

    let planned = String::from_utf8_lossy(&output.stdout);
    assert!(planned.contains("sub-0001/ses-V1/anat/"), "{planned}");
}
