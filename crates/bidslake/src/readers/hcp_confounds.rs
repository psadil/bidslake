//! Reader for the head motion and tissue signals of one HCP run.
//!
//! The HCP pipelines write what fMRIPrep would put in one confounds table to five text files, all
//! in the run's folder. Each has one line per volume and no header:
//!
//! - `Movement_Regressors.txt`: three translations in mm, three rotations in **degrees**, and then
//!   how much each of the six changed since the volume before.
//! - `Movement_RelativeRMS.txt` and `Movement_AbsoluteRMS.txt`: how far the head moved, in mm,
//!   since the volume before and since the first one.
//! - `<run>_CSF.txt` and `<run>_WM.txt`: the mean signal in each tissue. Not every run has them.
//!
//! The first is the file that is read, and the rows are keyed by it. The other four are its
//! [`siblings`](ContentReader::siblings). A column that fMRIPrep has too gets fMRIPrep's name, and
//! head motion gets fMRIPrep's units as well, so the rotations are converted to radians here. A
//! view that several pipelines share matches their columns by name and converts nothing
//! (docs/adr/0003).

use serde_json::{Value, json};

use super::{ContentReader, ReaderRows, SourceFile};

/// What starts each line of `Movement_Regressors.txt`.
const TRANSLATIONS: [&str; 3] = ["trans_x", "trans_y", "trans_z"];
/// What comes next, in degrees.
const ROTATIONS: [&str; 3] = ["rot_x", "rot_y", "rot_z"];
/// What ends the line: the change in each of the six since the volume before. They are not stored,
/// because they are differences between rows that are. HCP gives them no name, so these are the
/// names fMRIPrep has for its own.
const DERIVATIVES: [&str; 6] = [
    "trans_x_derivative1",
    "trans_y_derivative1",
    "trans_z_derivative1",
    "rot_x_derivative1",
    "rot_y_derivative1",
    "rot_z_derivative1",
];
/// How many values a line has.
const WIDTH: usize = TRANSLATIONS.len() + ROTATIONS.len() + DERIVATIVES.len();

pub struct HcpConfounds;

impl ContentReader for HcpConfounds {
    fn siblings(&self, path: &str) -> Vec<String> {
        one_column_files(path)
            .into_iter()
            .map(|(path, _)| path)
            .collect()
    }

    fn read(&self, file: &SourceFile<'_>) -> anyhow::Result<Vec<ReaderRows>> {
        let Some(declared) = &file.declared else {
            return Ok(Vec::new());
        };
        let volumes: Vec<&str> = lines(file.content).collect();
        let mut columns: Vec<(&str, Vec<Option<f64>>)> = Vec::new();
        for (path, column) in one_column_files(file.path) {
            let Some(body) = file.siblings.get(&path) else {
                continue;
            };
            let values: Vec<Option<f64>> = lines(body).map(|v| v.parse().ok()).collect();
            // Only the line number says which volume a value belongs to. With a line missing,
            // which volumes the rest belong to is a guess.
            if values.len() != volumes.len() {
                eprintln!(
                    "Warning: {path} has {} values for the {} volumes of {}; not reading it",
                    values.len(),
                    volumes.len(),
                    file.path
                );
                continue;
            }
            columns.push((column, values));
        }

        let rows = volumes
            .iter()
            .enumerate()
            .map(|(i, line)| {
                let mut row = serde_json::Map::new();
                row.insert("file_id".to_string(), json!(file.file_id.to_string()));
                row.insert("row_idx".to_string(), json!(i));
                // Every line is a volume, also one that cannot be parsed: it keeps its row, with
                // no motion in it.
                if let Some(values) = parse_regressors(line) {
                    let (translations, rest) = values.split_at(TRANSLATIONS.len());
                    for (name, mm) in TRANSLATIONS.iter().zip(translations) {
                        row.insert(name.to_string(), json!(mm));
                    }
                    for (name, degrees) in ROTATIONS.iter().zip(rest) {
                        row.insert(name.to_string(), json!(degrees.to_radians()));
                    }
                }
                for (name, values) in &columns {
                    row.insert(name.to_string(), json!(values[i]));
                }
                Value::Object(row)
            })
            .collect();
        Ok(vec![ReaderRows {
            table: declared.table.to_string(),
            rows,
            undeclared: DERIVATIVES.map(str::to_string).to_vec(),
        }])
    }
}

