//! Dividing a dataset into parts that are indexed one after the other.
//!
//! An ingest keeps a few kilobytes for every file it is working on: the file's registry entry, its
//! metadata, the files it belongs with. A dataset can have millions of files. So
//! [`BidsParser`](crate::bids::BidsParser) works on one part of it at a time, and of the files in
//! the other parts it keeps little more than their paths, sizes and times.
//!
//! What makes that possible is where files look for each other. Metadata is inherited from the
//! folders above a file, and associated files are looked for in its own folder and in those above
//! it. So the files of one folder are indexed together, and all that a file can still need from
//! an earlier part [lies directly in a folder above it](is_above). The [`order`] of the files sees
//! to it that those come first.
//!
//! Some questions look elsewhere:
//!
//! - Whether a sidecar has an image at all. It is asked about sidecars in a datatype folder
//!   (`func`, `meg`, …) or below one. A folder there is therefore indexed together with everything
//!   below it.
//! - Which datatype a table has that lies above the datatype folders. This takes only the names of
//!   the folders below it, which the walk collects for the whole dataset.
//! - Which file an `IntendedFor` names. It can be in any folder, and is looked up in the list of
//!   all files.
//! - Which files the rows of a `scans.tsv` are about. That table and the others with a key
//!   (`participants`, `samples`, `sessions`) wait until every part is indexed.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// The order that files are indexed in: the files that lie directly in a folder, and then those of
/// its subfolders.
///
/// Two S3 keys can be the same path in different words (`a/b` and `a//b`). To the catalog they are
/// two files, so their text tells them apart.
pub(crate) fn order(a: &Path, b: &Path) -> Ordering {
    (a.parent().cmp(&b.parent()))
        .then_with(|| a.file_name().cmp(&b.file_name()))
        .then_with(|| a.as_os_str().cmp(b.as_os_str()))
}

/// Whether `path` is one of `files`, which have to be in [`order`].
pub(crate) fn contains(files: &[PathBuf], path: &str) -> bool {
    files
        .binary_search_by(|file| order(file, Path::new(path)))
        .is_ok()
}

/// Divide `files`, which have to be in [`order`], into parts to be indexed in turn.
///
/// A part has at most `limit` files, unless one folder has more, or one with everything below it
/// where that has to stay together.
pub(crate) fn divide(
    files: &[PathBuf],
    datatypes: &HashSet<String>,
    limit: usize,
) -> Vec<Range<usize>> {
    let mut parts: Vec<Range<usize>> = Vec::new();
    let mut start = 0;
    while start < files.len() {
        let end = start + kept_together(&files[start..], datatypes);
        match parts.last_mut() {
            Some(part) if end - part.start <= limit => part.end = end,
            _ => parts.push(start..end),
        }
        start = end;
    }
    parts
}

/// How many of `files`, from the first on, have to be in the same part.
fn kept_together(files: &[PathBuf], datatypes: &HashSet<String>) -> usize {
    let folder = files[0].parent();
    let with_all_below = folder
        .into_iter()
        .flatten()
        .any(|name| name.to_str().is_some_and(|name| datatypes.contains(name)));
    files
        .iter()
        .take_while(|file| {
            if with_all_below {
                folder.is_some_and(|folder| file.starts_with(folder))
            } else {
                file.parent() == folder
            }
        })
        .count()
}

