//! Reader for FSL's three-column timing files (the "custom" format of an explanatory variable).
//!
//! Each line is one event of one condition: when it starts and how long it lasts, both in seconds,
//! and how strongly the model weights it. There is no header, and nothing in the file says which
//! condition it is. The name of the file does.
//!
//! That is a BIDS `events.tsv` with a row for each line and the file's name as the `trial_type`, so
//! the rows go to the table that BIDS defines for them. BIDS has no column for the weight, which
//! lands in `other_data`.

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
        let rows = file
            .content
            .lines()
            .filter_map(parse_event)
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

    /// HCP writes an empty file for a condition that a run has no events of.
    #[rstest]
    #[case::empty_file("")]
    #[case::too_few_columns("36.1 27.5\n")]
    #[case::header("onset duration weight\n")]
    fn a_line_that_is_not_three_numbers_is_no_event(#[case] content: &str) {
        let out = read(&FslTiming, "events", "sub/EVs/fear.txt", content, &[]);

        assert!(out[0].rows.is_empty());
    }
}
