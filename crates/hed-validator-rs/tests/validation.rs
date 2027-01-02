//! Conformance tests against the vendored `hed-standard/hed-tests` suite.
//!
//! Drives the same string, sidecar and tabular validators the CLI does, over the upstream
//! test corpus, so a divergence from `hed-python` shows up as a failing case rather than as
//! a difference nobody measured. The corpus is a submodule at `tests/hed-tests`.
//!
//! Most of its cases use HED 8.4.0, so a table of strings holds the other versions to the same
//! rules.

use hed_validator_rs::data::{Sidecar, TabularInput};
use hed_validator_rs::errors::HedError;
use hed_validator_rs::parser::parse_hed_string;
use hed_validator_rs::schema::{Schema, SchemaCollection, load_schema_version};
use hed_validator_rs::validator::{
    DefinitionMap, DefinitionSite, PlaceholderMode, ValidationContext, Validator,
    gather_definitions, sidecar_validator, tabular_validator,
};
use rstest::rstest;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

#[derive(Deserialize, Debug)]
struct ValidationTest {
    error_code: String,
    alt_codes: Option<Vec<String>>,
    warning: Option<bool>,
    schema: Option<Value>,
    definitions: Option<Vec<String>>,
    tests: TestGroups,
}

#[derive(Deserialize, Debug, Default)]
struct TestGroups {
    string_tests: Option<StringTests>,
    sidecar_tests: Option<StringTests>,
    event_tests: Option<EventTests>,
    combo_tests: Option<ComboTests>,
}

#[derive(Deserialize, Debug)]
struct StringTests {
    fails: Vec<Value>,
    passes: Vec<Value>,
}

#[derive(Deserialize, Debug)]
struct EventTests {
    fails: Vec<Vec<Vec<Value>>>,
    passes: Vec<Vec<Vec<Value>>>,
}

#[derive(Deserialize, Debug)]
struct ComboCase {
    sidecar: Value,
    events: Vec<Vec<Value>>,
}

#[derive(Deserialize, Debug)]
struct ComboTests {
    fails: Vec<ComboCase>,
    passes: Vec<ComboCase>,
}

/// Parses a test entry's `schema` field (a version string or a merge-group array) into a
/// loader spec list. `None` means "use the default embedded 8.4.0".
fn parse_schema_field(schema: &Option<Value>) -> Option<Vec<String>> {
    match schema {
        None => None,
        Some(Value::String(s)) if s.is_empty() || s == "8.4.0" => None,
        Some(Value::String(s)) => Some(vec![s.clone()]),
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
        ),
        Some(other) => panic!("unexpected schema field shape: {other:?}"),
    }
}

/// Fixture cases the vendored `hed-tests` corpus declares today, across 25 files. The whole
/// corpus runs inside a single `#[test]`, so this count is the only thing standing between a
/// silently shrinking submodule and a suite that still reports one green test. Raise it when
/// the corpus grows; a drop should be deliberate enough to edit.
const EXPECTED_CASES: usize = 715;

fn severity_for(warning: bool) -> &'static str {
    if warning { "WARNING" } else { "ERROR" }
}

fn matches_expected(errors: &[HedError], accepted: &[&str], expected_severity: &str) -> bool {
    errors
        .iter()
        .any(|e| e.issue_type == expected_severity && accepted.contains(&e.issue_code.as_str()))
}

fn has_error_severity(errors: &[HedError]) -> bool {
    errors.iter().any(|e| e.issue_type == "ERROR")
}

fn gather_and_validate(
    schemas: &SchemaCollection,
    text: &str,
    site: DefinitionSite,
    placeholder_mode: PlaceholderMode,
    base_defs: &DefinitionMap,
) -> Vec<HedError> {
    let mut errors = Vec::new();
    let hed_string = match parse_hed_string(text) {
        Ok(s) => s,
        Err(e) => {
            errors.push(e);
            return errors;
        }
    };

    let mut defs = base_defs.clone();
    gather_definitions(schemas, &hed_string.nodes, site, &mut defs, &mut errors);

    let ctx = ValidationContext::new(placeholder_mode, site, &defs);
    let validator = Validator::new(schemas);
    errors.extend(validator.validate(&hed_string, &ctx));
    errors
}