/// Whether `file` lies directly in a folder above the one that `next` is in, so that the part
/// beginning with `next` can still need it.
pub(crate) fn is_above(file: &Path, next: &Path) -> bool {
    match (file.parent(), next.parent()) {
        (Some(folder), Some(of_next)) => folder != of_next && of_next.starts_with(folder),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn datatypes() -> HashSet<String> {
        ["anat", "func"].map(str::to_string).into()
    }

    fn in_order(paths: impl IntoIterator<Item = impl Into<PathBuf>>) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = paths.into_iter().map(Into::into).collect();
        files.sort_by(|a, b| order(a, b));
        files
    }

    /// The files of each part.
    fn parts(paths: &[&str], limit: usize) -> Vec<Vec<String>> {
        let files = in_order(paths.iter().copied());
        divide(&files, &datatypes(), limit)
            .into_iter()
            .map(|part| {
                files[part]
                    .iter()
                    .map(|file| file.to_string_lossy().into_owned())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_folders_own_files_come_before_its_subfolders() {
        let expected = ["b.txt", "z.txt", "a/z.txt", "a/b/c.txt", "a-b/c.txt"];
        let files = in_order(expected);
        assert_eq!(files, expected.map(PathBuf::from));
    }

    #[test]
    fn what_fits_is_one_part() {
        let files = ["README", "sub-01/anat/a.nii", "sub-02/anat/b.nii"];
        assert_eq!(parts(&files, 3), [files]);
        assert!(parts(&[], 3).is_empty());
    }

    #[test]
    fn a_folder_is_never_divided() {
        assert_eq!(
            parts(&["1", "2", "3", "sub-01/xfm/4", "sub-01/xfm/a/5"], 2),
            [vec!["1", "2", "3"], vec!["sub-01/xfm/4", "sub-01/xfm/a/5"]]
        );
        assert_eq!(
            parts(&["sub-01/xfm/4", "sub-01/xfm/a/5"], 1),
            [["sub-01/xfm/4"], ["sub-01/xfm/a/5"]]
        );
    }

    /// `func` has a sidecar of its own, which may be about an image below. `anat` has none, so each
    /// of its folders can go by itself, but not what is below that.
    #[test]
    fn from_a_datatype_folder_down_a_folder_keeps_what_is_below_it() {
        assert_eq!(
            parts(
                &[
                    "anat/sub-01/x.json",
                    "anat/sub-01/run/1.nii",
                    "anat/sub-02/x.json",
                    "sub-01/func/x.json",
                    "sub-01/func/a/1.nii",
                    "sub-01/func/b/c/2.nii",
                ],
                1
            ),
            [
                vec!["anat/sub-01/x.json", "anat/sub-01/run/1.nii"],
                vec!["anat/sub-02/x.json"],
                vec![
                    "sub-01/func/x.json",
                    "sub-01/func/a/1.nii",
                    "sub-01/func/b/c/2.nii"
                ],
            ]
        );
    }

    /// As text, `sub-1-x/…` and `sub-1.txt` come before `sub-1/…`.
    #[test]
    fn a_folder_is_told_from_one_whose_name_begins_the_same() {
        assert_eq!(
            parts(
                &["sub-1/a", "sub-1/b", "sub-1-x/a", "sub-1.txt", "sub-10/a"],
                1
            ),
            [
                vec!["sub-1.txt"],
                vec!["sub-1/a", "sub-1/b"],
                vec!["sub-1-x/a"],
                vec!["sub-10/a"],
            ]
        );
    }

    #[test]
    fn contains_compares_the_text() {
        let files = in_order(["sub-1/a", "sub-1-x/a", "b/c", "b//c", "z"]);
        for path in ["sub-1/a", "sub-1-x/a", "b/c", "b//c", "z"] {
            assert!(contains(&files, path), "{path}");
        }
        for path in ["sub-1", "sub-1//a", "./z", "z/", "", "zz"] {
            assert!(!contains(&files, path), "{path}");
        }
    }

    #[test]
    fn only_what_lies_directly_in_a_folder_above_is_above() {
        let above = |file: &str, next: &str| is_above(Path::new(file), Path::new(next));
        assert!(above("x.json", "sub-1/func/a.nii"));
        assert!(above("sub-1/x.json", "sub-1/func/a.nii"));
        assert!(!above("sub-1/func/x.json", "sub-1/func/a.nii"));
        assert!(!above("sub-1/anat/x.json", "sub-1/func/a.nii"));
        assert!(!above("sub-1/x.json", "sub-1-x/func/a.nii"));
        assert!(!above("sub-1/x.json", "sub-2/func/a.nii"));
    }

    proptest! {
        /// What indexing in parts rests on. Every file is in one part. When its part comes up, all
        /// that lies directly in a folder above the file is in that part, or still remembered from
        /// an earlier one. And for a file at or below a datatype folder, so is everything below
        /// its folder.
        #[test]
        fn every_file_finds_what_it_looks_for(
            paths in prop::collection::btree_set(
                prop::collection::vec("(anat|func|a|b|a-b|c)", 0..4).prop_flat_map(|folders| {
                    "[x-z]".prop_map(move |name| {
                        folders.iter().map(String::as_str).chain([name.as_str()])
                            .collect::<Vec<_>>().join("/")
                    })
                }),
                0..60,
            ),
            limit in 1..20usize,
        ) {
            let files = in_order(paths);
            let datatypes = datatypes();
            let parts = divide(&files, &datatypes, limit);
            let joined: Vec<usize> = parts.iter().cloned().flatten().collect();
            prop_assert_eq!(joined, (0..files.len()).collect::<Vec<_>>());

            let mut remembered: Vec<&PathBuf> = Vec::new();
            for part in parts {
                let own = &files[part.clone()];
                for file in own {
                    let folder = file.parent().unwrap();
                    let in_datatype_folder =
                        folder.iter().any(|name| datatypes.contains(name.to_str().unwrap()));
                    for other in &files {
                        if folder.starts_with(other.parent().unwrap()) {
                            prop_assert!(
                                own.contains(other) || remembered.contains(&other),
                                "{:?} does not find {:?} above it", file, other
                            );
                        }
                        if in_datatype_folder && other.starts_with(folder) {
                            prop_assert!(
                                own.contains(other),
                                "{:?} does not find {:?} below it", file, other
                            );
                        }
                    }
                }
                // Over the limit only if there was nowhere to divide it.
                let first = own[0].parent().unwrap();
                let in_datatype_folder =
                    first.iter().any(|name| datatypes.contains(name.to_str().unwrap()));
                let one_folder = own.iter().all(|file| {
                    file.parent() == Some(first) || in_datatype_folder && file.starts_with(first)
                });
                prop_assert!(own.len() <= limit || one_folder, "{:?} could have been divided", own);
                if let Some(next) = files.get(part.end) {
                    remembered.extend(own);
                    remembered.retain(|file| is_above(file, next));
                }
            }
        }
    }
}
