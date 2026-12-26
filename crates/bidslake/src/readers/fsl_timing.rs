//! Reader for FSL's three-column timing files (the "custom" format of an explanatory variable).
//!
//! Each line is one event of one condition: when it starts and how long it lasts, both in seconds,
//! and how strongly the model weights it. There is no header, and nothing in the file says which
//! condition it is. The name of the file does.
//!
//! That is a BIDS `events.tsv` with a row for each line and the file's name as the `trial_type`, so
//! the rows go to the table that BIDS defines for them. BIDS has no column for the weight, which
//! lands in `other_data`.
//!
//! A line that is not three numbers is skipped, and a warning says how many of them a file has.
//! HCP Aging has some in `vismotor.txt`: an onset of -8 s, no duration, and a weight. Those are not
//! events but blank times, minus the 8 s that HCP cuts from the start of the image.
//!
//! A negative onset alone is no reason to skip a line. The first trial of a run can start a fraction
//! of a second before the image does.

use std::path::Path;

use serde_json::json;

use super::{ContentReader, ReaderRows, SourceFile};

pub struct FslTiming;

impl ContentReader for FslTiming {
    fn read(&self, file: &SourceFile<'_>) -> anyhow::Result<Vec<ReaderRows>> {
        let Some(declared) = &file.declared else {
            return Ok(Vec::new());
        };
        let condition = Path::new(file.path).file_stem().and_then(|s| s.to_str());
        let (events, skipped) = parse_events(file.content);
        if skipped > 0 {
            eprintln!(
                "Warning: skipping {skipped} of the {} lines of {}: not an onset, a duration and \
                 a weight",
                events.len() + skipped,
                file.path
            );
        }
        let rows = events
            .into_iter()
            .map(|[onset, duration, weight]| {
                // No `row_idx`: an event is found by its onset, not by its line, and a table
                // that is not `ordered` would keep the key in `other_data`.
                json!({
                    "file_id": file.file_id.to_string(),
                    "onset": onset,
                    "duration": duration,
                    "trial_type": condition,
                    "weight": weight,
                })
            })
            .collect();
        Ok(vec![ReaderRows {
            table: declared.table.to_string(),
            rows,
            undeclared: Vec::new(),
        }])
    }
}

/// The events of a timing file, and how many of its lines are not one. Blank lines do not count.
fn parse_events(content: &str) -> (Vec<[f64; 3]>, usize) {
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    let events: Vec<[f64; 3]> = lines.iter().copied().filter_map(parse_event).collect();
    let skipped = lines.len() - events.len();
    (events, skipped)
}

/// The onset, duration and weight on a line, or `None` if it is not three numbers.
fn parse_event(line: &str) -> Option<[f64; 3]> {
    let values: Vec<f64> = line
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    values.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::testing::read;
    use rstest::rstest;

    #[test]
    fn each_line_is_an_event_of_the_condition_the_file_is_named_for() {
        let path = "sub/Results/tfMRI_WM_LR/EVs/0bk_body.txt";

        let out = read(
            &FslTiming,
            "events",
            path,
            "36.1\t27.5\t1\n107.2\t27.5\t0.5\n",
            &[],
        );

        assert_eq!(out[0].table, "events");
        assert_eq!(
            out[0].rows,
            [(36.1, 1.0), (107.2, 0.5)].map(|(onset, weight)| json!({
                "file_id": "00000000-0000-0000-0000-000000000000",
                "onset": onset, "duration": 27.5, "trial_type": "0bk_body", "weight": weight,
            }))
        );
    }

    /// HCP writes an empty file for a condition that a run has no events of, so that is no reason
    /// to warn.
    #[rstest]
    #[case::empty_file("", 0, 0)]
    #[case::blank_line("36.1\t27.5\t1\n\n", 1, 0)]
    #[case::starts_before_the_image("-0.02 0.6 1\n2.4 0.6 1\n", 2, 0)]
    #[case::hcp_aging_vismotor("-8.0  1\n18.1 27.0 1\n", 1, 1)]
    #[case::header("onset duration weight\n36.1 27.5 1\n", 1, 1)]
    fn a_line_that_is_not_three_numbers_is_skipped_and_counted(
        #[case] content: &str,
        #[case] events: usize,
        #[case] skipped: usize,
    ) {
        let parsed = parse_events(content);

        assert_eq!((parsed.0.len(), parsed.1), (events, skipped));
    }
}