fn run_string_case(
    schemas: &SchemaCollection,
    text: &str,
    site: DefinitionSite,
    placeholder_mode: PlaceholderMode,
    base_defs: &DefinitionMap,
) -> Vec<HedError> {
    gather_and_validate(schemas, text, site, placeholder_mode, base_defs)
}

/// Runs every sidecar-shape/brace/placeholder/definition/tag check on `sidecar_json`,
/// returning both the accumulated errors and the resulting `DefinitionMap` (defs declared
/// anywhere in the sidecar, plus `base_defs`) — `combo_tests` needs that map to also validate
/// `Def`/`Def-expand` usage in the accompanying event rows.
fn validate_sidecar_and_gather(
    schemas: &SchemaCollection,
    sidecar_json: &Value,
    base_defs: &DefinitionMap,
) -> (Vec<HedError>, DefinitionMap) {
    let mut errors = Vec::new();

    errors.extend(sidecar_validator::validate_sidecar_shape(sidecar_json));
    sidecar_validator::validate_braces(sidecar_json, &mut errors);

    let Ok(sidecar) = Sidecar::parse(sidecar_json) else {
        return (errors, base_defs.clone());
    };

    sidecar_validator::validate_placeholder_counts(&sidecar.columns, &mut errors);

    // Definitions are gathered across the whole sidecar (every column, every entry) into one
    // shared map before any Def/Def-expand usage is checked, matching hed-python's
    // whole-sidecar DefinitionDict.
    let mut defs = base_defs.clone();
    let mut strings_by_mode: Vec<(String, PlaceholderMode)> = Vec::new();
    // A column referenced via `{col}` elsewhere in the sidecar is purely a splice source —
    // its template is only ever meant to be substituted into place (where the surrounding
    // context supplies whatever structure it needs, e.g. an enclosing group a temporal tag
    // requires), so it isn't independently validated standalone here.
    let referenced = tabular_validator::statically_referenced_columns(&sidecar.columns);
    for (col_name, def) in &sidecar.columns {
        if referenced.contains(col_name) {
            continue;
        }
        match def {
            hed_validator_rs::data::HedColumnDef::Value(s) => {
                strings_by_mode.push((s.clone(), PlaceholderMode::ValueColumn));
            }
            hed_validator_rs::data::HedColumnDef::Categorical(map) => {
                for s in map.values() {
                    strings_by_mode.push((s.clone(), PlaceholderMode::ForbiddenStrict));
                }
            }
        }
    }

    for (text, _) in &strings_by_mode {
        if let Ok(parsed) = parse_hed_string(text) {
            gather_definitions(
                schemas,
                &parsed.nodes,
                DefinitionSite::SidecarColumn,
                &mut defs,
                &mut errors,
            );
        }
    }

    for (text, mode) in &strings_by_mode {
        match parse_hed_string(text) {
            Ok(parsed) => {
                let ctx = ValidationContext::new(*mode, DefinitionSite::SidecarColumn, &defs);
                let validator = Validator::new(schemas);
                errors.extend(validator.validate(&parsed, &ctx));
            }
            Err(e) => errors.push(e),
        }
    }

    (errors, defs)
}

fn run_sidecar_case(
    schemas: &SchemaCollection,
    sidecar_json: &Value,
    base_defs: &DefinitionMap,
) -> Vec<HedError> {
    validate_sidecar_and_gather(schemas, sidecar_json, base_defs).0
}

/// Runs a bare event table (no sidecar — `onset`/`duration` are the only recognized columns,
/// both pure numeric timing metadata) through tabular + cross-row temporal validation.
fn run_event_case(
    schemas: &SchemaCollection,
    rows: &[Vec<Value>],
    base_defs: &DefinitionMap,
) -> Vec<HedError> {
    // Not `else { return Vec::new() }`: "no errors" is indistinguishable from a clean run, so
    // an unparseable fixture made every `passes` case built on it succeed automatically.
    let tabular = TabularInput::parse(rows)
        .unwrap_or_else(|e| panic!("fixture event table should parse, got {e:?}: {rows:?}"));
    let columns = std::collections::HashMap::new();
    tabular_validator::validate_tabular(schemas, &tabular, &columns, base_defs)
}

