//! End-to-end CLI checks for the overlay experimentation surfaces (`schema --diff`),
//! dataset-embedded overlay auto-discovery, and the `link` commands.

use bidslake::db::BidsDb;
use rstest::rstest;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

/// `bidslake schema --adapter fmriprep --diff` builds from the embedded schema +
/// bundled overlay (no dataset, no database) and reports the new `fmriprep_confounds`
/// table the overlay adds.
#[test]
fn schema_diff_reports_overlay_additions() {
    let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
        .args(["schema", "--adapter", "fmriprep", "--diff"])
        .output()
        .expect("run bidslake");
    assert!(
        output.status.success(),
        "schema --diff failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("new table fmriprep_confounds"),
        "diff should announce the new confounds table:\n{stdout}"
    );
    assert!(
        stdout.contains("trans_x"),
        "diff should list the typed confound columns:\n{stdout}"
    );
}

/// An adapter is a *named bundle*, and its artifacts are each optional: a name resolves if
/// bidslake ships any of an overlay, a term map, or an ingestion fragment under it.
#[rstest]
// An overlay and an ingestion fragment but no term map — its filenames already carry BIDS
// entities. This is the case that used to be rejected outright.
#[case("fmriprep")]
#[case("mriqc")]
#[case("qsiprep")]
// All three artifacts.
#[case("freesurfer")]
// All three, and the meanings of its `desc` labels.
#[case("hcp")]
fn adapter_resolves_with_a_partial_artifact_set(#[case] name: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
        .args(["schema", "--adapter", name, "--diff"])
        .output()
        .expect("run bidslake");

    assert!(
        output.status.success(),
        "--adapter {name} should resolve: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// An unknown adapter names the union of the bundled registries, not just one of them.
#[test]
fn unknown_adapter_lists_every_bundled_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
        .args(["schema", "--adapter", "nosuchpipeline", "--diff"])
        .output()
        .expect("run bidslake");
    assert!(!output.status.success(), "unknown adapter should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    for name in ["fmriprep", "freesurfer", "hcp", "mriqc", "qsiprep"] {
        assert!(stderr.contains(name), "should list {name}:\n{stderr}");
    }
}

/// `--overlay` takes paths only. A bundled name there would apply the vocabulary but
/// not the rest of the bundle, so it is rejected with a message naming the fix.
#[test]
fn overlay_rejects_a_bundled_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
        .args(["schema", "--overlay", "fmriprep", "--diff"])
        .output()
        .expect("run bidslake");
    assert!(!output.status.success(), "a bundled name is not a path");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--adapter fmriprep"),
        "error should point at the flag that works:\n{stderr}"
    );
}

/// With no overlays, `schema --diff` reports no changes.
#[test]
fn schema_diff_empty_without_overlays() {
    let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
        .args(["schema", "--diff"])
        .output()
        .expect("run bidslake");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("No schema changes"), "got:\n{stdout}");
}

/// A `.bidslake/overlay.json` at the dataset root is auto-applied with no `--overlay`
/// flag: `index --dry-run` then ingests (not skips) the confounds timeseries.
#[test]
fn embedded_overlay_is_auto_discovered() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("sub-01/func")).unwrap();
    fs::create_dir_all(root.join(".bidslake")).unwrap();
    fs::write(
        root.join("dataset_description.json"),
        r#"{"Name":"deriv","BIDSVersion":"1.11.1","DatasetType":"derivative"}"#,
    )
    .unwrap();
    fs::write(
        root.join("sub-01/func/sub-01_task-rest_desc-confounds_timeseries.tsv"),
        "trans_x\ttrans_y\n0.1\t0.2\n0.3\t0.4\n",
    )
    .unwrap();
    // The embedded overlay is the bundled fMRIPrep one (copied to the dataset).
    let fmriprep = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../bids-schema/data/overlays/fmriprep.json"
    );
    fs::copy(fmriprep, root.join(".bidslake/overlay.json")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
        .args(["index", "-i"])
        .arg(root)
        .args(["-o", "unused.duckdb", "--dry-run"])
        .output()
        .expect("run bidslake");
    assert!(
        output.status.success(),
        "index --dry-run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("dataset-embedded overlay"),
        "should announce discovery:\n{stdout}"
    );
    assert!(
        stdout.contains("ingested: 1") && stdout.contains("No skipped tabular files"),
        "embedded overlay should make the confounds ingested, not skipped:\n{stdout}"
    );
}

