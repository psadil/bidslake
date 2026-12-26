//! Files that a term map names, for the producers whose paths are not BIDS.
//!
//! [`layout`](super::layout) and [`paths`](super::paths) differ in where the paths come from. What
//! goes into a file does not depend on that: the term map says what the file is, the ingestion
//! schema says which reader it gets, and the reader says what it can parse.

use std::collections::{BTreeMap, HashSet};

use bids_schema::term_map::{FileFacts, TermMap};
use bidslake::readers::default_readers;
use bidslake::schema::Schema;
use bidslake::schema::ingestion::Disposition;
use bidslake::schema::tabular::FileContext;
use serde_json::{Value, json};

use crate::{Claim, PlannedFile, Scale, sidecar, tabular};

/// The files at `paths`, each with a body that its reader can parse.
///
/// `term_maps` are tried in order, as an ingest tries them, and go by the name that the claim is
/// to give them. They are not asked about a hidden file, which an ingest does not get to see. A path that none of them knows is claimed to be one that they do. That is what
/// makes [`Manifest::verify`](crate::Manifest::verify) report it, which is the answer the author
/// of a term map needs.
pub(crate) fn plan(
    schema: &Schema,
    term_maps: &[(&str, &TermMap)],
    paths: Vec<String>,
    scale: &Scale,
) -> Vec<PlannedFile> {
    let readers = default_readers();
    let mut siblings: HashSet<String> = HashSet::new();
    let mut files: Vec<PlannedFile> = Vec::with_capacity(paths.len());
    for path in paths {
        if path.split('/').any(|part| part.starts_with('.')) {
            files.push(PlannedFile::empty(path, Claim::Hidden));
            continue;
        }
        let known = term_maps
            .iter()
            .find_map(|(name, map)| Some((*name, map.classify(&path)?)));
        let Some((name, facts)) = known else {
            let names: Vec<&str> = term_maps.iter().map(|(name, _)| *name).collect();
            let term_map = names.join(" or ");
            files.push(PlannedFile::empty(path, Claim::Projected { term_map }));
            continue;
        };
        let claim = Claim::Projected {
            term_map: name.to_string(),
        };
        let (reader, body) = body(schema, &path, &facts, scale.confound_rows);
        if let Some(reader) = reader.and_then(|name| readers.get(name)) {
            siblings.extend(reader.siblings(&path));
        }
        files.push(match body {
            Some(body) => PlannedFile::text(path, claim, body),
            None => PlannedFile::empty(path, claim),
        });
    }
    // The rest of a table whose columns are spread over several files. A reader is given one of
    // them and asks for the others, so no rule of the ingestion schema says that these are read.
    for file in &mut files {
        if file.body.is_none() && siblings.contains(&file.rel_path) {
            let column = tabular::column(scale.confound_rows);
            *file = PlannedFile::text(file.rel_path.clone(), file.claim.clone(), column);
        }
    }
    files
}

/// The reader that an ingest would hand this file to, and something for it to read.
///
/// No body for a file that nothing reads, and none for one whose concepts route to no table: the
/// reader would be handed no columns. Empty rather than invented, so the situation stays visible
/// under `--explain`.
fn body<'s>(
    schema: &'s Schema,
    path: &str,
    facts: &FileFacts,
    rows: usize,
) -> (Option<&'s str>, Option<String>) {
    let slashed = format!("/{path}");
    let null = Value::Null;
    let ctx = FileContext {
        path: &slashed,
        datatype: facts.datatype.as_deref(),
        suffix: facts.suffix.as_deref(),
        extension: facts.extension.as_deref(),
        sidecar: &null,
        dataset_type: Some("derivative"),
    };
    let rule = schema.ingestion().classify(&ctx);
    let reader = match rule.map(|rule| rule.disposition) {
        Some(Disposition::Read) => rule.and_then(|rule| rule.reader.as_deref()),
        // An ingest takes it for the metadata of the image that has its name.
        Some(Disposition::Catalog) | None if facts.extension.as_deref() == Some(".json") => {
            return (None, Some(own_sidecar(schema, path, facts)));
        }
        _ => return (None, None),
    };
    let table = schema.tabular().route(&ctx);
    let body = match (reader, table) {
        (Some("diffusion"), _) => Some(tabular::gradients(path, rows)),
        (Some("fs_stats"), Some(spec)) => Some(tabular::fs_stats(schema, spec, rows)),
        (Some("matrix"), Some(spec)) => Some(tabular::matrix(schema, spec, rows)),
        (Some("csv"), Some(spec)) => Some(tabular::tsv(schema, spec, rows, &BTreeMap::new())),
        (Some("hcp_confounds"), Some(_)) => Some(tabular::head_motion(rows)),
        (Some("fsl_timing"), Some(_)) => Some(tabular::timing(rows)),
        (Some("hcp_contrasts"), Some(_)) => Some(tabular::names(rows)),
        _ => None,
    };
    (reader, body)
}

/// The metadata of the image that shares the name of the `.json` at `path`.
///
/// `SeriesDescription` repeats that name, as a scanner's own does. Every image of a run may have
/// the same metadata otherwise, and this shows which file an image got it from.
fn own_sidecar(schema: &Schema, path: &str, facts: &FileFacts) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let image = format!("/{}.nii.gz", path.trim_end_matches(".json"));
    let mut declared = sidecar::acquisition(facts.suffix.as_deref(), facts.get("task"));
    declared.insert(
        "SeriesDescription".to_string(),
        json!(name.trim_end_matches(".json")),
    );
    let ctx = sidecar::SidecarContext {
        path: &image,
        datatype: facts.datatype.as_deref(),
        suffix: facts.suffix.as_deref(),
        extension: Some(".nii.gz"),
        entities: &facts.entities,
        dataset_type: Some("raw"),
    };
    sidecar::body(schema.raw(), &ctx, &declared)
}