/// Runs a sidecar + event table pair through sidecar validation, then tabular + cross-row
/// temporal validation using the definitions declared in that sidecar.
fn run_combo_case(
    schemas: &SchemaCollection,
    case: &ComboCase,
    base_defs: &DefinitionMap,
) -> Vec<HedError> {
    let (mut errors, defs) = validate_sidecar_and_gather(schemas, &case.sidecar, base_defs);

    let columns = Sidecar::parse(&case.sidecar)
        .map(|s| s.columns)
        .unwrap_or_default();
    // As in `run_event_case`: returning only the sidecar's errors would silently skip the
    // tabular half of a combo case rather than report that its fixture is malformed.
    let tabular = TabularInput::parse(&case.events).unwrap_or_else(|e| {
        panic!(
            "fixture event table should parse, got {e:?}: {:?}",
            case.events
        )
    });
    errors.extend(tabular_validator::validate_tabular(
        schemas, &tabular, &columns, &defs,
    ));
    errors
}

/// Returns the number of fixture cases the file declares, which the suite asserts a floor on.
/// The whole corpus runs inside one `#[test]`, so nothing else would notice the conformance
/// data shrinking — a fixture file that stopped parsing into cases would simply run fewer.
fn run_validation_test_file(default_schemas: &SchemaCollection, path: &std::path::Path) -> usize {
    let json_data =
        fs::read_to_string(path).unwrap_or_else(|e| panic!("failed to read {:?}: {}", path, e));
    let tests: Vec<ValidationTest> = serde_json::from_str(&json_data)
        .unwrap_or_else(|e| panic!("failed to parse {:?}: {}", path, e));

    let cases = tests
        .iter()
        .map(|t| {
            let g = &t.tests;
            g.string_tests
                .as_ref()
                .map_or(0, |s| s.fails.len() + s.passes.len())
                + g.sidecar_tests
                    .as_ref()
                    .map_or(0, |s| s.fails.len() + s.passes.len())
                + g.event_tests
                    .as_ref()
                    .map_or(0, |e| e.fails.len() + e.passes.len())
                + g.combo_tests
                    .as_ref()
                    .map_or(0, |c| c.fails.len() + c.passes.len())
        })
        .sum();

    for test in tests {
        let is_warning = test.warning.unwrap_or(false);
        let expected_severity = severity_for(is_warning);
        let mut accepted: Vec<&str> = vec![test.error_code.as_str()];
        if let Some(alts) = &test.alt_codes {
            accepted.extend(alts.iter().map(String::as_str));
        }

        // Load the entry's schema (merge groups included). Mirroring hed-python's spec
        // harness: a load failure counts as this entry's expected "fails" outcome — the
        // failure codes must intersect the accepted set, and the entry's sections are
        // then skipped entirely.
        let loaded;
        let schemas: &SchemaCollection = match parse_schema_field(&test.schema) {
            None => default_schemas,
            Some(spec) => {
                match load_schema_version(&spec, Some(std::path::Path::new("tests/hed-schemas"))) {
                    Ok(collection) => {
                        loaded = collection;
                        &loaded
                    }
                    Err(e) => {
                        assert!(
                            e.issues
                                .iter()
                                .any(|i| accepted.contains(&i.issue_code.as_str())),
                            "[{}] schema {:?} failed to load with unexpected codes: {}",
                            test.error_code,
                            spec,
                            e
                        );
                        continue;
                    }
                }
            }
        };

        let mut base_defs = DefinitionMap::new();
        for def_str in test.definitions.iter().flatten() {
            let parsed = parse_hed_string(def_str).unwrap_or_else(|e| {
                panic!("fixture definition failed to parse: {} ({:?})", def_str, e)
            });
            let mut gather_errors = Vec::new();
            gather_definitions(
                schemas,
                &parsed.nodes,
                DefinitionSite::SidecarColumn,
                &mut base_defs,
                &mut gather_errors,
            );
            assert!(
                gather_errors.is_empty(),
                "fixture definition '{}' in {:?} should be well-formed, got {:?}",
                def_str,
                path,
                gather_errors
            );
        }

        if let Some(st) = &test.tests.string_tests {
            for fail_case in &st.fails {
                let s = fail_case.as_str().unwrap_or_else(|| {
                    panic!("string-test fixture case should be a string, got {fail_case:?}")
                });
                let errors = run_string_case(
                    schemas,
                    s,
                    DefinitionSite::PlainString,
                    PlaceholderMode::Forbidden,
                    &base_defs,
                );
                assert!(
                    matches_expected(&errors, &accepted, expected_severity),
                    "[{}] expected {} for fail case '{}', got {:?}",
                    test.error_code,
                    expected_severity,
                    s,
                    errors
                );
            }
            for pass_case in &st.passes {
                let s = pass_case.as_str().unwrap_or_else(|| {
                    panic!("string-test fixture case should be a string, got {pass_case:?}")
                });
                let errors = run_string_case(
                    schemas,
                    s,
                    DefinitionSite::PlainString,
                    PlaceholderMode::Forbidden,
                    &base_defs,
                );
                assert!(
                    !has_error_severity(&errors),
                    "[{}] expected no error for pass case '{}', got {:?}",
                    test.error_code,
                    s,
                    errors
                );
            }
        }

        if let Some(st) = &test.tests.sidecar_tests {
            for fail_case in &st.fails {
                let errors = run_sidecar_case(schemas, fail_case, &base_defs);
                assert!(
                    matches_expected(&errors, &accepted, expected_severity),
                    "[{}] expected {} for sidecar fail case {}, got {:?}",
                    test.error_code,
                    expected_severity,
                    fail_case,
                    errors
                );
            }
            for pass_case in &st.passes {
                let errors = run_sidecar_case(schemas, pass_case, &base_defs);
                assert!(
                    !has_error_severity(&errors),
                    "[{}] expected no error for sidecar pass case {}, got {:?}",
                    test.error_code,
                    pass_case,
                    errors
                );
            }
        }

        if let Some(et) = &test.tests.event_tests {
            for fail_case in &et.fails {
                let errors = run_event_case(schemas, fail_case, &base_defs);
                assert!(
                    matches_expected(&errors, &accepted, expected_severity),
                    "[{}] expected {} for event fail case {:?}, got {:?}",
                    test.error_code,
                    expected_severity,
                    fail_case,
                    errors
                );
            }
            for pass_case in &et.passes {
                let errors = run_event_case(schemas, pass_case, &base_defs);
                assert!(
                    !has_error_severity(&errors),
                    "[{}] expected no error for event pass case {:?}, got {:?}",
                    test.error_code,
                    pass_case,
                    errors
                );
            }
        }

        if let Some(ct) = &test.tests.combo_tests {
            for fail_case in &ct.fails {
                let errors = run_combo_case(schemas, fail_case, &base_defs);
                assert!(
                    matches_expected(&errors, &accepted, expected_severity),
                    "[{}] expected {} for combo fail case {:?}, got {:?}",
                    test.error_code,
                    expected_severity,
                    fail_case,
                    errors
                );
            }
            for pass_case in &ct.passes {
                let errors = run_combo_case(schemas, pass_case, &base_defs);
                assert!(
                    !has_error_severity(&errors),
                    "[{}] expected no error for combo pass case {:?}, got {:?}",
                    test.error_code,
                    pass_case,
                    errors
                );
            }
        }
    }

    cases
}

