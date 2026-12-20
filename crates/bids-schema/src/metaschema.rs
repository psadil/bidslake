//! The vendored BIDS metaschemas, one JSON Schema per BIDS release, and which of them speaks
//! for a given schema.
//!
//! A `schema.json` does not name its metaschema: the metaschema has no `$id`, and its top-level
//! `additionalProperties: false` leaves a schema no `$schema` key to point with. So the pairing
//! is made here, by `schema_version`. BIDS versions its schema semantically: a release that
//! removes or moves a section bumps the major (schema 2.0.0 moved `rules.dataset_metadata` into
//! `rules.json`), and below 1.0.0 a minor may do the same. So the metaschema vendored for one
//! version speaks for its whole [`series`] about which sections a schema must have
//! ([`VendoredMetaschema::rules_required`]). It is exact only for its own release: BIDS 1.10.1's
//! schema (1.1.0) fails 1.11.1's metaschema, which requires a `rules.sidecars.derivatives.atlas`
//! group that schema lacks.

/// A BIDS metaschema, vendored from `bids-standard/bids-specification` at a release's tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendoredMetaschema {
    /// The BIDS release it was vendored from, e.g. `"1.11.2"`.
    pub bids_version: &'static str,
    /// The `schema_version` of that release's schema, e.g. `"2.0.0"`.
    pub schema_version: &'static str,
    /// `properties.rules.required`: the `rules` sections a schema in this metaschema's
    /// [`series`] must have.
    pub rules_required: &'static [&'static str],
    /// The metaschema itself (JSON Schema, draft 2020-12).
    pub json: &'static str,
}

/// Every vendored metaschema, one per directory under `third_party/bids-specification/versions/`.
pub const METASCHEMAS: &[VendoredMetaschema] =
    include!(concat!(env!("OUT_DIR"), "/metaschemas.rs"));

/// The series `schema_version` belongs to: its major (`"2.x"`), or for a 0.x version its major and
/// minor (`"0.11.x"`). `None` when it is not `MAJOR.MINOR.PATCH`, optionally followed by a
/// `-pre-release` or `+build` suffix (the BIDS site's `latest` serves `2.1.0-dev`).
pub fn series(schema_version: &str) -> Option<String> {
    let core = schema_version.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let (Some(Some(major)), Some(Some(minor)), Some(Some(_patch)), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    Some(if major == 0 {
        format!("0.{minor}.x")
    } else {
        format!("{major}.x")
    })
}

/// The vendored metaschema that speaks for schemas of `schema_version`: the one in the same
/// [`series`]. `None` when there is none (BIDS 1.9.0 and earlier publish no metaschema, and a new
/// major has none until one is vendored), or when `schema_version` is not a version.
pub fn metaschema_for(schema_version: &str) -> Option<&'static VendoredMetaschema> {
    let wanted = series(schema_version)?;
    METASCHEMAS
        .iter()
        .find(|metaschema| series(metaschema.schema_version).as_ref() == Some(&wanted))
}

/// The series the vendored metaschemas speak for, e.g. `["0.11.x", "1.x", "2.x"]`: the schema
/// versions [`metaschema_for`] can pair.
pub fn supported_series() -> Vec<String> {
    METASCHEMAS
        .iter()
        .filter_map(|metaschema| series(metaschema.schema_version))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::HashSet;

    #[rstest::rstest]
    #[case::bids_1_10_0("0.11.3", "1.10.0")]
    #[case::bids_1_10_1("1.1.0", "1.11.1")]
    #[case::bids_1_11_0("1.2.0", "1.11.1")]
    #[case::bids_1_11_1("1.2.1", "1.11.1")]
    #[case::bids_1_11_2("2.0.0", "1.11.2")]
    #[case::latest("2.1.0-dev", "1.11.2")]
    fn a_schema_version_is_paired_with_the_metaschema_of_its_series(
        #[case] schema_version: &str,
        #[case] release: &str,
    ) {
        assert_eq!(
            metaschema_for(schema_version).map(|metaschema| metaschema.bids_version),
            Some(release)
        );
    }

    #[rstest::rstest]
    #[case::bids_1_8_0("0.6.0")]
    #[case::bids_1_9_0("0.7.3-dev")]
    #[case::another_0_minor("0.12.0")]
    #[case::next_major("3.0.0")]
    #[case::two_components("2.0")]
    #[case::not_a_version("unknown")]
    #[case::empty("")]
    fn a_schema_version_outside_every_vendored_series_has_no_metaschema(
        #[case] schema_version: &str,
    ) {
        assert_eq!(metaschema_for(schema_version), None);
    }

    /// `metaschema_for` answers with the first match, so a second vendored metaschema in one
    /// series would never be reached, and one whose `SCHEMA_VERSION` is not a version would
    /// never be reached at all.
    #[test]
    fn each_vendored_metaschema_speaks_for_a_series_of_its_own() {
        let series = supported_series();
        assert_eq!(
            series.len(),
            METASCHEMAS.len(),
            "a vendored SCHEMA_VERSION is not MAJOR.MINOR.PATCH: {METASCHEMAS:#?}"
        );
        assert_eq!(
            series.iter().collect::<HashSet<_>>().len(),
            series.len(),
            "two vendored metaschemas share a series: {series:?}"
        );
    }

    #[test]
    fn every_vendored_metaschema_compiles_as_a_json_schema() {
        for metaschema in METASCHEMAS {
            let json: Value = serde_json::from_str(metaschema.json).unwrap();
            jsonschema::validator_for(&json)
                .unwrap_or_else(|e| panic!("BIDS {} metaschema: {e}", metaschema.bids_version));
        }
    }

    /// The bundled schema is paired with its own release's metaschema, not merely one in its
    /// series, and satisfies it outright.
    #[test]
    fn the_bundled_schema_satisfies_its_own_releases_metaschema() {
        let schema: Value = serde_json::from_str(crate::SCHEMA_JSON).unwrap();
        let version = schema["schema_version"].as_str().unwrap();
        let metaschema = metaschema_for(version).expect("a vendored metaschema covers it");
        assert_eq!(metaschema.schema_version, version);
        assert_eq!(metaschema.json, crate::METASCHEMA_JSON);

        let validator =
            jsonschema::validator_for(&serde_json::from_str(metaschema.json).unwrap()).unwrap();
        let violations: Vec<String> = validator
            .iter_errors(&schema)
            .map(|e| format!("at `{}`: {e}", e.instance_path()))
            .collect();
        assert!(violations.is_empty(), "{violations:#?}");
    }
}
