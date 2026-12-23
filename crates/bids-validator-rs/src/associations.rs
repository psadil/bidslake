use crate::files::bval::parse_bval_bvec;
use crate::files::json::load_json;
use crate::files::tsv::load_tsv_columns;
use crate::filetree::{BidsFile, FileTree};
use crate::inheritance::read_sidecars;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Container for dynamically loaded BIDS associated files.
///
/// **Important Note on Serialization**:
/// The `#[serde(skip_serializing_if = "Option::is_none")]` annotations are required for
/// all fields in this struct. BIDS schema rules often check for the existence of an
/// association using the `"key" in object` expression (e.g., `"bval" in associations`).
/// If `Option::is_none` fields are not skipped during serialization, they will be serialized
/// into the context as `"key": null`. The schema expression evaluator will see the key
/// exists and evaluate `"key" in associations` to `true`, breaking missing file checks
/// like `DWI_MISSING_BVAL`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BidsAssociations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<EventsAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aslcontext: Option<AslContextAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub m0scan: Option<M0ScanAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magnitude: Option<MagnitudeAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magnitude1: Option<Magnitude1Association>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bval: Option<BvalAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bvec: Option<BvecAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<ChannelsAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub electrodes: Option<ElectrodesAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordsystem: Option<CoordsystemAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordsystems: Option<CoordsystemsAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub physio: Option<PhysioAssociation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub atlas_description: Option<AtlasDescriptionAssociation>,
}