/// A pipeline's `.bidsignore` hides its non-standard outputs (fMRIPrep lists
/// `*_timeseries.tsv`); `--no-bidsignore` walks them anyway so an overlay can index
/// them. Without the flag the file is invisible; with it, the overlay ingests it.
#[test]
fn no_bidsignore_reveals_hidden_overlay_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("sub-01/func")).unwrap();
    fs::write(
        root.join("dataset_description.json"),
        r#"{"Name":"deriv","BIDSVersion":"1.11.1","DatasetType":"derivative"}"#,
    )
    .unwrap();
    fs::write(root.join(".bidsignore"), "*_timeseries.tsv\n").unwrap();
    fs::write(
        root.join("sub-01/func/sub-01_task-rest_desc-confounds_timeseries.tsv"),
        "trans_x\ttrans_y\n0.1\t0.2\n",
    )
    .unwrap();

    let run = |extra: &[&str]| {
        let mut args = vec![
            "index",
            "-i",
            root.to_str().unwrap(),
            "-o",
            "x.duckdb",
            "--dry-run",
        ];
        args.extend_from_slice(extra);
        let out = Command::new(env!("CARGO_BIN_EXE_bidslake"))
            .args(&args)
            .output()
            .expect("run bidslake");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // Default: the confounds file is hidden by .bidsignore — nothing tabular seen.
    let hidden = run(&["--adapter", "fmriprep"]);
    assert!(
        hidden.contains("No skipped tabular files") && !hidden.contains("ingested:"),
        "with .bidsignore in effect, the confounds file should not be walked:\n{hidden}"
    );

    // --no-bidsignore reveals it, and the overlay ingests it.
    let revealed = run(&["--adapter", "fmriprep", "--no-bidsignore"]);
    assert!(
        revealed.contains("ingested: 1"),
        "--no-bidsignore should let the overlay ingest the hidden confounds:\n{revealed}"
    );
}

/// DuckDB downloads an extension that is not compiled in when a query first needs it, and keeps it
/// in the home folder. A compute node often has no network for that.
#[test]
fn an_index_run_downloads_no_extension() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir(&home).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
        .args(["index", "-i", "tests/bids-examples/synthetic", "-o"])
        .arg(dir.path().join("catalog.duckdb"))
        .env("HOME", &home)
        .output()
        .expect("run bidslake");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
}

/// A run without an adapter that an earlier one had says what it removed, table by table. The
/// meanings of labels belong to no file, so they are counted as labels.
#[test]
fn a_run_without_the_adapter_lists_what_it_removed() {
    let dir = tempfile::tempdir().unwrap();
    let dataset = dir.path().join("hcp");
    let run = dataset.join("000001/MNINonLinear/Results/tfMRI_WM_LR");
    fs::create_dir_all(&run).unwrap();
    fs::write(
        run.join("Movement_Regressors.txt"),
        "0 0 0 0 0 0 0 0 0 0 0 0\n",
    )
    .unwrap();
    let index_with = |adapter: &str| -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
            .args(["index", "--dataset-id", "hcp", "--adapter", adapter, "-i"])
            .arg(&dataset)
            .arg("-o")
            .arg(dir.path().join("catalog.duckdb"))
            .output()
            .expect("run bidslake");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        stderr
    };
    index_with("hcp");

    let report = index_with("freesurfer");

    for line in [
        "  hcp_confounds: 1 row(s) of 1 file(s)\n",
        "  descriptions: 1 label(s) that no file has now\n",
        "This run's schema has no table hcp_confounds.",
    ] {
        assert!(report.contains(line), "no {line:?} in:\n{report}");
    }
}

