//! Reader for the `Contrasts.txt` of an HCP second-level task analysis.
//!
//! The analysis numbers its contrasts and names its folders by the number: `cope11.feat`. What the
//! eleventh contrast compares is on the eleventh line of `Contrasts.txt`, and nowhere else. A name
//! can hold any character (`2BK-0BK`), so BIDS could not have it as a label.
//!
//! One row per line. The number is a string, as a label is, so the rows join as they are to files
//! that are labelled with the number of their contrast.

use serde_json::json;

use super::{ContentReader, ReaderRows, SourceFile};

pub struct HcpContrasts;

impl ContentReader for HcpContrasts {
    fn read(&self, file: &SourceFile<'_>) -> anyhow::Result<Vec<ReaderRows>> {
        let Some(declared) = &file.declared else {
            return Ok(Vec::new());
        };
        let rows = file
            .content
            .lines()
            .map(str::trim)
            .enumerate()
            // Skipped after it was counted: a line without a name is still a contrast's.
            .filter(|(_, name)| !name.is_empty())
            .map(|(i, name)| {
                json!({
                    "file_id": file.file_id.to_string(),
                    "row_idx": i,
                    "contrast": (i + 1).to_string(),
                    "contrast_name": name,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::testing::read;

    #[test]
    fn a_contrast_is_numbered_by_its_line() {
        let out = read(
            &HcpContrasts,
            "hcp_contrasts",
            "sub/Results/tfMRI_WM/tfMRI_WM_hp200_s2_level2.feat/Contrasts.txt",
            "FACES\n\nneg_FACES-SHAPES\n",
            &[],
        );

        let numbered: Vec<_> = out[0]
            .rows
            .iter()
            .map(|r| (r["contrast"].clone(), r["contrast_name"].clone()))
            .collect();
        assert_eq!(
            numbered,
            [
                (json!("1"), json!("FACES")),
                (json!("3"), json!("neg_FACES-SHAPES")),
            ]
        );
    }
}
