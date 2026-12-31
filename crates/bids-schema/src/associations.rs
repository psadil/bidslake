//! Schema-driven association resolution.
//!
//! [`resolve_associations`] evaluates the schema's `meta.associations` entries for one file
//! against an in-memory [`FileTree`](bids_core::filetree::FileTree) and returns the associated
//! files it finds. It is **pure and synchronous** — selector evaluation plus in-memory tree
//! search; it reads no file content. The
//! caller (the validator's typed `BidsAssociations`, or bidslake's `file_associations` rows)
//! builds whatever it needs on top of the returned hits.
//!
//! The schema is a **parameter** (`meta_associations`), so bidslake and the validator can pass
//! different schema.json, though both take [`crate::SCHEMA_JSON`].

use crate::expression::{EvalContext, do_selectors_select};
use bids_core::entities::read_entities;
use bids_core::filetree::BidsFile;
use bids_core::inheritance::{AssociationIndex, find_all_associated_files, find_associated_file};
use serde_json::Value;

/// One resolved association hit: which `meta.associations` entry matched, the file it points at,
/// and provenance flags. No file content is read.
#[derive(Debug, Clone)]
pub struct ResolvedAssociation {
    /// The schema key, e.g. `"events"`, `"bval"`, `"coordsystems"`.
    pub name: String,
    /// The associated file discovered in the tree.
    pub target_file: BidsFile,
    /// The entry's `inherit` flag (whether the search ascended parent directories).
    pub inherit: bool,
    /// Whether the entry declares `target.entities` (a free-entity, multi-file association such
    /// as `coordsystems`/`electrodes`); such entries can yield more than one hit sharing `name`.
    pub multi: bool,
}

/// Whether a file can have the association called `name`, going by the `selectors` of its
/// `meta.associations` entry.
///
/// [`resolve_associations`] starts from the same question, and then finds the associated file by
/// its BIDS name. A caller that pairs files in some other way, because a term map named them,
/// needs only the first half. `false` for an association that the schema does not have.
///
/// `file_ctx` is the file-level selector context from
/// [`crate::context::FileContext::to_selector_value`].
pub fn can_have(meta_associations: &Value, name: &str, file_ctx: &Value) -> bool {
    meta_associations
        .get(name)
        .is_some_and(|entry| selects(entry, &EvalContext::file_only(file_ctx, &Value::Null)))
}