/// `link init` reads a dataset's links from its stored `dataset_description` row, and which of
/// its fields have a column is up to the schema the catalog was built with. BIDS declares
/// `DatasetLinks` for this file only since 1.11.0, so a catalog built with an older
/// `--schema-path` holds it in `other_data`.
#[test]
fn link_init_reads_links_the_catalogs_schema_does_not_declare() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let dataset = dir.path().join("study");
    fs::create_dir(&dataset)?;
    fs::write(
        dataset.join("dataset_description.json"),
        r#"{"Name":"study","BIDSVersion":"1.10.1","DatasetLinks":{"fs":"https://example.org/fs"}}"#,
    )?;
    let mut schema: serde_json::Value = serde_json::from_str(bids_schema::SCHEMA_JSON)?;
    schema["rules"]["json"]["dataset"]["dataset_description"]["fields"]
        .as_object_mut()
        .and_then(|fields| fields.remove("DatasetLinks"))
        .expect("the bundled schema declares DatasetLinks");
    let schema_path = dir.path().join("schema.json");
    fs::write(&schema_path, schema.to_string())?;
    let catalog = dir.path().join("catalog.duckdb");
    let bidslake = |args: &[&OsStr]| {
        let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
            .args(args)
            .output()
            .expect("run bidslake");
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    bidslake(&[
        "index".as_ref(),
        "-i".as_ref(),
        dataset.as_ref(),
        "-o".as_ref(),
        catalog.as_ref(),
        "--schema-path".as_ref(),
        schema_path.as_ref(),
    ]);
    // `index` recorded the link from the JSON itself; a catalog from before it did has none.
    let catalog_path = catalog.to_str().expect("a UTF-8 temporary path");
    BidsDb::new(catalog_path)?
        .conn
        .execute("DELETE FROM dataset_links", [])?;

    bidslake(&[
        "link".as_ref(),
        "init".as_ref(),
        "--database".as_ref(),
        catalog.as_ref(),
    ]);

    let link: (String, String) = BidsDb::new(catalog_path)?.conn.query_row(
        "SELECT link_name, declared_ref FROM dataset_links WHERE link_type = 'named'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(
        link,
        ("fs".to_string(), "https://example.org/fs".to_string())
    );
    Ok(())
}

/// Run `bidslake` and return what it prints.
fn bidslake(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_bidslake"))
        .args(args)
        .output()
        .expect("run bidslake");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Index `prep`, which has the roots `out-01` and `out-02`, and `qc` into `dir`/cat.duckdb.
fn index_linked_datasets(dir: &Path) -> anyhow::Result<String> {
    let catalog = dir.join("cat.duckdb").to_string_lossy().into_owned();
    for (root, dataset_id, links, sources) in [
        (
            "out-01",
            "prep",
            r#"{"fs": "../fs-01", "qc": "../qc"}"#,
            r#"[{"DOI": "10.1234/raw.v1"}, {"DOI": "10.1234/atlas"}]"#,
        ),
        (
            "out-02",
            "prep",
            r#"{"fs": "../fs-02", "qc": "../qc"}"#,
            r#"[{"DOI": "10.1234/raw.v1"}, {"DOI": "10.1234/atlas"}]"#,
        ),
        (
            "qc",
            "qc",
            "{}",
            r#"[{"DOI": "10.1234/raw.v1"}, {"DOI": "10.1234/raw.v2"}]"#,
        ),
    ] {
        let root = dir.join(root);
        fs::create_dir(&root)?;
        fs::write(
            root.join("dataset_description.json"),
            format!(
                r#"{{"Name": "{dataset_id}", "BIDSVersion": "1.10.0",
                     "DatasetLinks": {links}, "SourceDatasets": {sources}}}"#
            ),
        )?;
        let root = root.to_string_lossy();
        bidslake(&[
            "index",
            "--input",
            &root,
            "--output",
            &catalog,
            "--dataset-id",
            dataset_id,
        ]);
    }
    Ok(catalog)
}

/// What several roots of a dataset declare has one line.
#[test]
fn link_list_says_everything_once() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let catalog = index_linked_datasets(dir.path())?;

    let listed = bidslake(&["link", "list", "--database", &catalog]);

    assert_eq!(
        listed,
        "Resolved relations:
  prep  shares_source  qc  (via doi:10.1234/raw.v1)
  qc  shares_source  prep  (via doi:10.1234/raw.v1)

Named links (what a query's `via=` resolves to):
  prep  `fs`  →  ../fs-01  (DatasetLinks; not in this catalog yet)
  prep  `fs`  →  ../fs-02  (DatasetLinks; not in this catalog yet)
  prep  `qc`  →  qc  (DatasetLinks)

Dangling declarations (source not in the catalog — normal for a derivative):
  prep  →  doi:10.1234/atlas
  qc  →  doi:10.1234/raw.v2

Version drift (same study, different version — not linked; use --source-dataset to force):
  prep (doi:10.1234/raw.v1)  vs  qc (doi:10.1234/raw.v2)
"
    );
    Ok(())
}