#[test]
fn test_basic_validation() {
    let schemas =
        SchemaCollection::single(Schema::load_standard("8.4.0").expect("Failed to load schema"));
    let defs = DefinitionMap::new();

    let errors = run_string_case(
        &schemas,
        "Event, Action/Think",
        DefinitionSite::PlainString,
        PlaceholderMode::Forbidden,
        &defs,
    );
    assert!(
        !has_error_severity(&errors),
        "Expected no errors, got {:?}",
        errors
    );

    let errors = run_string_case(
        &schemas,
        "Event, InvalidTag123",
        DefinitionSite::PlainString,
        PlaceholderMode::Forbidden,
        &defs,
    );
    assert!(errors.iter().any(|e| e.issue_code == "TAG_INVALID"));
}

/// Every released schema that has the standard tags, by its version. `score_1.0.0` has none of them.
static RELEASED: LazyLock<BTreeMap<String, SchemaCollection>> = LazyLock::new(|| {
    let schema_dir = Path::new("tests/hed-schemas");
    let mut released = BTreeMap::new();
    for path in glob::glob("tests/hed-schemas/**/hedwiki/HED*.mediawiki").expect("a valid glob") {
        let path = path.expect("a readable folder");
        let name = path.file_stem().expect("a file name").to_string_lossy();
        let version = name.trim_start_matches(['H', 'E', 'D', '_']).to_string();
        let schemas = load_schema_version(std::slice::from_ref(&version), Some(schema_dir))
            .unwrap_or_else(|e| panic!("{version} should load: {e}"));
        let schema = schemas.schema_for("").expect("no prefix");
        if schema.has_tag_named("Weight") {
            released.insert(version, schemas);
        }
    }
    assert!(
        !released.is_empty(),
        "expected to find hedwiki/HED*.mediawiki files"
    );
    released
});