/// The entities, by short key, in which an associated file may differ from the one it goes with:
/// the `target.entities` of the `meta.associations` entry called `name`. Empty for an entry that
/// declares none, where every entity of the associated file has to match.
pub fn free_entities<'s>(meta_associations: &'s Value, name: &str) -> Vec<&'s str> {
    meta_associations
        .get(name)
        .and_then(|entry| entry.get("target")?.get("entities")?.as_array())
        .map(|entities| entities.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Whether an association can lead to a file called `file_name`, going by the suffix and the
/// extension in the entries' `target`s.
///
/// [`resolve_associations`] finds the same files if the ones this rules out are not in its tree. A
/// caller can leave them out to save time, where it has many that no association is about.
pub fn can_be_target(meta_associations: &Value, file_name: &str) -> bool {
    let parts = read_entities(file_name);
    let mut entries = meta_associations.as_object().into_iter().flatten();
    entries.any(|(_, entry)| {
        let Some(target) = entry.get("target") else {
            return false;
        };
        // One without a suffix has that of the file it goes with.
        let suffix = target.get("suffix").and_then(Value::as_str);
        let extensions = target_extensions(target);
        suffix.is_none_or(|suffix| suffix == parts.suffix)
            && (extensions.is_empty() || extensions.contains(&parts.extension.as_str()))
    })
}

/// Whether files with this extension can be inherited: one can sit above the data files that it is
/// about and apply to all of them. `.tsv` is such an extension, as `inherit` is `true` for
/// `events.tsv`.
///
/// Only the extension counts. `meta.associations` lists just the files that some check needs, so it
/// has no entry for `dseg.tsv`, which can be inherited too. The metaschema of BIDS 1.11.2 also goes
/// by the extension alone where it says which entries have to set `inherit`.
pub fn can_be_inherited(meta_associations: &Value, extension: &str) -> bool {
    let mut entries = meta_associations.as_object().into_iter().flatten();
    entries.any(|(_, entry)| {
        inherits(entry)
            && entry
                .get("target")
                .is_some_and(|target| target_extensions(target).contains(&extension))
    })
}

/// The `inherit` flag of an entry, which could be left out before BIDS 1.11.2.
fn inherits(entry: &Value) -> bool {
    entry
        .get("inherit")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The `extension` of a `target`, which can be a string or an array of strings.
fn target_extensions(target: &Value) -> Vec<&str> {
    match target.get("extension") {
        Some(Value::String(extension)) => vec![extension],
        Some(Value::Array(extensions)) => extensions.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// Whether the `selectors` of a `meta.associations` entry pass. An entry without any covers no
/// file.
fn selects(entry: &Value, context: &EvalContext<'_>) -> bool {
    let Some(selectors) = entry.get("selectors").and_then(Value::as_array) else {
        return false;
    };
    let selectors: Vec<String> = selectors
        .iter()
        .filter_map(|s| s.as_str().map(str::to_string))
        .collect();
    do_selectors_select(Some(selectors.as_slice()), context)
}

/// Resolve every `meta.associations` entry for `file` against `index`.
///
/// `meta_associations` is the schema's `meta.associations` object; `file_ctx` is the file-level
/// selector context from [`crate::context::FileContext::to_selector_value`]. `index` is built
/// once per tree with [`AssociationIndex::new`] and reused across every file — building one per
/// call would reparse every filename in the dataset for every file resolved.
pub fn resolve_associations(
    meta_associations: &Value,
    file: &BidsFile,
    index: &AssociationIndex<'_>,
    file_ctx: &Value,
) -> Vec<ResolvedAssociation> {
    let null = Value::Null;
    let eval_ctx = EvalContext::file_only(file_ctx, &null);
    let mut out = Vec::new();
    // Parsed once for the whole call rather than inside each helper: every association entry
    // that fires asks for the same source filename's entities.
    let source_parts = read_entities(&file.name);

    let Some(assoc_obj) = meta_associations.as_object() else {
        return out;
    };

    for (assoc_name, assoc_def) in assoc_obj {
        if !selects(assoc_def, &eval_ctx) {
            continue;
        }
        let Some(target) = assoc_def.get("target") else {
            continue;
        };

        let inherit = inherits(assoc_def);
        let target_suffix = target.get("suffix").and_then(|v| v.as_str());
        let target_extensions = target_extensions(target);

        // A `target.entities` list marks a free-entity (multi-file) association.
        let free_entities = free_entities(meta_associations, assoc_name);

        if !free_entities.is_empty() {
            for f in find_all_associated_files(
                file,
                index,
                &source_parts,
                target_suffix,
                &target_extensions,
                &free_entities,
                inherit,
            ) {
                out.push(ResolvedAssociation {
                    name: assoc_name.clone(),
                    target_file: f,
                    inherit,
                    multi: true,
                });
            }
        } else if let Some(f) = find_associated_file(
            file,
            index,
            &source_parts,
            target_suffix,
            &target_extensions,
            inherit,
        ) {
            out.push(ResolvedAssociation {
                name: assoc_name.clone(),
                target_file: f,
                inherit,
                multi: false,
            });
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use bids_core::filetree::FileTree;
    use std::path::PathBuf;

    fn file(path: &str) -> BidsFile {
        let name = path.rsplit('/').next().unwrap().to_string();
        BidsFile {
            name,
            path: path.to_string(),
            absolute_path: PathBuf::new(),
        }
    }

    fn dir(name: &str, path: &str, files: Vec<BidsFile>, directories: Vec<FileTree>) -> FileTree {
        FileTree {
            name: name.to_string(),
            path: path.to_string(),
            files,
            directories,
        }
    }

    /// A task BOLD run resolves its sibling `events.tsv` and `bval`/`bvec` resolve for a DWI —
    /// via the real schema's `meta.associations`, driven by the shared file-context builder.
    #[test]
    fn resolves_structural_associations_from_the_schema() {
        let schema: Value = serde_json::from_str(crate::SCHEMA_JSON).unwrap();
        let meta = &schema["meta"]["associations"];

        let bold = file("/sub-01/func/sub-01_task-rest_bold.nii.gz");
        let events = file("/sub-01/func/sub-01_task-rest_events.tsv");
        let dwi = file("/sub-01/dwi/sub-01_dwi.nii.gz");
        let bval = file("/sub-01/dwi/sub-01_dwi.bval");
        let bvec = file("/sub-01/dwi/sub-01_dwi.bvec");

        let tree = dir(
            "",
            "/",
            vec![],
            vec![dir(
                "sub-01",
                "/sub-01",
                vec![],
                vec![
                    dir("func", "/sub-01/func", vec![bold.clone(), events], vec![]),
                    dir("dwi", "/sub-01/dwi", vec![dwi.clone(), bval, bvec], vec![]),
                ],
            )],
        );

        let index = crate::context::SchemaIndex::new(&schema);
        let bold_ctx = crate::context::FileContext::derive(&bold, &index).to_selector_value();
        let assoc_index = AssociationIndex::new(&tree);
        let bold_hits = resolve_associations(meta, &bold, &assoc_index, &bold_ctx);
        assert!(
            bold_hits
                .iter()
                .any(|h| h.name == "events" && h.target_file.name == "sub-01_task-rest_events.tsv"),
            "task BOLD should resolve its events.tsv; got {:?}",
            bold_hits.iter().map(|h| &h.name).collect::<Vec<_>>()
        );

        let dwi_ctx = crate::context::FileContext::derive(&dwi, &index).to_selector_value();
        let dwi_hits = resolve_associations(meta, &dwi, &assoc_index, &dwi_ctx);
        assert!(
            dwi_hits.iter().any(|h| h.name == "bval"),
            "DWI should resolve its bval; got {:?}",
            dwi_hits.iter().map(|h| &h.name).collect::<Vec<_>>()
        );
        assert!(
            dwi_hits.iter().any(|h| h.name == "bvec"),
            "DWI should resolve its bvec"
        );
    }

    #[rstest::rstest]
    #[case::one_extension("task-rest_events.tsv", true)]
    #[case::one_of_several_extensions("sub-01_magnitude1.nii.gz", true)]
    // The schema gives no suffix for the gradients.
    #[case::any_suffix("dwi.bval", true)]
    #[case::other_extension("task-rest_events.json", false)]
    #[case::other_suffix("task-rest_bold.nii.gz", false)]
    #[case::report("sub-01_task-rest_bold.html", false)]
    #[case::not_bids("README", false)]
    fn the_target_says_which_files_an_association_can_lead_to(
        #[case] file_name: &str,
        #[case] expected: bool,
    ) {
        let schema: Value = serde_json::from_str(crate::SCHEMA_JSON).unwrap();
        assert_eq!(
            can_be_target(&schema["meta"]["associations"], file_name),
            expected
        );
    }

    /// The validator lets such a file leave out entities that its data files have, so an extension
    /// too many hides wrong names and one too few rejects correct ones.
    #[rstest::rstest]
    #[case::inherited(".tsv", true)]
    #[case::inherited_with_any_suffix(".bval", true)]
    // The schema has associations for both of these, which are found beside the data only.
    #[case::one_of_several_not_inherited(".nii.gz", false)]
    #[case::not_inherited(".tsv.gz", false)]
    #[case::no_association(".edf", false)]
    fn the_schema_says_which_extensions_can_be_inherited(
        #[case] extension: &str,
        #[case] expected: bool,
    ) {
        let schema: Value = serde_json::from_str(crate::SCHEMA_JSON).unwrap();

        let answer = can_be_inherited(&schema["meta"]["associations"], extension);

        assert_eq!(answer, expected);
    }

    /// What a metaschema allows and the bundled schema has no example of: `inherit` left out, and
    /// several extensions for one inherited file.
    #[rstest::rstest]
    #[case::flag_left_out(serde_json::json!({"target": {"extension": ".tsv"}}), false)]
    #[case::several_extensions(
        serde_json::json!({"target": {"extension": [".json", ".tsv"]}, "inherit": true}),
        true
    )]
    fn an_association_can_have_several_extensions_and_no_inherit_flag(
        #[case] entry: Value,
        #[case] expected: bool,
    ) {
        let meta_associations = serde_json::json!({ "events": entry });

        let answer = can_be_inherited(&meta_associations, ".tsv");

        assert_eq!(answer, expected);
    }

    /// The selectors alone decide, on whatever concepts the context holds: a diffusion image can
    /// have b-values and a mask of it cannot, neither of them being BIDS-named here.
    #[rstest::rstest]
    #[case::diffusion_image("bval", "dwi", ".nii.gz", true)]
    #[case::mask("bval", "mask", ".nii.gz", false)]
    #[case::not_in_the_schema("no-such-association", "dwi", ".nii.gz", false)]
    fn selectors_say_which_files_can_have_an_association(
        #[case] association: &str,
        #[case] suffix: &str,
        #[case] extension: &str,
        #[case] expected: bool,
    ) {
        let schema: Value = serde_json::from_str(crate::SCHEMA_JSON).unwrap();
        let file_ctx = serde_json::json!({
            "path": "/01/T1w/Diffusion/data.nii.gz",
            "datatype": "dwi",
            "suffix": suffix,
            "extension": extension,
        });

        let answer = can_have(&schema["meta"]["associations"], association, &file_ctx);

        assert_eq!(answer, expected);
    }
}
