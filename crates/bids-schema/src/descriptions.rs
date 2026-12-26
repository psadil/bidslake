//! What the `desc` labels of an adapter mean.
//!
//! BIDS has a dataset explain its `desc` labels in a `descriptions.tsv` at its root, one row for
//! each label. A producer whose files are not BIDS-named ships no such file, and the labels are
//! not its own either: they are what the adapter's term map calls its files. So the adapter brings
//! the file along, in the same format, as `data/descriptions/<name>.tsv`.
//!
//! [`bundled_term_map`](crate::term_map::bundled_term_map) attaches it to the map that gives the
//! labels out, because a label means what *that* map says it does. Two producers may use one word
//! for different things.

use std::collections::BTreeMap;
use std::str::FromStr;

/// The columns that BIDS requires of a `descriptions.tsv`, in the order an adapter's has them.
const HEADER: [&str; 2] = ["desc_id", "description"];

/// Why the text of a `descriptions.tsv` could not be used.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DescriptionsError {
    /// The first line is something other than the two required columns.
    #[error("expected the columns `desc_id` and `description`, found {found:?}")]
    Header {
        /// The first line, as it was read.
        found: String,
    },
    /// A line that is not a `desc-<label>` and a description, separated by one tab.
    #[error("line {line} is not `desc-<label>`, a tab and a description")]
    Row {
        /// Which line, counted from 1 with the header.
        line: usize,
    },
    /// A label that an earlier line describes already.
    #[error("line {line} describes `{label}` again")]
    Repeated {
        /// Which line, counted from 1 with the header.
        line: usize,
        /// The label, without its `desc-` prefix.
        label: String,
    },
}

/// A parsed `descriptions.tsv`: each `desc` label, and what it means.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Descriptions(BTreeMap<String, String>);

impl Descriptions {
    /// What `label` means. The label is written the way an entity's value is, without the `desc-`
    /// prefix that the file gives it.
    pub fn get(&self, label: &str) -> Option<&str> {
        self.0.get(label).map(String::as_str)
    }

    /// Every label that has a description, in order.
    pub fn labels(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

impl FromStr for Descriptions {
    type Err = DescriptionsError;

    fn from_str(tsv: &str) -> Result<Self, Self::Err> {
        let mut lines = tsv.lines().enumerate();
        let header = lines.next().map_or("", |(_, line)| line);
        if !header.split('\t').eq(HEADER) {
            return Err(DescriptionsError::Header {
                found: header.to_string(),
            });
        }
        let mut by_label = BTreeMap::new();
        for (i, text) in lines {
            let line = i + 1;
            let (label, description) = text
                .strip_prefix("desc-")
                .and_then(|row| row.split_once('\t'))
                .filter(|(label, description)| {
                    !label.is_empty()
                        && !description.trim().is_empty()
                        && !description.contains('\t')
                })
                .ok_or(DescriptionsError::Row { line })?;
            if by_label
                .insert(label.to_string(), description.to_string())
                .is_some()
            {
                return Err(DescriptionsError::Repeated {
                    line,
                    label: label.to_string(),
                });
            }
        }
        Ok(Self(by_label))
    }
}

/// The `descriptions.tsv` of a bundled adapter, or `None` for one that has none.
pub fn bundled_descriptions_source(name: &str) -> Option<&'static str> {
    match name {
        "hcp" => Some(include_str!("../data/descriptions/hcp.tsv")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term_map::{BUNDLED_TERM_MAP_NAMES, TermMapFile, bundled_term_map_source};
    use rstest::rstest;
    use std::collections::BTreeSet;

    #[test]
    fn a_label_is_looked_up_without_its_prefix() {
        let descriptions: Descriptions = "desc_id\tdescription\n\
             desc-preproc\tPreprocessed\n\
             desc-brain\tBrain, without the skull\n"
            .parse()
            .unwrap();

        assert_eq!(descriptions.get("preproc"), Some("Preprocessed"));
        assert_eq!(descriptions.get("desc-preproc"), None);
        assert_eq!(
            descriptions.labels().collect::<Vec<_>>(),
            ["brain", "preproc"]
        );
    }

    #[rstest]
    #[case::empty_file("", DescriptionsError::Header { found: String::new() })]
    #[case::no_header(
        "desc-preproc\tPreprocessed\n",
        DescriptionsError::Header { found: "desc-preproc\tPreprocessed".to_string() }
    )]
    #[case::no_prefix(
        "desc_id\tdescription\npreproc\tPreprocessed\n",
        DescriptionsError::Row { line: 2 }
    )]
    #[case::no_description(
        "desc_id\tdescription\ndesc-preproc\t\n",
        DescriptionsError::Row { line: 2 }
    )]
    #[case::repeated_label(
        "desc_id\tdescription\ndesc-a\tone\ndesc-a\ttwo\n",
        DescriptionsError::Repeated { line: 3, label: "a".to_string() }
    )]
    fn a_malformed_file_is_refused(#[case] tsv: &str, #[case] expected: DescriptionsError) {
        assert_eq!(tsv.parse::<Descriptions>(), Err(expected));
    }

    /// Every `desc` label a term map can give out: the ones a mapping states, and the ones it
    /// takes from the path. The second kind has to be a list of words, because the labels of
    /// anything wider could not be described ahead of time.
    fn desc_labels(map: &str) -> BTreeSet<String> {
        let source = bundled_term_map_source(map).expect("registered");
        let map: TermMapFile = serde_json::from_str(source).expect("bundled term map");
        let mut labels = BTreeSet::new();
        for mapping in &map.mappings {
            labels.extend(mapping.entities.get("desc").cloned());
            if let Some((_, rest)) = mapping.template.split_once("(?P<desc>") {
                let (words, _) = rest.split_once(')').expect("the group is closed");
                assert!(
                    words.chars().all(|c| c.is_ascii_alphanumeric() || c == '|'),
                    "{words:?} in {:?} is not a list of labels",
                    mapping.template
                );
                labels.extend(words.split('|').map(str::to_string));
            }
        }
        labels
    }

    /// An adapter that describes its labels describes all of them, and nothing else: a label
    /// without a description is one that a reader of the catalog has to guess at, and a
    /// description without a label is left over from a mapping that changed.
    #[test]
    fn a_bundled_adapter_describes_exactly_the_labels_it_gives_out() {
        let described: Vec<&str> = BUNDLED_TERM_MAP_NAMES
            .iter()
            .copied()
            .filter(|name| bundled_descriptions_source(name).is_some())
            .collect();
        assert_eq!(described, ["hcp"]);

        for name in described {
            let source = bundled_descriptions_source(name).expect("filtered to these");
            let descriptions: Descriptions = source.parse().expect("bundled descriptions");

            let labels: BTreeSet<String> = descriptions.labels().map(str::to_string).collect();
            assert_eq!(labels, desc_labels(name), "{name}");
        }
    }
}
