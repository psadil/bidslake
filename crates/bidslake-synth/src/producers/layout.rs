//! The general producer: every role of a layout, under every one of its examples.
//!
//! There is no recipe here, and that is the point of a layout. The document already declares
//! each path in the tree, and its `Examples` already carry a unit root the term map can parse
//! plus a binding for every placeholder the roles use — both vouched for at load time by
//! `validate_round_trip`. So generating the tree is: rewrite the example root's subject, render
//! every role under it, and ask the ingestion schema what each result would become.
//!
//! This is what makes the crate an authoring tool rather than only a scale generator. Point it
//! at a layout under development with `--layout path.json` and it materializes the tree that
//! layout describes, which is the fastest way to find out that a hand-written PCRE claims one
//! path and not its sibling.
//!
//! ## Why only `--subjects` scales a layout tree
//!
//! A layout's unit granularity is the layout's own business, declared by its examples: `feat`'s
//! root is one BOLD run (`sub-01_ses-V1_task-rest_run-01_desc-preproc_bold`), `freesurfer`'s is
//! one subject-session (`sub-01_ses-V1`). Multiplying that by `--sessions` and `--runs` would
//! mean rewriting entities an example may not carry, and two examples that differ in which
//! entities they carry would then scale at different rates — so the file count would stop being
//! linear in anything, which is the one property the benchmark thesis needs.
//!
//! Instead `--subjects N` means N *rounds*, each contributing one unit per example, each unit
//! under its own subject label. So a layout with three examples yields `3N` subject directories,
//! the file count stays exactly linear in N, and at `--subjects 1` the tree is the examples
//! themselves — which is the authoring case.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow};
use bids_schema::layout::Layout;
use bids_schema::term_map::bundled_term_map;
use bidslake::schema::Schema;

use crate::producers::projected;
use crate::{PlannedFile, Scale, subject_label};

/// Every file the tree this layout describes holds, at `scale.subjects` copies per example.
pub fn plan(schema: &Schema, layout: &Layout, scale: &Scale) -> Result<Vec<PlannedFile>> {
    let term_map = bundled_term_map(layout.term_map_name()).ok_or_else(|| {
        anyhow!(
            "layout names term map {:?}, which is not bundled",
            layout.term_map_name()
        )
    })?;

    let mut paths = Vec::new();
    let examples = layout.examples();
    for round in 0..scale.subjects.max(1) {
        for (index, example) in examples.iter().enumerate() {
            // A label per (round, example), not per round. Two examples can differ only in a way
            // the rewrite erases — `freesurfer`'s `sub-02` and its bare `bert` both become one
            // subject — and then they render the same paths, so the tree is written twice and
            // the third subject-dir form the examples exist to cover disappears.
            let subject = subject_label(round * examples.len() + index);
            let root = rewrite_subject(&example.root, &subject);
            // HCP repeats the name of a subject's folder in the names of the files inside it, so a
            // binding that has the example's name gets the new one.
            let bindings: BTreeMap<String, String> = example
                .bindings
                .iter()
                .map(|(name, value)| (name.clone(), value.replace(&example.root, &root)))
                .collect();
            for role in layout.roles() {
                // `None` is an unbound placeholder, and treating it as a skip is how a tree
                // silently loses files as a layout grows roles. The examples are supposed to
                // bind everything — `validate_round_trip` says so — so this is a real error.
                let rendered = layout.render(role, &bindings).ok_or_else(|| {
                    anyhow!(
                        "layout role {role:?} does not render under example {:?}; its \
                         placeholders are unbound, which `Examples` are supposed to prevent",
                        example.root
                    )
                })?;
                paths.push(format!("{root}/{rendered}"));
            }
        }
    }
    let term_maps = [(layout.term_map_name(), &term_map)];
    Ok(projected::plan(schema, &term_maps, paths, scale))
}