/// The files beside `path` that hold one more column each, with the name of that column. The
/// tissue signals carry the name of the run, which is also the name of its folder.
fn one_column_files(path: &str) -> Vec<(String, &'static str)> {
    let Some((folder, _)) = path.rsplit_once('/') else {
        return Vec::new();
    };
    let run = folder.rsplit('/').next().unwrap_or(folder);
    vec![
        (format!("{folder}/Movement_RelativeRMS.txt"), "rmsd"),
        (format!("{folder}/Movement_AbsoluteRMS.txt"), "absolute_rms"),
        (format!("{folder}/{run}_CSF.txt"), "csf"),
        (format!("{folder}/{run}_WM.txt"), "white_matter"),
    ]
}

/// The lines that hold a volume: all but the blank ones, of which a file may have some at its end.
fn lines(body: &str) -> impl Iterator<Item = &str> {
    body.lines().map(str::trim).filter(|line| !line.is_empty())
}

/// One line of `Movement_Regressors.txt`, or `None` if it is not [`WIDTH`] numbers.
fn parse_regressors(line: &str) -> Option<Vec<f64>> {
    let values: Vec<f64> = line
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    (values.len() == WIDTH).then_some(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::testing::read;

    const REGRESSORS: &str = "sub/Results/rfMRI_REST1_LR/Movement_Regressors.txt";
    /// Two volumes, the second one 0.5 mm further along x and turned by 180 degrees around it.
    const MOTION: &str = "0 0 0 0 0 0 0 0 0 0 0 0\n0.5 0 0 180 0 0 0.5 0 0 180 0 0\n";

    #[test]
    fn a_volume_gets_its_values_from_all_five_files() {
        let folder = "sub/Results/rfMRI_REST1_LR";
        let siblings = [
            (format!("{folder}/Movement_RelativeRMS.txt"), "0\n0.25\n"),
            (format!("{folder}/Movement_AbsoluteRMS.txt"), "0\n0.75\n"),
            (format!("{folder}/rfMRI_REST1_LR_CSF.txt"), "100\n101\n"),
            (format!("{folder}/rfMRI_REST1_LR_WM.txt"), "200\n201\n"),
        ];
        let siblings: Vec<(&str, &str)> = siblings.iter().map(|(p, b)| (p.as_str(), *b)).collect();
        assert_eq!(
            HcpConfounds.siblings(REGRESSORS),
            siblings.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
            "the files it asks for"
        );

        let out = read(
            &HcpConfounds,
            "hcp_confounds",
            REGRESSORS,
            MOTION,
            &siblings,
        );

        assert_eq!(out.len(), 1);
        assert_eq!(out[0].table, "hcp_confounds");
        assert_eq!(out[0].rows.len(), 2);
        assert_eq!(
            out[0].rows[1],
            json!({
                "file_id": "00000000-0000-0000-0000-000000000000",
                "row_idx": 1,
                "trans_x": 0.5, "trans_y": 0.0, "trans_z": 0.0,
                "rot_x": std::f64::consts::PI, "rot_y": 0.0, "rot_z": 0.0,
                "rmsd": 0.25, "absolute_rms": 0.75,
                "csf": 101.0, "white_matter": 201.0,
            })
        );
    }

    /// The derivatives are in the file and not in the rows, so the reader has to say so.
    #[test]
    fn the_columns_it_skips_are_named() {
        let out = read(&HcpConfounds, "hcp_confounds", REGRESSORS, MOTION, &[]);

        assert_eq!(out[0].undeclared, DERIVATIVES);
        assert!(out[0].rows[1].get("trans_x_derivative1").is_none());
    }

    /// A sibling with a line too few does not say which volume its values belong to.
    #[test]
    fn a_sibling_that_does_not_line_up_is_left_out() {
        let short = [("sub/Results/rfMRI_REST1_LR/Movement_RelativeRMS.txt", "0\n")];

        let out = read(&HcpConfounds, "hcp_confounds", REGRESSORS, MOTION, &short);

        assert_eq!(out[0].rows.len(), 2);
        assert!(out[0].rows[0].get("rmsd").is_none());
        assert_eq!(out[0].rows[1]["trans_x"], 0.5);
    }

    /// The line number is the volume, so a bad line must not move the ones after it.
    #[test]
    fn a_line_that_cannot_be_parsed_keeps_its_row() {
        let motion = "0 0 0 0 0 0 0 0 0 0 0 0\nnot numbers\n1 0 0 0 0 0 0 0 0 0 0 0\n\n";

        let out = read(&HcpConfounds, "hcp_confounds", REGRESSORS, motion, &[]);

        assert_eq!(
            out[0].rows.len(),
            3,
            "the blank line at the end is no volume"
        );
        assert!(out[0].rows[1].get("trans_x").is_none());
        assert_eq!(out[0].rows[2]["row_idx"], 2);
        assert_eq!(out[0].rows[2]["trans_x"], 1.0);
    }
}
