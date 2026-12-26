//! The producer for a tree that exists somewhere else: a list of its file names.
//!
//! A layout has one path of each kind, which shows that a term map knows the kinds. Whether it
//! knows every *name* is another question. A pipeline may write thousands of files for a subject,
//! and which ones depends on its version and options, so no document lists them. `find` does, and
//! a list of names can come from a place that the data itself cannot leave:
//!
//! ```text
//! cd <dataset> && find . -type f > names.txt
//! ```
//!
//! With `--explain` that list is all it takes to see what an adapter makes of the dataset. Without
//! it, the tree gets written: every name in the list, and a body in each file that the term maps
//! know and something reads. A tree of that size and shape is also what a benchmark needs, because
//! a layout tree has dozens of files for a subject where the real one has thousands.

use std::path::{Component, Path};

use anyhow::{Result, bail};
use bids_schema::term_map::TermMap;
use bidslake::schema::Schema;

use crate::producers::projected;
use crate::{PlannedFile, Scale};

/// The file names of a tree, and the term maps that are to know them.
pub struct Listing {
    name: String,
    paths: Vec<String>,
    term_maps: Vec<(String, TermMap)>,
}

impl Listing {
    /// A tree called `name` from `text`, which has one path on each line as `find` prints them.
    ///
    /// The paths are relative to the dataset root, and a leading `./` is dropped. Each term map
    /// comes with the name of its adapter, or whatever it is to be called in a report.
    ///
    /// Fails on a path that leaves the root, which the tree would be written to as well.
    pub fn new(
        name: impl Into<String>,
        text: &str,
        term_maps: Vec<(String, TermMap)>,
    ) -> Result<Self> {
        let mut paths = Vec::new();
        for line in text.lines() {
            let path = line.strip_prefix("./").unwrap_or(line);
            if path.is_empty() {
                continue;
            }
            let below_the_root = Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_)));
            if !below_the_root {
                bail!(
                    "{line:?} is not a path inside the dataset. List the files from within it: \
                     `cd <dataset> && find . -type f`"
                );
            }
            paths.push(path.to_string());
        }
        paths.sort_unstable();
        paths.dedup();
        Ok(Self {
            name: name.into(),
            paths,
            term_maps,
        })
    }

    /// What the tree is called.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Every file in the list. `scale` decides how many rows a table gets. How many subjects there are
/// is up to the list.
pub fn plan(schema: &Schema, listing: &Listing, scale: &Scale) -> Vec<PlannedFile> {
    let term_maps: Vec<(&str, &TermMap)> = listing
        .term_maps
        .iter()
        .map(|(name, map)| (name.as_str(), map))
        .collect();
    projected::plan(schema, &term_maps, listing.paths.clone(), scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bids_schema::term_map::bundled_term_map;
    use rstest::rstest;

    fn listing(text: &str) -> Result<Listing> {
        let freesurfer = bundled_term_map("freesurfer").expect("bundled term map");
        Listing::new("names", text, vec![("freesurfer".to_string(), freesurfer)])
    }

    #[test]
    fn a_list_is_read_as_find_prints_it() {
        let listing = listing("./bert/b\n./bert/a.c/d\n\nbert/b\n").expect("a valid list");

        assert_eq!(listing.paths, ["bert/a.c/d", "bert/b"]);
    }

    /// The tree is written where the caller says and nowhere else.
    #[rstest]
    #[case::absolute("/data/bert/stats/aseg.stats")]
    #[case::above_the_root("bert/../../stats/aseg.stats")]
    fn a_path_outside_the_dataset_is_refused(#[case] path: &str) {
        let error = listing(path).err().expect("refused").to_string();

        assert!(error.contains(path), "{error}");
    }

    /// The names in a list are what its author wants to know about, so one that no term map knows
    /// has to come out as a failed claim.
    #[test]
    fn a_name_that_no_term_map_knows_is_reported() {
        let schema = Schema::load(None).expect("schema loads");
        let listing = listing("bert/stats/aseg.stats\nbert/no/such/file\n").expect("a valid list");
        let files = plan(&schema, &listing, &Scale::default());
        let manifest = crate::Manifest {
            files,
            producer: "names".to_string(),
            adapters: Vec::new(),
            hazards: crate::Hazards::NONE,
            bidsignore: false,
        };
        let freesurfer = bundled_term_map("freesurfer").expect("bundled term map");

        let violations = manifest
            .verify(&schema, &[freesurfer])
            .expect_err("one path is unknown");

        let unknown: Vec<&str> = violations.iter().map(|v| v.rel_path.as_str()).collect();
        assert_eq!(unknown, ["bert/no/such/file"]);
    }
}
