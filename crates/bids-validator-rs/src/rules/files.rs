use serde::Deserialize;
use std::collections::HashMap;

use crate::context::{BidsContext, DatasetContext};
use crate::expression::{EvalContext, do_selectors_select};
use crate::issues::{BidsIssue, DatasetIssues, Severity};
use crate::schema::BidsSchema;
use bids_schema::associations::can_be_inherited;
use bids_schema::term_map::{TermMap, any_recognizes_under};

#[derive(Debug, Default, Deserialize, Clone)]
pub struct FilesRules {
    pub common: CommonFileRules,
    pub deriv: HashMap<String, HashMap<String, SuffixRule>>,
    pub raw: HashMap<String, HashMap<String, SuffixRule>>,
}

#[derive(Debug, Default, Deserialize, Clone)]
pub struct CommonFileRules {
    pub core: HashMap<String, PathOrStemRule>,
    #[serde(rename = "tables")]
    pub table: HashMap<String, StemOrSuffixRule>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum PathOrStemRule {
    Path(PathRule),
    Stem(StemRule),
}

#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum StemOrSuffixRule {
    Stem(StemRule),
    Suffix(SuffixRule),
}

#[derive(Debug, Deserialize, Clone)]
pub struct PathRule {
    pub selectors: Option<Vec<String>>,
    pub level: Option<String>,
    pub path: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct StemRule {
    pub selectors: Option<Vec<String>>,
    pub level: Option<String>,
    pub datatypes: Option<Vec<String>>,
    pub stem: String,
    pub extensions: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SuffixRule {
    pub selectors: Option<Vec<String>>,
    pub level: Option<String>,
    pub datatypes: Option<Vec<String>>,
    pub suffixes: Vec<String>,
    pub extensions: Vec<String>,
    pub entities: Option<HashMap<String, EntityRequirement>>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum EntityRequirement {
    String(String),
    Object {
        level: String,
        #[serde(rename = "enum")]
        enum_values: Option<Vec<String>>,
    },
}

impl EntityRequirement {
    pub fn requirement_level(&self) -> String {
        match self {
            Self::String(s) => s.clone(),
            Self::Object { level, .. } => level.clone(),
        }
    }
}

pub fn check_file_rules(
    context: &mut BidsContext,
    ctx_value: &EvalContext,
    dataset_ctx: &DatasetContext,
    schema: &BidsSchema,
    term_maps: &[TermMap],
    issues: &mut DatasetIssues,
) {
    let mut matches = Vec::new();

    // Check common rules
    check_rule_group(
        &schema.file_rules.common.core,
        "rules.files.common.core",
        context,
        ctx_value,
        &mut matches,
    );
    check_rule_group(
        &schema.file_rules.common.table,
        "rules.files.common.tables",
        context,
        ctx_value,
        &mut matches,
    );

    // Check deriv rules for derivative datasets
    if dataset_ctx.dataset_type == "derivative" || context.path.starts_with("/derivatives/") {
        for (group_name, group) in &schema.file_rules.deriv {
            check_rule_group(
                group,
                &format!("rules.files.deriv.{}", group_name),
                context,
                ctx_value,
                &mut matches,
            );
        }
    }

    // Check raw rules
    if dataset_ctx.dataset_type == "raw" {
        for (group_name, group) in &schema.file_rules.raw {
            check_rule_group(
                group,
                &format!("rules.files.raw.{}", group_name),
                context,
                ctx_value,
                &mut matches,
            );
        }
    }

    // Hash maps hold the rules, so they come in another order on every run. Where a file breaks
    // several of them equally, the first is the one it is reported for.
    matches.sort();

    // Narrowing, mirroring the reference validator's `hasMatch`. Identification is deliberately
    // loose — a suffix rule is claimed by its suffix alone — so several rules routinely co-apply
    // and something has to reduce them before their requirements are read as this file's. Two
    // passes, in this order: the datatype the file sits under, then its entities and extension.
    //
    // Each pass is *discarded if it would eliminate everything*, which is the part that matters
    // and the part a scoring scheme gets wrong. The compiled schema renders an unspecialized
    // parent rule with `datatypes: []` — matching nothing — beside the specializations carrying
    // the real lists: `electrodes` has six rules, two empty parents plus `[eeg, ieeg]`, `[meg]`
    // and `[emg]`. The guard is what keeps a file whose datatype matches no rule at all from
    // losing every candidate and being judged against nothing.
    if matches.len() > 1 {
        let by_datatype: Vec<String> = matches
            .iter()
            .filter(|rule_path| {
                schema
                    .resolve_path(rule_path)
                    .get("datatypes")
                    .and_then(|d| d.as_array())
                    .is_some_and(|permitted| {
                        context.datatype.as_deref().is_some_and(|datatype| {
                            permitted.iter().any(|d| d.as_str() == Some(datatype))
                        })
                    })
            })
            .cloned()
            .collect();
        if !by_datatype.is_empty() {
            matches = by_datatype;
        }
    }
    if matches.len() > 1 {
        let by_entities_extension: Vec<String> = matches
            .iter()
            .filter(|rule_path| entities_extension_in_rule(schema, context, rule_path))
            .cloned()
            .collect();
        if !by_entities_extension.is_empty() {
            matches = by_entities_extension;
        }
    }

    context.filename_rules = matches.clone();

    if matches.is_empty() {
        // Not matched by any BIDS rule. If a configured layout-adapter term map recognizes
        // it (a standardized non-BIDS layout, e.g. FreeSurfer `recon-all`), it is expected,
        // not an error — the same projection bidslake uses to ingest it. Any other such file is
        // reported by `errors::system::NotIncluded`, which has no term maps to look it up in.
        context.term_map_recognized = any_recognizes_under(term_maps, &context.path);
        return;
    }

    let key_to_name = &schema.entity_key_to_name;
    // Narrowing usually leaves one rule, and where it leaves several the quietest is reported.
    //
    // The reference validator instead checks *every* survivor and reports all of them, on the
    // stated principle that a wrongly-named file should get as much feedback as possible. That is
    // right for a wrong name and wrong for a right one: `sub-01_acq-crosstalk_meg.fif` is claimed
    // by both `raw.meg.meg` and `raw.meg.crosstalk`, neither of which entities-and-extensions can
    // separate, and the first requires a `task` a crosstalk file does not have. Reporting both
    // fails `ds000248` — a canonical, correct dataset. This crate's integration tests hold every
    // vendored example to zero errors, which is a stronger claim than upstream makes, and it is
    // worth more than matching upstream's noise.
    //
    // So: upstream's narrowing, then a last pick among what it could not separate.
    let mut best_rule_issues = Vec::new();
    let mut best_error_count = usize::MAX;

    for rule_path in matches {
        let rule_val = schema.resolve_path(&rule_path);
        let mut temp_issues = Vec::new();
        let rule_name = rule_path
            .split('.')
            .next_back()
            .unwrap_or(&rule_path)
            .to_string();

        if let Some(entities) = rule_val.get("entities").and_then(|e| e.as_object()) {
            for (entity_key, requirement) in entities {
                let req_str = if let Some(s) = requirement.as_str() {
                    s.to_string()
                } else if let Some(obj) = requirement.as_object() {
                    obj.get("level")
                        .and_then(|l| l.as_str())
                        .unwrap_or("optional")
                        .to_string()
                } else {
                    "optional".to_string()
                };

                if req_str == "required" {
                    let entity_name = key_to_name
                        .get(entity_key)
                        .map(|s| s.as_str())
                        .unwrap_or(entity_key);
                    if has_label(entity_name, context)
                        || may_leave_out(entity_name, context, schema)
                    {
                        continue;
                    }

                    temp_issues.push(BidsIssue {
                        code: rule_name.clone(),
                        sub_code: Some(entity_key.clone()),
                        message: format!(
                            "Required entity '{}' ({}) is missing",
                            entity_name, entity_key
                        ),
                        severity: Severity::Error,
                        location: context.path.clone(),
                        rule: Some(rule_path.clone()),
                        sub_message: None,
                    });
                }
            }

            let unlisted = unlisted_entities(&rule_path, entities, context, schema);
            // A rule can match by the suffix alone, so it also matches files of other layouts.
            if !unlisted.is_empty() && !any_recognizes_under(term_maps, &context.path) {
                // One issue each, so that the pick below prefers the rule that lists more of them.
                for (entity_key, entity_name) in unlisted {
                    temp_issues.push(BidsIssue {
                        code: "ENTITY_NOT_IN_RULE".to_string(),
                        sub_code: Some(entity_key.to_string()),
                        message: "The filename has an entity that BIDS does not list for files \
                                  with this suffix."
                            .to_string(),
                        severity: Severity::Error,
                        location: context.path.clone(),
                        rule: Some(rule_path.clone()),
                        sub_message: Some(format!("'{entity_name}' is not in {rule_path}")),
                    });
                }
            }
        }

        // Mirrors the TS validator's `extensionMismatch`, which runs per matched rule in its
        // `ruleChecks` array. Identification is by suffix alone (see `SuffixRule::match_context`),
        // so this is the downstream check that narrows it — and without it the pick below is not
        // a pick at all. Rules that share a suffix list differ *only* by extension: BEP-011 gives
        // `thickness`/`curv`/`sulc` a `.shape.gii` rule requiring `hemi` and a `.dscalar.nii` rule
        // that does not, so with every candidate scoring zero a GIFTI file would be judged against
        // whichever the walk reached first, and the requirement would never bite.
        //
        // Two schema spellings this has to honour, and upstream's plain `includes` honours
        // neither. `.*` is `objects.extensions.Any` — "Any extension is allowed" — so it matches
        // anything; the two MEG headshape rules (`['.*', '.pos']`) are where that shows. And a
        // *pseudo-file* extension is written with a trailing slash because it names a directory
        // (`.ds/`, `.mefd/`, `.ome.zarr/`), while the parsed extension of the matching path has
        // none — so `.ome.zarr/` must accept `.ome.zarr`, or every CTF, MEF3 and OME-Zarr
        // recording in the corpus reads as a mismatched extension.
        if let Some(datatypes) = rule_val.get("datatypes").and_then(|d| d.as_array()) {
            let permitted: Vec<&str> = datatypes.iter().filter_map(|d| d.as_str()).collect();
            if let Some(datatype) = context.datatype.as_deref()
                && !permitted.contains(&datatype)
            {
                temp_issues.push(BidsIssue {
                    code: "DATATYPE_MISMATCH".to_string(),
                    sub_code: None,
                    message: format!(
                        "Datatype {datatype:?} is not allowed by this rule; it permits {}",
                        if permitted.is_empty() {
                            "none".to_string()
                        } else {
                            permitted.join(", ")
                        }
                    ),
                    severity: Severity::Error,
                    location: context.path.clone(),
                    rule: Some(rule_path.clone()),
                    sub_message: None,
                });
            }
        }

        if let Some(extensions) = rule_val.get("extensions").and_then(|e| e.as_array()) {
            let permitted: Vec<&str> = extensions.iter().filter_map(|e| e.as_str()).collect();
            if !permitted
                .iter()
                .any(|e| *e == ".*" || e.trim_end_matches('/') == context.extension)
            {
                temp_issues.push(BidsIssue {
                    code: "EXTENSION_MISMATCH".to_string(),
                    sub_code: None,
                    message: format!(
                        "Extension {:?} is not allowed by this rule; it permits {}",
                        context.extension,
                        permitted.join(", ")
                    ),
                    severity: Severity::Error,
                    location: context.path.clone(),
                    rule: Some(rule_path.clone()),
                    sub_message: None,
                });
            }
        }

        let error_count = temp_issues
            .iter()
            .filter(|i| matches!(i.severity, Severity::Error))
            .count();
        if error_count < best_error_count {
            best_error_count = error_count;
            best_rule_issues = temp_issues;
        }
    }

    for issue in best_rule_issues {
        issues.add(issue);
    }
}

/// Whether the name of a file has an entity with a label. `entity` is the name that the entity has
/// in a path, such as `sub`.
///
/// `context.entities` does not tell. It has a placeholder for a label that is missing, which could
/// be a real label too.
fn has_label(entity: &str, context: &BidsContext) -> bool {
    context
        .stem
        .split('_')
        .filter_map(|part| part.split_once('-'))
        .any(|(name, label)| name == entity && !label.is_empty())
}

/// Whether a file may leave out an entity that its rule requires. `entity` is the name that the
/// entity has in a path, such as `sub`.
///
/// A metadata file applies to the data files in and below its directory, and leaves out what they
/// differ in: `task-rest_bold.json` at the root is about every subject, and
/// `sub-01/micr/sub-01_SEM.json` about every sample of one. But it has to have the entities that
/// its directories are named for. In `sub-01/`, the name `task-rest_bold.json` would still say
/// every subject, and BIDS forbids a file about several subjects there (corollary 1 of the
/// Inheritance Principle).
///
/// The reference validator goes by the root of the dataset instead, see `docs/warning-parity.md`.
fn may_leave_out(entity: &str, context: &BidsContext, schema: &BidsSchema) -> bool {
    let directory_for_entity = format!("{entity}-");
    let (directories, _) = context.path.rsplit_once('/').unwrap_or_default();
    can_be_inherited(schema.associations(), &context.extension)
        && !directories
            .split('/')
            .any(|part| part.starts_with(&directory_for_entity))
}

/// The entities in the name of a file that its rule does not list, as pairs of the key and the name
/// in a path, such as `hemisphere` and `hemi`. `listed` is what the rule at `rule_path` lists.
///
/// BIDS says that raw data must not have them. It has no such rule for a derivative, whose name
/// keeps the entities of its source file and can add others. What the rules for derivatives list
/// falls short of that: the one for masks has no `inv`, which the mask of an MP2RAGE image keeps,
/// and those of BEP-011 lack even `space`.
///
/// An entity that is not in the schema at all is `UNKNOWN_ENTITY`'s business.
fn unlisted_entities<'c>(
    rule_path: &str,
    listed: &serde_json::Map<String, serde_json::Value>,
    context: &'c BidsContext,
    schema: &'c BidsSchema,
) -> Vec<(&'c str, &'c str)> {
    if rule_path.starts_with("rules.files.deriv.") {
        return Vec::new();
    }
    let mut unlisted = Vec::new();
    for name in &context.entity_keys {
        let Some(key) = schema.index.entity_name_to_key().get(name) else {
            continue;
        };
        let entity = (key.as_str(), name.as_str());
        if !listed.contains_key(key) && !unlisted.contains(&entity) {
            unlisted.push(entity);
        }
    }
    unlisted
}

/// The reference validator's `entitiesExtensionsInRule`, the second narrowing pass.
///
/// A rule fits when the file's extension is one it permits *and* every entity the filename carries
/// is one it declares. Both halves are vacuously true for a rule that declares neither, which is
/// what lets a rule constrain one axis without accidentally constraining the other.
///
/// The entity half is a *subset* test in one direction only: the file may omit entities the rule
/// allows (that is what `optional` means), but an entity the rule has never heard of means the file
/// was written against some other rule. Note this is narrowing, not an error: what to report is up
/// to [`unlisted_entities`], for the rules that are left.
fn entities_extension_in_rule(schema: &BidsSchema, context: &BidsContext, rule_path: &str) -> bool {
    let rule = schema.resolve_path(rule_path);
    let extension_fits = match rule.get("extensions").and_then(|e| e.as_array()) {
        None => true,
        Some(permitted) => permitted
            .iter()
            .filter_map(|e| e.as_str())
            .any(|e| e == ".*" || e.trim_end_matches('/') == context.extension),
    };
    let entities_fit = match rule.get("entities").and_then(|e| e.as_object()) {
        None => true,
        Some(declared) => context
            .entities
            .keys()
            .all(|key| declared.contains_key(key)),
    };
    extension_fits && entities_fit
}

trait MatchableRule {
    fn selectors(&self) -> Option<&Vec<String>>;
    fn match_context(&self, context: &BidsContext) -> bool;
}

impl MatchableRule for PathRule {
    fn selectors(&self) -> Option<&Vec<String>> {
        self.selectors.as_ref()
    }
    fn match_context(&self, context: &BidsContext) -> bool {
        let expected_path = if self.path.starts_with('/') {
            self.path.clone()
        } else {
            format!("/{}", self.path)
        };
        context.path == expected_path
    }
}

impl MatchableRule for StemRule {
    fn selectors(&self) -> Option<&Vec<String>> {
        self.selectors.as_ref()
    }
    // Mirrors the TS validator's `matchStemRule`: the stem (as a glob) must match, and if the
    // rule names datatypes the file's datatype must be one of them. Extension is not checked
    // during identification.
    fn match_context(&self, context: &BidsContext) -> bool {
        if !glob_match(&self.stem, &context.stem) {
            return false;
        }
        if let Some(datatypes) = &self.datatypes {
            return context
                .datatype
                .as_ref()
                .is_some_and(|dt| datatypes.contains(dt));
        }
        true
    }
}

impl MatchableRule for SuffixRule {
    fn selectors(&self) -> Option<&Vec<String>> {
        self.selectors.as_ref()
    }
    // Mirrors the TS validator's `_findRuleMatches`: a suffix rule is identified by the suffix
    // alone. Datatype/extension are not gated here (a file at e.g. session level with a valid
    // suffix like `headshape` is still recognized). Requirement checks happen downstream.
    fn match_context(&self, context: &BidsContext) -> bool {
        !context.suffix.is_empty() && self.suffixes.iter().any(|s| s == &context.suffix)
    }
}

/// Match a schema glob (only `*` is meaningful) against `text`. Exact string equality when the
/// pattern has no `*`.
fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') {
        return pattern == text;
    }
    let mut re = String::from("^");
    for ch in pattern.chars() {
        if ch == '*' {
            re.push_str(".*");
        } else {
            re.push_str(&regex::escape(&ch.to_string()));
        }
    }
    re.push('$');
    regex::Regex::new(&re)
        .map(|r| r.is_match(text))
        .unwrap_or(false)
}

