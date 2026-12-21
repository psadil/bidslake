//! Vendors the BIDS schema and metaschemas into `OUT_DIR`, which the crate embeds via
//! `include_str!`, and generates one expression-conformance test per
//! `meta.expression_tests` case.
//!
//! Deterministic and offline: every input is a committed, pinned, in-tree file, so there
//! is no build-time download. They come from two different upstream repositories (the
//! schema and metaschema are maintained separately), each pinned by a `.pinned-commit`
//! beside it and refreshable via `tools/vendor-schema.sh`:
//!
//! - schema: `third_party/bids-schema/versions/<DIR>/schema.json` (from `bids-standard/bids-schema`)
//! - metaschemas: `third_party/bids-specification/versions/<release>/metaschema.json`, one per
//!   BIDS release, each beside that release's `SCHEMA_VERSION` (from `bids-standard/bids-specification`)

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Pinned BIDS spec-version directory within the vendored schema tree
/// (`third_party/bids-schema/versions/<DIR>/schema.json`). This one is schema_version 2.0.0.
/// `third_party/bids-specification/versions/<DIR>/` must hold the same release's metaschema.
const SCHEMA_VERSION_DIR: &str = "1.11.2";

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    vendor_schema(&manifest, &out_dir);
    vendor_metaschemas(&manifest, &out_dir);
    generate_expression_tests(&out_dir);
}

/// Copy every vendored BIDS metaschema into `OUT_DIR` (no network, no fallback) and generate
/// `metaschemas.rs`, the table `crate::metaschema::METASCHEMAS` includes.
///
/// A metaschema is the JSON Schema that a valid BIDS schema of its release must satisfy. Each
/// directory under `third_party/bids-specification/versions/` holds one release's, beside the
/// release's `SCHEMA_VERSION` — the `schema_version` it describes — and every directory there
/// is embedded, so adding a release needs no change here. Each entry also carries the
/// metaschema's `properties.rules.required`, read here so that a vendored file lacking it fails
/// the build rather than a schema load.
///
/// The bundled schema's own release's metaschema is also written as `metaschema.json`, which
/// `crate::METASCHEMA_JSON` embeds for `crate::overlay`.
fn vendor_metaschemas(manifest: &Path, out_dir: &Path) {
    let root = manifest.join("../../third_party/bids-specification/versions");
    println!("cargo:rerun-if-changed={}", root.display());

    let mut releases: Vec<String> = fs::read_dir(&root)
        .unwrap_or_else(|e| {
            panic!(
                "failed to list vendored BIDS metaschemas in {} ({e}). Run tools/vendor-schema.sh.",
                root.display()
            )
        })
        .map(|entry| entry.expect("read a metaschema release directory entry"))
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    releases.sort();
    assert!(
        releases.iter().any(|release| release == SCHEMA_VERSION_DIR),
        "no BIDS metaschema is vendored for the bundled schema's release {SCHEMA_VERSION_DIR}: put \
         the commit its v{SCHEMA_VERSION_DIR} tag points at in {}/{SCHEMA_VERSION_DIR}/.pinned-commit \
         and run tools/vendor-schema.sh",
        root.display()
    );

    let mut table = String::from("&[\n");
    for release in &releases {
        let dir = root.join(release);
        let read = |name: &str| {
            let path = dir.join(name);
            fs::read_to_string(&path).unwrap_or_else(|e| {
                panic!(
                    "failed to read {} ({e}). Run tools/vendor-schema.sh.",
                    path.display()
                )
            })
        };
        let body = read("metaschema.json");
        let schema_version = read("SCHEMA_VERSION").trim().to_string();
        let metaschema: serde_json::Value = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("BIDS {release} metaschema is not JSON: {e}"));
        let rules_required: Vec<&str> = metaschema
            .pointer("/properties/rules/required")
            .and_then(serde_json::Value::as_array)
            .and_then(|required| required.iter().map(serde_json::Value::as_str).collect())
            .unwrap_or_else(|| {
                panic!("BIDS {release} metaschema has no string array at properties.rules.required")
            });

        let file = format!("metaschema-{release}.json");
        fs::write(out_dir.join(&file), &body).expect("write a metaschema to OUT_DIR");
        if release == SCHEMA_VERSION_DIR {
            fs::write(out_dir.join("metaschema.json"), &body)
                .expect("write metaschema.json to OUT_DIR");
        }
        table.push_str(&format!(
            "    VendoredMetaschema {{\n        bids_version: {release:?},\n        \
             schema_version: {schema_version:?},\n        rules_required: &{rules_required:?},\n        \
             json: include_str!(concat!(env!(\"OUT_DIR\"), {path:?})),\n    }},\n",
            path = format!("/{file}"),
        ));
    }
    table.push_str("]\n");
    fs::write(out_dir.join("metaschemas.rs"), table).expect("write metaschemas.rs to OUT_DIR");
}

/// Copy the pinned in-tree `schema.json` into `OUT_DIR` (no network, no fallback).
fn vendor_schema(manifest: &Path, out_dir: &Path) {
    let src = manifest
        .join("../../third_party/bids-schema/versions")
        .join(SCHEMA_VERSION_DIR)
        .join("schema.json");
    println!("cargo:rerun-if-changed={}", src.display());

    let body = fs::read_to_string(&src).unwrap_or_else(|e| {
        panic!(
            "failed to read vendored BIDS schema {} ({e}). Run the bids-schema subtree add/pull.",
            src.display()
        )
    });
    assert!(
        body.trim_start().starts_with('{'),
        "unexpected (non-JSON) BIDS schema content"
    );
    fs::write(out_dir.join("schema.json"), body).expect("write schema.json to OUT_DIR");
}

/// Generate one conformance test per case in the schema's `meta.expression_tests`.
///
/// The BIDS schema ships a normative test suite for its expression language: a list of
/// `{expression, result}` pairs. Emitting one `#[test]` per case (rather than one loop) means a
/// failure names the exact expression. The generated file is `include!`d by
/// `tests/expression_conformance.rs`, which supplies the `expr_test!` macro.
fn generate_expression_tests(out_dir: &Path) {
    let dest = out_dir.join("expression_tests.rs");
    let schema: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(out_dir.join("schema.json")).unwrap())
            .expect("parse vendored schema");

    let cases = schema
        .get("meta")
        .and_then(|m| m.get("expression_tests"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut out = String::new();
    if cases.is_empty() {
        out.push_str("#[test]\nfn expression_tests_missing_from_schema() {\n    panic!(\"meta.expression_tests absent from the vendored schema\");\n}\n");
    } else {
        for (i, case) in cases.iter().enumerate() {
            let expr = case
                .get("expression")
                .and_then(|v| v.as_str())
                .expect("expression_tests entry has no `expression`");
            // `result` may legitimately be absent; treat that as JSON null, matching the YAML.
            let expected = case
                .get("result")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let ident = format!("expr_{:03}_{}", i, sanitize_expr(expr));
            out.push_str(&format!(
                "expr_test!({ident}, r##\"{expr}\"##, r##\"{expected}\"##);\n"
            ));
        }
    }
    fs::write(&dest, out).unwrap();
}

/// Turn an expression into a short, unique-enough, valid Rust identifier fragment.
fn sanitize_expr(expr: &str) -> String {
    let mut s = String::new();
    for c in expr.chars().take(40) {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('_') {
            s.push('_');
        }
    }
    s.trim_matches('_').to_string()
}