/// The codes of the issues with `text`, for which `Made` is defined as a date.
fn codes(schemas: &SchemaCollection, text: &str) -> Vec<String> {
    let definition = parse_hed_string("(Definition/Made/#, (Creation-date/#))").unwrap();
    let mut definitions = DefinitionMap::new();
    gather_definitions(
        schemas,
        &definition.nodes,
        DefinitionSite::SidecarColumn,
        &mut definitions,
        &mut Vec::new(),
    );
    let errors = run_string_case(
        schemas,
        text,
        DefinitionSite::PlainString,
        PlaceholderMode::Forbidden,
        &definitions,
    );
    errors.into_iter().map(|e| e.issue_code).collect()
}

#[rstest]
#[case::extension_below_a_tag_that_allows_it("Car/Sedan", &["TAG_EXTENDED"])]
#[case::extension_of_the_tag_that_allows_it("Item/Gizmo", &["TAG_EXTENDED"])]
#[case::extension_of_a_full_path("Item/Object/Man-made-object/Vehicle/Car/Sedan", &["TAG_EXTENDED"])]
#[case::extension_where_no_tag_allows_it("Human-agent/Gnome", &["TAG_INVALID"])]
#[case::extension_by_a_known_tag("Car/Train", &["TAG_EXTENSION_INVALID"])]
#[case::extension_by_a_placeholder("Car/#", &["PLACEHOLDER_INVALID"])]
#[case::value_below_a_tag_that_allows_extensions("Label/Sedan", &[])]
#[case::milli_as_a_symbol("Weight/3 mg", &[])]
#[case::mega_as_a_symbol("Weight/3 Mg", &[])]
#[case::milli_as_a_word("Weight/3 milligram", &[])]
#[case::mega_as_a_word("Weight/3 megagram", &[])]
#[case::word_before_a_symbol("Weight/3 millig", &["UNITS_INVALID"])]
#[case::symbol_before_a_word("Weight/3 mgram", &["UNITS_INVALID"])]
#[case::prefix_symbol_in_another_case("Weight/3 Kg", &["UNITS_INVALID"])]
#[case::unit_symbol_in_another_case("Weight/3 kG", &["UNITS_INVALID"])]
#[case::words_in_another_case("Weight/3 MilliGram", &[])]
#[case::plural_of_a_word("Weight/3 milligrams", &[])]
#[case::plural_of_a_symbol("Weight/3 mgs", &["UNITS_INVALID"])]
#[case::prefix_of_a_unit_outside_si("Weight/3 kilopound", &["UNITS_INVALID"])]
#[case::unit_of_another_class("Weight/3 ms", &["UNITS_INVALID"])]
#[case::letter_with_a_longer_lowercase("Weight/3 millİgram", &["UNITS_INVALID"])]
#[case::placeholder_before_a_unit("Weight/# mg", &["PLACEHOLDER_INVALID"])]
#[case::character_outside_a_name("Label/Sedan!", &["CHARACTER_INVALID"])]
#[case::date("Creation-date/2023-02-28T10:00:00", &[])]
#[case::date_that_does_not_exist("Creation-date/2023-02-31T10:00:00", &["VALUE_INVALID"])]
#[case::date_in_a_def_that_does_not_exist("Def/Made/2023-02-31T10:00:00", &["VALUE_INVALID"])]
#[case::error_shortly_before_a_long_letter("Red), Label/Öl", &["PARENTHESES_MISMATCH"])]
fn every_version_gives_the_same_codes(#[case] text: &str, #[case] expected: &[&str]) {
    let different: Vec<_> = RELEASED
        .iter()
        .map(|(version, schemas)| (version, codes(schemas, text)))
        .filter(|(_, codes)| codes != expected)
        .collect();

    assert!(
        different.is_empty(),
        "expected {expected:?}, got {different:?}"
    );
}