impl MatchableRule for PathOrStemRule {
    fn selectors(&self) -> Option<&Vec<String>> {
        match self {
            Self::Path(r) => r.selectors(),
            Self::Stem(r) => r.selectors(),
        }
    }
    fn match_context(&self, context: &BidsContext) -> bool {
        match self {
            Self::Path(r) => r.match_context(context),
            Self::Stem(r) => r.match_context(context),
        }
    }
}

impl MatchableRule for StemOrSuffixRule {
    fn selectors(&self) -> Option<&Vec<String>> {
        match self {
            Self::Stem(r) => r.selectors(),
            Self::Suffix(r) => r.selectors(),
        }
    }
    fn match_context(&self, context: &BidsContext) -> bool {
        match self {
            Self::Stem(r) => r.match_context(context),
            Self::Suffix(r) => r.match_context(context),
        }
    }
}

fn check_rule_group<T: MatchableRule>(
    group: &HashMap<String, T>,
    path_prefix: &str,
    context: &BidsContext,
    ctx_val: &EvalContext,
    matches: &mut Vec<String>,
) {
    for (key, rule) in group {
        let rule_path = format!("{}.{}", path_prefix, key);
        if !do_selectors_select(rule.selectors().map(Vec::as_slice), ctx_val) {
            continue;
        }
        if rule.match_context(context) {
            matches.push(rule_path);
        }
    }
}