impl BidsAssociations {
    pub async fn load(&mut self, assoc_name: &str, file: &BidsFile, tree: &FileTree) {
        match assoc_name {
            "events" => self.events = Some(EventsAssociation::from_file(file, tree).await),
            "aslcontext" => self.aslcontext = Some(AslContextAssociation::from_file(file).await),
            "m0scan" => self.m0scan = Some(M0ScanAssociation::from_file(file)),
            "magnitude" => self.magnitude = Some(MagnitudeAssociation::from_file(file)),
            "magnitude1" => self.magnitude1 = Some(Magnitude1Association::from_file(file)),
            "bval" => self.bval = Some(BvalAssociation::from_file(file).await),
            "bvec" => self.bvec = Some(BvecAssociation::from_file(file).await),
            "channels" => self.channels = Some(ChannelsAssociation::from_file(file).await),
            "electrodes" => self.electrodes = Some(ElectrodesAssociation::from_file(file)),
            "coordsystem" => self.coordsystem = Some(CoordsystemAssociation::from_file(file)),
            "physio" => self.physio = Some(PhysioAssociation::from_file(file, tree).await),
            "atlas_description" => {
                self.atlas_description = Some(AtlasDescriptionAssociation::from_file(file))
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsAssociation {
    pub path: String,
    pub onset: Option<Vec<f64>>,
    pub sidecar: Option<Value>,
}

impl EventsAssociation {
    pub async fn from_file(file: &BidsFile, tree: &FileTree) -> Self {
        let columns = load_tsv_columns(file).await.unwrap_or_default();
        let onset = columns
            .get("onset")
            .map(|c| c.iter().filter_map(|s| s.parse::<f64>().ok()).collect());
        let sidecar = read_sidecars(file, tree).await.0;

        let sidecar = if sidecar.is_null() {
            None
        } else {
            Some(sidecar)
        };

        Self {
            path: file.path.clone(),
            onset,
            sidecar,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AslContextAssociation {
    pub path: String,
    pub n_rows: i64,
    pub volume_type: Option<Vec<String>>,
}

impl AslContextAssociation {
    pub async fn from_file(file: &BidsFile) -> Self {
        let columns = load_tsv_columns(file).await.unwrap_or_default();
        let volume_type = columns.get("volume_type").cloned();
        let n_rows = volume_type.as_ref().map(|v| v.len() as i64).unwrap_or(0);

        Self {
            path: file.path.clone(),
            n_rows,
            volume_type,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct M0ScanAssociation {
    pub path: String,
}

impl M0ScanAssociation {
    pub fn from_file(file: &BidsFile) -> Self {
        Self {
            path: file.path.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MagnitudeAssociation {
    pub path: String,
}

impl MagnitudeAssociation {
    pub fn from_file(file: &BidsFile) -> Self {
        Self {
            path: file.path.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Magnitude1Association {
    pub path: String,
}

impl Magnitude1Association {
    pub fn from_file(file: &BidsFile) -> Self {
        Self {
            path: file.path.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BvalAssociation {
    pub path: String,
    pub n_cols: i64,
    pub n_rows: i64,
    pub values: Vec<f64>,
}

impl BvalAssociation {
    pub async fn from_file(file: &BidsFile) -> Self {
        if let Some(parsed) = parse_bval_bvec(file).await {
            let n_cols = parsed.get("n_cols").and_then(|v| v.as_i64()).unwrap_or(0);
            let n_rows = parsed.get("n_rows").and_then(|v| v.as_i64()).unwrap_or(0);

            let values = parsed
                .get("values")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_f64()).collect())
                .unwrap_or_default();

            Self {
                path: file.path.clone(),
                n_cols,
                n_rows,
                values,
            }
        } else {
            Self {
                path: file.path.clone(),
                n_cols: 0,
                n_rows: 0,
                values: Vec::new(),
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BvecAssociation {
    pub path: String,
    pub n_cols: i64,
    pub n_rows: i64,
}

impl BvecAssociation {
    pub async fn from_file(file: &BidsFile) -> Self {
        if let Some(parsed) = parse_bval_bvec(file).await {
            let n_cols = parsed.get("n_cols").and_then(|v| v.as_i64()).unwrap_or(0);
            let n_rows = parsed.get("n_rows").and_then(|v| v.as_i64()).unwrap_or(0);

            Self {
                path: file.path.clone(),
                n_cols,
                n_rows,
            }
        } else {
            Self {
                path: file.path.clone(),
                n_cols: 0,
                n_rows: 0,
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelsAssociation {
    pub path: String,
    pub r#type: Option<Vec<String>>,
    pub short_channel: Option<Vec<String>>,
    pub sampling_frequency: Option<Vec<String>>,
}

impl ChannelsAssociation {
    pub async fn from_file(file: &BidsFile) -> Self {
        let columns = load_tsv_columns(file).await.unwrap_or_default();
        Self {
            path: file.path.clone(),
            r#type: columns.get("type").cloned(),
            short_channel: columns.get("short_channel").cloned(),
            sampling_frequency: columns.get("sampling_frequency").cloned(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElectrodesAssociation {
    pub path: String,
}

impl ElectrodesAssociation {
    pub fn from_file(file: &BidsFile) -> Self {
        Self {
            path: file.path.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoordsystemAssociation {
    pub path: String,
}

impl CoordsystemAssociation {
    pub fn from_file(file: &BidsFile) -> Self {
        Self {
            path: file.path.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoordsystemsAssociation {
    pub paths: Vec<String>,
    pub spaces: Vec<String>,
    #[serde(rename = "ParentCoordinateSystems")]
    pub parent_coordinate_systems: Vec<String>,
}

impl CoordsystemsAssociation {
    /// Build from multiple coordsystem files: `spaces` from the `space` entity in each filename,
    /// `parent_coordinate_systems` from `ParentCoordinateSystem` in each file's contents.
    ///
    /// A file that cannot be loaded, or that names no parent, contributes no parent but still
    /// counts: its filename alone says which space it defines, so it can be another's parent.
    /// The load failure is not hidden either, since that file gets its own `JSON_INVALID`.
    pub async fn from_files(files: &[BidsFile]) -> Self {
        use crate::entities::read_entities;

        let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        let spaces: Vec<String> = files
            .iter()
            .filter_map(|f| {
                let parts = read_entities(&f.name);
                parts.entities.get("space").cloned()
            })
            .collect();

        let mut parent_coordinate_systems = Vec::new();
        for file in files {
            let json = load_json(file).await.unwrap_or_default();
            if let Some(parent) = json.get("ParentCoordinateSystem").and_then(Value::as_str) {
                parent_coordinate_systems.push(parent.to_string());
            }
        }

        Self {
            paths,
            spaces,
            parent_coordinate_systems,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhysioAssociation {
    pub path: String,
    pub sidecar: Option<Value>,
}

impl PhysioAssociation {
    pub async fn from_file(file: &BidsFile, tree: &FileTree) -> Self {
        let sidecar = read_sidecars(file, tree).await.0;
        let sidecar = if sidecar.is_null() {
            None
        } else {
            Some(sidecar)
        };
        Self {
            path: file.path.clone(),
            sidecar,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtlasDescriptionAssociation {
    pub path: String,
}

impl AtlasDescriptionAssociation {
    pub fn from_file(file: &BidsFile) -> Self {
        Self {
            path: file.path.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use serde_json::Value;
    use std::collections::BTreeSet;
    use std::path::Path;

    /// The node the tree walk makes for a coordsystem file in `dir`, holding `body`. With no
    /// `body` the file is not written, which is what a dangling git-annex symlink looks like
    /// from here: listed by the walk, and impossible to read.
    fn coordsystem_file(dir: &Path, name: &str, body: Option<&str>) -> BidsFile {
        let absolute_path = dir.join(name);
        if let Some(body) = body {
            std::fs::write(&absolute_path, body).unwrap();
        }
        BidsFile {
            name: name.to_string(),
            path: format!("/sub-01/emg/{name}"),
            absolute_path,
        }
    }

    /// The loader fills every property the schema declares for `coordsystems`, and no other.
    ///
    /// `test_bids_associations_matches_schema` cannot show this: it deserializes values it
    /// supplies itself, so it holds just as well for a property no loader ever sets. Such a
    /// property fails nothing visibly. Every rule that selects on it is skipped, which is how
    /// `EMG_COORD_SYS_PARENTS` went unreported.
    #[tokio::test]
    async fn the_coordsystems_loader_fills_every_property_the_schema_declares() {
        let schema: Value = serde_json::from_str(bids_schema::SCHEMA_JSON).unwrap();
        let declared: BTreeSet<&str> = schema["meta"]["context"]["properties"]["associations"]
            ["properties"]["coordsystems"]["properties"]
            .as_object()
            .expect("the schema should declare the coordsystems properties")
            .keys()
            .map(String::as_str)
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let file = coordsystem_file(
            dir.path(),
            "sub-01_space-grid1_coordsystem.json",
            Some(r#"{"ParentCoordinateSystem": "forearm"}"#),
        );

        let loaded = CoordsystemsAssociation::from_files(&[file]).await;

        let loaded = serde_json::to_value(loaded).unwrap();
        let filled: BTreeSet<&str> = loaded
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, value)| value.as_array().is_some_and(|items| !items.is_empty()))
            .map(|(property, _)| property.as_str())
            .collect();
        assert_eq!(filled, declared);
    }

    /// A coordsystem file with no parent to give is passed over, and the files after it are
    /// still read. It comes first here for that reason: a loader that gave up on it would lose
    /// the parent that follows.
    #[rstest]
    #[case::names_no_parent(Some(r#"{"EMGCoordinateUnits": "mm"}"#))]
    #[case::parent_is_not_a_string(Some(r#"{"ParentCoordinateSystem": 1}"#))]
    #[case::malformed(Some("{"))]
    #[case::unreadable(None)]
    #[tokio::test]
    async fn a_coordsystem_file_without_a_parent_is_passed_over(#[case] body: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let files = [
            coordsystem_file(dir.path(), "sub-01_space-forearm_coordsystem.json", body),
            coordsystem_file(
                dir.path(),
                "sub-01_space-grid1_coordsystem.json",
                Some(r#"{"ParentCoordinateSystem": "forearm"}"#),
            ),
        ];

        let loaded = CoordsystemsAssociation::from_files(&files).await;

        assert_eq!(loaded.parent_coordinate_systems, ["forearm"]);
    }

    #[test]
    fn test_bids_associations_matches_schema() {
        // Load the shared bundled schema.
        let schema: Value =
            serde_json::from_str(bids_schema::SCHEMA_JSON).expect("Failed to parse schema");

        // Extract associations from schema
        let schema_associations =
            schema["meta"]["context"]["properties"]["associations"]["properties"]
                .as_object()
                .expect("Schema associations should be an object");

        // Create a dummy JSON object with all association keys
        let mut dummy_obj = serde_json::Map::new();
        for (key, _schema_def) in schema_associations.iter() {
            // "coordsystems" expects "paths" and "spaces", others expect "path"
            let mut assoc_val = serde_json::Map::new();
            if key == "coordsystems" {
                assoc_val.insert("paths".to_string(), serde_json::json!(["dummy"]));
                assoc_val.insert("spaces".to_string(), serde_json::json!(["dummy"]));
                assoc_val.insert(
                    "ParentCoordinateSystems".to_string(),
                    serde_json::json!(["dummy"]),
                );
            } else {
                assoc_val.insert("path".to_string(), serde_json::json!("dummy"));
                // Add required fields for specific associations based on schema
                if key == "aslcontext" || key == "bval" || key == "bvec" {
                    assoc_val.insert("n_rows".to_string(), serde_json::json!(0));
                }
                if key == "bval" || key == "bvec" {
                    assoc_val.insert("n_cols".to_string(), serde_json::json!(0));
                }
                if key == "bval" {
                    assoc_val.insert("values".to_string(), serde_json::json!([]));
                }
            }
            dummy_obj.insert(key.clone(), serde_json::Value::Object(assoc_val));
        }

        let dummy_json = serde_json::Value::Object(dummy_obj);

        // This should deserialize successfully and no fields should be None
        let parsed: BidsAssociations = serde_json::from_value(dummy_json.clone())
            .expect("Failed to deserialize BidsAssociations with all fields");

        let serialized = serde_json::to_value(&parsed).unwrap();
        let serialized_obj = serialized.as_object().unwrap();

        for (key, _schema_def) in schema_associations {
            assert!(
                serialized_obj.contains_key(key),
                "BidsAssociations is missing field '{}' from the schema",
                key
            );
        }

        // We can also verify that there are no extra fields
        for key in serialized_obj.keys() {
            assert!(
                schema_associations.contains_key(key),
                "BidsAssociations has extra field '{}' not in the schema",
                key
            );
        }
    }
}