/// Where the versions do differ, their schemas do: a later one has an attribute or a unit more.
#[rstest]
#[case::extension_of_relation("Relation/Gnome", &["TAG_INVALID"], "8.1.0", &["TAG_EXTENDED"])]
#[case::meter("Distance/3 meters", &["UNITS_INVALID"], "8.2.0", &[])]
#[case::year("Time-value/3 years", &["UNITS_INVALID"], "8.3.0", &[])]
fn a_later_version_allows_what_its_schema_adds(
    #[case] text: &str,
    #[case] before: &[&str],
    #[case] since: &str,
    #[case] after: &[&str],
) {
    let standard = RELEASED
        .iter()
        .filter(|(version, _)| !version.contains('_'));
    let different: Vec<_> = standard
        .map(|(version, schemas)| {
            let expected = if version.as_str() < since {
                before
            } else {
                after
            };
            (version, codes(schemas, text), expected)
        })
        .filter(|(_, codes, expected)| codes != expected)
        .collect();

    assert!(different.is_empty(), "got, and expected: {different:?}");
}

/// The tags above a library's tag can be its own, or the standard schema's.
#[rstest]
#[case::below_a_standard_tag_that_allows_it("Flute-subsound1/Gnome", "TAG_EXTENDED")]
#[case::below_a_library_tag_that_allows_it("SubnodeD1/Gnome", "TAG_EXTENDED")]
#[case::where_no_tag_allows_it("SubnodeB1/Gnome", "TAG_INVALID")]
fn a_library_tag_is_extended_by_the_same_rule(#[case] text: &str, #[case] expected: &str) {
    let codes = codes(&RELEASED["testlib_2.0.0"], text);

    assert_eq!(codes, [expected]);
}

#[test]
fn test_hed_tests_suite() {
    let schemas =
        SchemaCollection::single(Schema::load_standard("8.4.0").expect("Failed to load schema"));
    let mut paths: Vec<_> =
        glob::glob("tests/hed-tests/json_test_data/validation_test_data/*.json")
            .expect("glob pattern must be valid")
            .filter_map(|e| e.ok())
            .collect();
    paths.sort();

    assert!(
        !paths.is_empty(),
        "expected to find validation_test_data/*.json files"
    );

    let mut cases = 0;
    for path in paths {
        cases += run_validation_test_file(&schemas, &path);
    }

    // A floor, not an equality: new conformance fixtures should not need this edited, but the
    // corpus quietly shrinking -- or a file that stops deserializing into cases -- must fail.
    assert!(
        cases >= EXPECTED_CASES,
        "ran {cases} fixture cases, expected at least {EXPECTED_CASES}; \
         has the hed-tests submodule changed?"
    );
}