/// Rewrite the subject label in a unit root, leaving every other segment alone.
///
/// Only the subject, and only its value: a root has to stay parseable by the term map that
/// vouched for it, and every other segment — `ses-V1`, `desc-preproc_bold` — is part of what
/// makes it so.
///
/// **The `sub-` prefix is preserved as the example wrote it.** FreeSurfer's term map admits three
/// subject-dir forms and the bundled layout has an example for each; a rewrite that added the
/// prefix everywhere would turn the bare `bert` into `sub-0003` and stop exercising the form that
/// example exists for. So `sub-01_ses-V1` becomes `sub-0001_ses-V1` and `bert` becomes `0003`.
fn rewrite_subject(root: &str, subject: &str) -> String {
    let mut segments: Vec<String> = root.split('_').map(str::to_string).collect();
    match segments.first() {
        Some(first) if first.starts_with("sub-") => segments[0] = format!("sub-{subject}"),
        Some(_) => segments[0] = subject.to_string(),
        None => return subject.to_string(),
    }
    segments.join("_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::session_form("sub-01_ses-V1", "sub-0007_ses-V1")]
    #[case::sessionless("sub-02", "sub-0007")]
    // Stays bare. Prefixing it would collapse FreeSurfer's third subject-dir form onto its
    // second, and that form is the only reason its example exists.
    #[case::bare_freesurfer_label("bert", "0007")]
    #[case::feat_unit(
        "sub-01_ses-V1_task-rest_run-01_desc-preproc_bold",
        "sub-0007_ses-V1_task-rest_run-01_desc-preproc_bold"
    )]
    fn only_the_subject_segment_is_rewritten(#[case] root: &str, #[case] expected: &str) {
        let rewritten = rewrite_subject(root, "0007");

        assert_eq!(rewritten, expected);
    }

    /// Two examples must never render the same unit root, or the tree is written twice and one
    /// example stops covering anything. `freesurfer` is the case: `sub-02` and `bert` differ only
    /// in the prefix that a naive rewrite would add to both.
    #[rstest]
    #[case::freesurfer("freesurfer")]
    #[case::feat("feat")]
    #[case::hcp("hcp")]
    fn every_example_gets_its_own_unit_root(#[case] name: &str) {
        let layout = bids_schema::layout::bundled_layout(name).expect("bundled layout");
        let examples = layout.examples();

        let roots: std::collections::BTreeSet<String> = examples
            .iter()
            .enumerate()
            .map(|(i, e)| rewrite_subject(&e.root, &crate::subject_label(i)))
            .collect();

        assert_eq!(roots.len(), examples.len(), "{name}: {roots:?}");
    }

    /// The rewritten root has to stay something the term map can parse, or every role under it
    /// silently stops classifying — which looks exactly like a broken term map.
    #[rstest]
    #[case::freesurfer("freesurfer", "stats/aseg.stats")]
    #[case::feat("feat", "mask.nii.gz")]
    #[case::hcp("hcp", "T1w/T1w_acpc_dc_restore.nii.gz")]
    fn a_rewritten_root_still_classifies(#[case] name: &str, #[case] role_path: &str) {
        let term_map = bundled_term_map(name).expect("bundled term map");
        let layout = bids_schema::layout::bundled_layout(name).expect("bundled layout");
        let root = rewrite_subject(&layout.examples()[0].root, "0007");

        let facts = term_map.classify(&format!("{root}/{role_path}"));

        assert!(facts.is_some(), "{root}/{role_path} classified as nothing");
    }

    /// A subject whose files are named after another one is not a tree that HCP would write.
    #[test]
    fn a_file_named_after_its_subject_folder_is_renamed_with_it() {
        let layout = bids_schema::layout::bundled_layout("hcp").expect("bundled layout");
        let schema = Schema::load(None).expect("schema loads");
        let scale = Scale {
            subjects: 1,
            ..Scale::default()
        };

        let paths: Vec<String> = plan(&schema, &layout, &scale)
            .expect("plans")
            .into_iter()
            .map(|file| file.rel_path)
            .collect();

        for name in [
            "0001/unprocessed/3T/T1w_MPR1/0001_3T_T1w_MPR1.nii.gz",
            "0002_V1_MR/T1w/0002_V1_MR/stats/aseg.stats",
        ] {
            assert!(paths.iter().any(|path| path == name), "{name}: {paths:#?}");
        }
        let old: Vec<&String> = paths.iter().filter(|p| p.contains("000001")).collect();
        assert!(old.is_empty(), "still named after the example: {old:?}");
    }
}