/// The rows of the two link tables, as text.
fn link_rows(catalog: &str) -> anyhow::Result<Vec<String>> {
    let rows = BidsDb::new(catalog)?
        .conn
        .prepare(
            "SELECT concat_ws(' ', dataset_id, root_uri, link_type, link_name, identity) \
             FROM dataset_links \
             UNION ALL SELECT concat_ws(' ', dataset_id, root_uri, source, identity) \
             FROM dataset_identity ORDER BY ALL",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// The stored description is that of one root, so its links would be wrong for the others.
#[test]
fn link_init_leaves_the_links_of_roots_alone() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let catalog = index_linked_datasets(dir.path())?;
    let indexed = link_rows(&catalog)?;

    bidslake(&["link", "init", "--database", &catalog]);

    assert_eq!(link_rows(&catalog)?, indexed);
    Ok(())
}

/// The shards of one run have the same description. If their links are lost, each gets those that
/// an index run would record for it, whatever the user has added.
#[test]
fn link_init_gives_each_root_its_links() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let catalog = dir.path().join("cat.duckdb").to_string_lossy().into_owned();
    for shard in ["01", "02"] {
        let root = dir.path().join(shard).join("prep");
        fs::create_dir_all(&root)?;
        fs::write(
            root.join("dataset_description.json"),
            r#"{"Name": "prep", "BIDSVersion": "1.10.0", "DatasetDOI": "10.1234/prep",
                "DatasetLinks": {"fs": "../fs"}, "SourceDatasets": [{"DOI": "10.1234/raw"}]}"#,
        )?;
        let root = root.to_string_lossy();
        bidslake(&["index", "--input", &root, "--output", &catalog]);
    }
    let alias = ["--dataset", "prep", "--as", "atlas", "--target", "atlas"];
    bidslake(&[&["link", "alias", "--database", &catalog], &alias[..]].concat());
    let indexed = link_rows(&catalog)?;
    BidsDb::new(&catalog)?.conn.execute_batch(
        "DELETE FROM dataset_links WHERE link_type <> 'alias'; DELETE FROM dataset_identity;",
    )?;

    let printed = bidslake(&["link", "init", "--database", &catalog]);

    assert_eq!(link_rows(&catalog)?, indexed);
    assert!(printed.contains("backfilled 1 dataset(s)"), "{printed}");
    Ok(())
}

/// A catalog can be older than `dataset_roots`. Nothing tells the roots of its datasets, so their
/// links have none, and a relative one leads nowhere.
#[test]
fn link_init_works_without_roots() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let catalog = dir.path().join("cat.duckdb").to_string_lossy().into_owned();
    BidsDb::new(&catalog)?.conn.execute_batch(
        r#"CREATE TABLE dataset_description (dataset_id TEXT, root_uri TEXT, "DatasetDOI" TEXT,
               "SourceDatasets" TEXT, "DatasetLinks" TEXT);
           INSERT INTO dataset_description VALUES ('prep', 'file:///data/prep', '10.1234/prep',
               '[{"DOI": "10.1234/raw"}]', '{"fs": "../fs"}');"#,
    )?;

    bidslake(&["link", "init", "--database", &catalog]);

    assert_eq!(
        link_rows(&catalog)?,
        [
            "prep  DatasetDOI doi:10.1234/prep",
            "prep  named fs dataset:../fs",
            "prep  self dataset:prep",
            "prep  source  doi:10.1234/raw",
        ]
    );
    Ok(())
}

/// The link tables of an older catalog have no `root_uri`, which the `link` commands write.
#[test]
fn link_alias_brings_an_older_catalog_up_to_date() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let catalog = dir.path().join("cat.duckdb").to_string_lossy().into_owned();
    BidsDb::new(&catalog)?.conn.execute_batch(
        "CREATE TABLE dataset_links (dataset_id TEXT, link_type TEXT, link_name TEXT, \
             declared_ref TEXT, identity TEXT, identity_kind TEXT, identity_base TEXT, \
             PRIMARY KEY (dataset_id, link_type, link_name, identity)); \
         INSERT INTO dataset_links VALUES ('prep', 'alias', 'fs', 'dataset:fs', 'dataset:fs', \
             'dataset', 'dataset:fs');",
    )?;
    let alias = ["--dataset", "prep", "--as", "qc", "--target", "dataset:qc"];

    bidslake(&[&["link", "alias", "--database", &catalog], &alias[..]].concat());

    let links: Vec<String> = BidsDb::new(&catalog)?
        .conn
        .prepare("SELECT concat(root_uri, ':', link_name) FROM dataset_links ORDER BY ALL")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(links, [":fs", ":qc"]);
    Ok(())
}
