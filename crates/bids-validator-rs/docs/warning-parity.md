# Parity with the reference validator

This document records how `bids-validator-rs` compares against the reference TypeScript validator,
[bids-standard/bids-validator](https://github.com/bids-standard/bids-validator) (tag
`3.0.0-alpha.4`). `bids-validator-rs` now bundles the BIDS schema **2.0.0** (BIDS 1.11.2),
vendored via the shared `bids-schema` crate. Nothing below has been re-measured at 2.0.0
([bidslake#146](https://github.com/psadil/bidslake/issues/146)).

> **Re-measured 2026-07 at the then-bundled schema 1.2.1.** A fresh automated multiset diff
> (`bids-validator-rs` @ 1.2.1 vs `deno run -A jsr:@bids/validator` @ *latest*, filtering the four
> `bids-examples`-artifact codes from both sides) gives **76 of 107 datasets matching exactly**.
> The remaining 31 differences cluster into a small set of recurring causes:
>
> - **`B0_FIELD_SOURCE_RECOMMENDED` / `B0FieldSource`** (Rust-only) — e.g. `7t_trt`, `ds000117`, `eyetracking_fmri`, `ieeg_visual_multimodal`.
> - **`MISSING_SESSION`** (Rust-only) — e.g. `ds000117`, `ds000247`, `ds000248`, `eeg_rishikesh` (a message-only rule the reference never fires; cause 3 below).
> - **`TSV_COLUMN_TYPE_REDEFINED`** (TS-only) — EEG/eyetracking/iEEG datasets; the reference's TSV value-signature layer.
> - **Derivative datasets** (`ds000001-fmriprep`, `atlas-suit`) — large two-way `SIDECAR_KEY_RECOMMENDED` diffs from datatype/modality gating (cause 1).
> - **`SIDECAR_KEY_RECOMMENDED` `AnatomicalLandmarkCoordinates`/`AnatomicalImage`** (Rust-only) — MEG/MRS datasets.
> - **`SIDECAR_KEY_REQUIRED` `NonlinearGradientCorrection`** (Rust-only) — PET datasets.
>
> Caveat: this run compares against the *latest* TS validator, not the pinned `3.0.0-alpha.4`, so
> it is a fresh basis. The detailed cause-by-cause analysis below was written at schema 1.2.4 and
> should be refreshed against a pinned reference before its exact figures are relied on.

**Status (historical — schema 1.2.4 vs TS `3.0.0-alpha.4`): 59 of 107 `bids-examples` datasets
matched exactly; every remaining difference was one of the four causes below.**

## How the diff is produced

Both validators run with `--json` over every `bids-examples` dataset, and the multiset of
`(code, subCode)` pairs is compared. The four codes in `tests/data/bids-examples-config.json`
(`EMPTY_FILE`, `NIFTI_HEADER_UNREADABLE`, `GZ_NOT_GZIPPED`, `NIFTI_TOO_SMALL`) are filtered from
**both** sides — they are artifacts of the placeholder files that `bids-examples` ships, not
validator behavior.

```bash
deno run -A jsr:@bids/validator@3.0.0-alpha.4 <dataset> --json          # reference (published upstream)
cargo run --release -- <dataset> --json                                 # this validator
```

This is not part of `cargo test`, because it would make `deno` a test dependency.
`tests/warning_parity.rs` asserts the JSON *shape* in pure Rust instead.

## Remaining differences

### Rust reports, reference does not

| Issue | subCode | Count | Datasets | Cause |
| --- | --- | ---: | ---: | --- |
| `B0_FIELD_SOURCE_RECOMMENDED` | `B0FieldSource` | 315 | 5 | [inert dataset context](#1-rules-gated-on-datasetdatatypes--datasetmodalities-are-inert-in-the-reference-validator) |
| `SIDECAR_KEY_RECOMMENDED` | `AnatomicalImage` | 96 | 2 | same |
| `SIDECAR_KEY_REQUIRED` | `NonlinearGradientCorrection` | 8 | 4 | same |
| `SIDECAR_KEY_RECOMMENDED` | `AnatomicalLandmarkCoordinates` | 6 | 2 | same |
| `MISSING_SESSION` | — | 21 | 6 | [message-only schema rule](#3-message-only-schema-rules-missing_session) |

### Reference reports, Rust does not

| Issue | subCode | Count | Datasets | Cause |
| --- | --- | ---: | ---: | --- |
| `SIDECAR_KEY_RECOMMENDED` | `AcquisitionDuration` | 2614 | 30 | [`deprecated` level regression](#2-the-deprecated-requirement-level-a-regression-in-the-vendored-300-alpha-line) |
| `SIDECAR_KEY_RECOMMENDED` | `ScanDate` | 10 | 6 | same |
| `TSV_COLUMN_TYPE_REDEFINED` | 7 columns | 197 | 6 | [not implemented](#4-not-implemented-tsv-value-signature-checks) |
| `TSV_PSEUDO_AGE_DEPRECATED` | — | 1 | 1 | same |

Cause 1 is deliberate and reported upstream ([bids-validator#433](https://github.com/bids-standard/bids-validator/issues/433)): we follow the schema, the reference validator does not. Cause 2 is a
pre-release regression already being fixed upstream ([bids-validator#436](https://github.com/bids-standard/bids-validator/pull/436)); we agree with stable `2.4.1`. Cause 3 is the reverse — we
over-report. Cause 4 is a genuine gap.

---

## The four causes

### 1. Rules gated on `dataset.datatypes` / `dataset.modalities` are inert in the reference validator

`BIDSContextDataset` declares both fields but nothing ever populates them:

```ts
// lib/bids-validator/src/schema/context.ts:56-57
this.datatypes = args.datatypes || []
this.modalities = args.modalities || []
```

The only production construction site passes neither:

```ts
// lib/bids-validator/src/validators/bids.ts:99
const dsContext = new BIDSContextDataset({ options, schema, tree: fileTree })
```

They are therefore always `[]`, `intersects(dataset.datatypes, …)` is always `false`, and every
selector gated on them silently never fires. Seven schema rules select on these arrays:

| Schema rule | Selector | Emits |
| --- | --- | --- |
| `rules.checks.dataset.SamplesTSVMissing` | `"micr" in dataset.modalities` | `SAMPLES_TSV_MISSING` (**error**) |
| `rules.sidecars.mri.PETMRISequenceSpecifics` | `intersects(dataset.modalities, ["pet"])` | `SIDECAR_KEY_REQUIRED` / `NonlinearGradientCorrection` (**error**) |
| `rules.sidecars.mri.MRIEchoPlanarImagingAndB0FieldSource` | `intersects(dataset.datatypes, ['fmap'])` | `B0_FIELD_SOURCE_RECOMMENDED` |
| `rules.sidecars.mrs.MRSConditionalAnatomicalImage` | `intersects(dataset.datatypes, ["anat"])` | `SIDECAR_KEY_RECOMMENDED` / `AnatomicalImage` |
| `rules.sidecars.mri.MRIAnatomicalLandmarks` | `intersects(dataset.datatypes, ["meg"])` | `SIDECAR_KEY_RECOMMENDED` / `AnatomicalLandmarkCoordinates` |
| `rules.sidecars.meg.MEGwithEEG` | `intersects(dataset.modalities, ["eeg"])` | nothing — all its fields are `optional` |
| `rules.json.meg.MEGCoordsystemAnatomicalMRI` | `intersects(dataset.datatypes, ["anat"])` | nothing — `IntendedFor` is `optional` |

The spec's `meta/context.yaml` marks both fields as required members of the dataset context, so the
reference validator is the one out of spec. We populate them (`src/context.rs`) and enforce the rules.

`SAMPLES_TSV_MISSING` is worth calling out: a `micr` dataset with no `samples.tsv` passes the
reference validator silently. It does not surface in the diff only because every `micr` dataset in
`bids-examples` ships one.

> **Naming.** `AnatomicalImage`, `AnatomicalLandmarkCoordinates` and `NonlinearGradientCorrection`
> are sidecar **field names**, surfaced as the `subCode` of a generic `SIDECAR_KEY_*` code.
> `PETMRISequenceSpecifics` is a schema **rule name**. Only `B0_FIELD_SOURCE_RECOMMENDED` is an
> issue code. `src/issues.rs` `issue_ignored` matches an ignore entry against the code *or* the
> rule name, which is why `tests/integration_test.rs` can suppress `PETMRISequenceSpecifics` by name.

Reported upstream as [bids-validator#433](https://github.com/bids-standard/bids-validator/issues/433).
If the reference validator populates these fields, it will match us and this row disappears.

### 2. The `deprecated` requirement level (a regression in the vendored 3.0.0-alpha line)

> **Version-specific, and already being fixed upstream.** It reproduces against the vendored
> `3.0.0-alpha.4` — the line we diff against — but **not** against stable `2.4.1`, which behaves the
> same as this validator (no warning). It is a regression on the 3.0 pre-release branch.
> [bids-validator#436](https://github.com/bids-standard/bids-validator/pull/436) fixes it. Confirmed
> by running both versions on `ds003` with the same schema: `2.4.1` emits 0, `3.0.0-alpha.4` emits 13.

Schema 1.2.4 has exactly two `deprecated` fields, both in object form:
`rules.sidecars.func.MRIFuncTimingParameters.AcquisitionDuration` and
`rules.sidecars.pet.PETTime.ScanDate`. (This definition is identical in schema 1.2.3, which the
published `2.4.1` resolves to by default — so the schema is *not* the variable here; the validator
code is.)

The shared root is that `getFieldSeverity` never maps `deprecated`, so it returns `undefined`:

```ts
// lib/bids-validator/src/schema/applyRules.ts:296-300
const levelToSeverity: Record<string, Severity> = {
  recommended: 'warning', required: 'error', optional: 'ignore', prohibited: 'ignore',
}
```

`src/data/metaschema.json` lists `deprecated` as a legal `requirement_level`
(`required`, `recommended`, `optional`, `deprecated`), so this omission is a latent gap in *both*
versions. Whether that `undefined` severity produces a warning depends on how the caller guards the
missing-field branch, and this is exactly what differs between the two versions:

```ts
// 2.4.1 — positive guard: emit only when severity is truthy and not 'ignore'.
// undefined is falsy → the deprecated field is correctly skipped.
if (severity && severity !== 'ignore') { …emit… }

// 3.0.0-alpha.4 (vendored) — negative guard: skip only when severity is *exactly* 'ignore',
// then fall through and emit. undefined !== 'ignore', so it does not skip → spurious RECOMMENDED.
if (severity && (severity === 'ignore')) { continue }
```

The guard was flipped by commit
[`b6635d3b`](https://github.com/bids-standard/bids-validator/commit/b6635d3b5acac6a00ca4ebc5cea180b46f28847b)
("Don't generate sidecarkey required errors for derivative datasets…", @rwblair, 2026-05-04), merged
via [bids-validator#399](https://github.com/bids-standard/bids-validator/pull/399). That PR restructured
the missing-field branch and inverted the guard as a side effect. Filed as
[bids-validator#434](https://github.com/bids-standard/bids-validator/issues/434); the fix is the open
PR [bids-validator#436](https://github.com/bids-standard/bids-validator/pull/436) ("fix: Fully invert
logical condition"), which restores correct behavior. (Note that #436 only fixes the regression; the
underlying question of how `deprecated` fields *should* be handled — `getFieldSeverity` never maps the
level — is deferred as a separate feature.) `level: deprecated` was introduced by
[bids-specification#1974](https://github.com/bids-standard/bids-specification/pull/1974).

We report only `required` and `recommended` missing fields (`src/rules/mod.rs`), so we already agree
with stable `2.4.1` and with the post-#436 behavior. Once we re-vendor a build that includes #436,
this row disappears.

### 3. Message-only schema rules (`MISSING_SESSION`)

`MISSING_SESSION` exists in the schema only as a message-only entry under `rules.errors` — a
`code`/`message`/`level` triple with **no selectors and no checks** — added by
[bids-specification#1146](https://github.com/bids-standard/bids-specification/pull/1146)
("Common error messages for rules that have no check in schema"). The reference validator's
`applyRules` only evaluates nodes carrying a `selectors` key, so it never fires.

We hand-implement the legacy heuristic (`src/rules/errors/dataset.rs`), which flags subjects whose
session layout differs from their peers. It over-reports on datasets with legitimately heterogeneous
layouts — a `sub-emptyroom` MEG recording alongside multi-session subjects — because it has no
carve-out. Compare `rules.checks.events.EventsMissing`, which *did* gain one
(`datatype != "meg" || entities.subject != "emptyroom" && entities.task != "noise"`) in response to
[bids-validator#12](https://github.com/bids-standard/bids-validator/issues/12).

Affected: `ds000117`, `ds000247`, `ds000248`, `eeg_ds003645s_hed_demo`, `eeg_rishikesh`,
`xeeg_hed_score`.

This is the one remaining difference where our behavior is arguably worse than the reference's
([bidslake#144](https://github.com/psadil/bidslake/issues/144)).

### 4. Not implemented: TSV value-signature checks

`TSV_COLUMN_TYPE_REDEFINED` and `TSV_PSEUDO_AGE_DEPRECATED` both come from the reference validator's
TSV value-signature layer (`lib/bids-validator/src/schema/tables.ts`), which reconciles a sidecar's
column definition against the schema's and then type-checks every cell. We implement column presence
and additional-column rules only (`src/rules/tabular_data.rs`); there is no value-signature layer
([bidslake#145](https://github.com/psadil/bidslake/issues/145)).

`TSV_COLUMN_TYPE_REDEFINED` is narrower than its name suggests: it fires only when a sidecar
redefinition *conflicts* with the schema's definition (incompatible base type, `Levels` not a subset,
`Units` mismatch, `Minimum`/`Maximum` outside the schema bound) and cannot be refined to a subset —
and only for columns defined JSON-schema-style rather than with a `definition` block. When it fires,
the reference validator discards the redefinition and keeps the schema's.

The surrounding design question — whether a sidecar column definition *replaces* or *patches* the
schema's — is open upstream:
[bids-validator#386](https://github.com/bids-standard/bids-validator/issues/386) and
[bids-specification#2045](https://github.com/bids-standard/bids-specification/issues/2045).
`TSV_PSEUDO_AGE_DEPRECATED` was split out by
[bids-validator#242](https://github.com/bids-standard/bids-validator/pull/242).

---

## Not in the diff: NIfTI headers with too many dimensions

No dataset in `bids-examples` shows this difference, so the tables above do not count it.

A NIfTI image has 1 to 7 dimensions, and its header says how many. If a damaged header says more,
the reference validator goes on with the first 7 (`loadHeader` in its `src/files/nifti.ts`). It
reports the number only for an image that must have 3 or 4 dimensions, for example with
`T1W_FILE_WITH_TOO_MANY_DIMENSIONS` or `BOLD_NOT_4D`. We do not read such a header
(`load_nifti_header_from_path` in our `src/files/nifti.rs`), so any image gets
`NIFTI_HEADER_UNREADABLE` instead.

---

## Not in the diff: parts of a name that are not entities with a label

No dataset in `bids-examples` shows this difference either.

BIDS makes a filename of entities, each a key and a value with a hyphen between them, a suffix and
an extension. Both validators report `ENTITY_WITH_NO_LABEL` for a name with any other part, such as
`sub-01_task-_bold.nii.gz` or `sub-01_task-rest_foo_bold.nii.gz`. It is one error per file, which
lists those parts (`missingLabel` in the reference's `src/validators/filenameValidate.ts`,
`check_entity_labels` in our `src/rules/entities.rs`). They differ on these files of
`sub-01/func/`:

| File | Reference | This validator |
| --- | --- | --- |
| `sub-01_task-NOENTITY_bold.nii.gz` | reports it | accepts it |
| `sub-01_-1_task-rest_bold.nii.gz` | reports `ENTITY_NOT_IN_RULE` instead | reports it |
| `sub-01_task_bold.nii.gz` | reports it | reports it, and `task` as missing |
| `sub-01_task-_bold.json` | reports it, and `task` as missing | reports it |

`NOENTITY` is what both parsers store for a label that is not there. BIDS allows it as a label, so
we look at the name itself.

A BOLD image needs a `task-<label>`. Neither `task` nor `task-` is one, so for us the entity is
missing in both. For the reference validator it is only missing in `task-`. The metadata in the last
row may leave `task` out, as the next section explains.

The reference validator adds `FILENAME_MISMATCH` to most of these, and often `ENTITY_NOT_IN_RULE`.
We use those codes only for the problems in the sections on them, below.

We do not report a file that an adapter recognizes. A file rule can match by the suffix alone, so
one for BIDS masks matches HCP's `nodif_brain_mask.nii.gz`, and HCP puts no entities in its names.

---

## Not in the diff: entities that a metadata file leaves out

No dataset in `bids-examples` shows this difference either.

A file rule can require an entity that a metadata file leaves out on purpose. `task-rest_bold.json`
has no `sub` because it is about every subject. The reference validator allows for this by skipping
the check at the root of the dataset, whatever the type of file (`entityRuleIssue` in its
`src/validators/filenameValidate.ts`). We skip it for the types of file that can be inherited, at
any level, except for an entity that one of the file's directories is named for:

| File | Leaves out | Reference | This validator |
| --- | --- | --- | --- |
| `task-rest_bold.json` | `sub` | accepts | accepts |
| `sub-01/func/task-rest_bold.json` | `sub` | reports | reports |
| `sub-01/micr/sub-01_SEM.json` | `sample` | reports | accepts |
| `task-rest_bold.nii.gz` | `sub` | accepts | reports |

This is what the Inheritance Principle says. A metadata file may be at any level (rule 1) and apply
to several data files (corollary 2), but one about several subjects must not be in the directory of
one of them (corollary 1). The specification's page on microscopy has the third file as an example,
for three samples of a subject.

---

## Not in the diff: entities that a file rule does not list

No dataset in `bids-examples` shows this difference either.

A file rule lists the entities that a type of file can have. Both validators report
`ENTITY_NOT_IN_RULE` for a raw file with any other, such as a T1w image with a `hemi`
(`entityRuleIssue` in the reference's `src/validators/filenameValidate.ts`, `unlisted_entities` in
our `src/rules/files.rs`). The reference validator does the same for a derivative, and we do not:

| File | Dataset | Reference | This validator |
| --- | --- | --- | --- |
| `sub-01/anat/sub-01_hemi-L_T1w.nii.gz` | raw | reports | reports |
| `sub-01/anat/sub-01_hemi-L_T1w.nii.gz` | derivative | reports | accepts |
| `sub-01/anat/sub-01_inv-1_desc-brain_mask.nii.gz` | derivative | reports | accepts |
| `sub-01/func/sub-01_task-rest_space-fsLR_den-91k_bold.json` | derivative | reports | accepts |

BIDS has a table of the entities that each type of file can have, in which "empty cells imply that
entities MUST NOT be specified". It does not say how that applies to derivatives, but their names
must have the form `<source-entities>[_keyword-<value>]_<suffix>.<extension>`, where the source
entities are those of the file that a derivative was made from. So the mask of an MP2RAGE image
keeps the `inv`, which the rule for masks does not list. The last file is one that fMRIPrep writes.
The price is that we accept the second one too.

BEP-011 shows how incomplete these lists are. Its rules, which we add to the schema, lack the
`space`, `den` and `desc` that real files have. The reference validator does not know these files.

A table that any dataset can have, such as `scans.tsv`, is checked in a derivative dataset as well.

The errors differ too. We report each such entity, for the rule that is closest to the name. The
reference validator has one error for all of them, or only `ALL_FILENAME_RULES_HAVE_ISSUES` if
several rules match the file. Its `ENTITY_NOT_IN_RULE` includes what is not an entity of BIDS at
all, such as `foo-1`, which is `UNKNOWN_ENTITY` for us.

As with labels, we do not report a file that an adapter recognizes.

---

## Not in the diff: an entity that appears twice

No dataset in `bids-examples` shows this difference either.

BIDS does not allow an entity to appear more than once in a filename. Both validators report
`FILENAME_MISMATCH` for `sub-01_task-rest_task-nback_bold.nii.gz`. The reference validator puts a
name together from the entities that it has read, and compares it with that of the file
(`reconstructionFailure` in its `src/validators/filenameValidate.ts`). We look for the entity itself
(`check_repeated_entities` in our `src/rules/entities.rs`). This makes two differences:

- The reference validator also uses the code for entities in the wrong order, for unknown ones and
  for parts that are not entities with a label. We have `ENTITY_ORDER_INCORRECT`, `UNKNOWN_ENTITY`
  and `ENTITY_WITH_NO_LABEL` for those.
- It suggests the name that it put together, here `sub-01_task-nback_bold.nii.gz`. That has the last
  label, which need not be the right one. We say which entity is repeated.

As with labels, we do not report a file that an adapter recognizes.

---

## Not in the diff: the directory that a file is in

No dataset in `bids-examples` shows this difference either.

Both validators report `INVALID_LOCATION` for a file that is not in the directory of the subject and
session in its name, such as `sub-01/func/sub-02_task-rest_bold.nii.gz`. The reference validator
hardcodes `sub`, `ses`, `tpl` and `cohort` (`invalidLocation` in its
`src/validators/filenameValidate.ts`). We take the entities that have directories, and how these
nest, from `rules.directories`, which has them for each type of dataset (`src/rules/location.rs`).

They differ on metadata that leaves out the `ses` of its directory. Take
`sub-01/ses-1/func/sub-01_task-rest_bold.json`, in a dataset where the subject also has:

| Other data of `sub-01` | Reference | This validator |
| --- | --- | --- |
| none outside of `ses-1/` | reports | accepts |
| `ses-2/func/sub-01_ses-2_task-nback_bold.nii.gz` | reports | accepts |
| `ses-2/func/sub-01_ses-2_task-rest_bold.nii.gz` | reports | reports |

Only the last one breaks rule 3 of the Inheritance Principle: a metadata file must not have a name
that fits a data file which its directory keeps it from applying to. As above, what counts as
metadata goes by the type of file. So a table of data, such as `sub-01/ses-1/sub-01_scans.tsv`, is
accepted without its `ses` too, unless another session has a `scans.tsv`. BIDS requires the `ses`
there.

A smaller difference is a name with both `sub` and `tpl`. The reference validator never reports its
location. We do if the file is in the directory of neither.

For derivatives, BIDS only recommends these directories. Both validators still report an error.

---

## Not in the diff: HED dates that do not exist

No dataset in `bids-examples` shows this difference either.

A date in a HED tag has the form `2023-02-28T10:00:00`, and may have a fraction and an offset. Both
validators report `VALUE_INVALID` for a value of another form. The reference validator compares only
the form (`dateTimeClass` in its library `hed-validator`), and so does `hed-python`. We also check
that the date and the time exist (`is_valid_date_time` in the `src/validator/char_validator.rs` of
`hed-validator-rs`):

| Tag | Reference | This validator |
| --- | --- | --- |
| `Creation-date/yesterday` | reports | reports |
| `Creation-date/2023-02-31T10:00:00` | accepts | reports |
| `Creation-date/2023-02-28T10:00:00+99:00` | accepts | reports |
| `Creation-date/2023-02-28T24:00:00` | accepts | reports |

HED asks for dates that conform to ISO 8601, so the second and the third are errors. The last one is
midnight at the end of a day, which we only accept as `2023-03-01T00:00:00`.

---

## The expression language

The evaluator is tested against the schema's **77 normative `meta.expression_tests` cases**. These
live with the evaluator in the shared schema crate: `crates/bids-schema/build.rs` generates one
`#[test]` per case into `OUT_DIR/expression_tests.rs`, and
`crates/bids-schema/tests/expression_conformance.rs` includes them. Because they come from the
vendored schema, they track whichever version the build pins. The same test also asserts that
**every** `selectors`/`checks`
expression in the bundled schema evaluates without error (an unevaluable expression would otherwise
silently disable its rule). All pass.

Where the schema's *prose* (`src/schema/README.md`, "The special value `null`") disagrees with those
machine-readable cases — chiefly around `null` handling — we replicate the reference validator's
(JavaScript) behavior, since that is what the cases encode. The prose/test conflict is tracked in
[bids-specification#2149](https://github.com/bids-standard/bids-specification/issues/2149); it also
covers ordering comparisons with `null`, which neither source gets right (`null >= -60` is `true`, not
`false`, because JavaScript coerces `null` to `0`).

`exists(…, "bids-uri")` asks for more here than in the reference validator. `IntendedFor` and
`AssociatedEmptyRoom` may name a file with a BIDS URI, which has the form
`bids:<dataset-name>:<path>`. The reference accepts any text that starts with `bids:` (`exists` in
its `src/schema/expressionLanguage.ts`). We check what this dataset can tell (`func_exists` in
`crates/bids-schema/src/expression.rs`):

| URI | Reference | This validator |
| --- | --- | --- |
| `bids::<path>`, and this dataset has no such file | accepts | reports |
| `bids:source:<path>`, and `source` is a key of `DatasetLinks` | accepts | accepts |
| `bids:source:<path>`, and it is not | accepts | reports |
| `bids:<path>`, without the second colon | accepts | reports |

BIDS requires `DatasetLinks` as soon as such URIs are used, and the names of other datasets are its
keys. Neither validator checks that the other dataset has the file. No dataset in `bids-examples`
shows this difference.

One schema expression cannot be evaluated by any conforming interpreter:
`rules.checks.anat.PDT2Echos` calls `len(...)`, a function that does not exist (it should be
`length`). Rather than add a `len` alias, it is allowlisted in
`every_schema_expression_evaluates` so the schema bug stays visible. Filed as
[bids-schema#13](https://github.com/bids-standard/bids-schema/issues/13).

Some expressions name an entity as in a filename (`"res" in entities`), others by its key in
`objects.entities` (`entities.resolution`). The reference validator offers only the first of these
names, so it sees no label where a rule uses the second. For example, it reports neither
`MISSING_RESOLUTION_DESCRIPTION` nor `NIFTI_PE_DIRECTION_CONSISTENCY`. We offer both names
(`entities_value` in `crates/bids-schema/src/context.rs`). No dataset in `bids-examples` shows this
difference.

---

## Issue-code provenance

Issue codes come from two independent registries, plus a synthesized tier. Knowing which is which
tells you what a schema-driven reimplementation must hand-write.

| Source | Count | Notes |
| --- | ---: | --- |
| Schema (`@bids/schema` 1.2.4) | 159 | 132 via `.issue.code` on `rules.checks`/`rules.sidecars` fields; 27 via `.code` on `rules.errors.*`. The two sets are disjoint. |
| `lib/bids-validator/src/issues/list.ts` | 52 | Hardcoded in the reference validator, exported as `nonSchemaIssues`. |
| In both | 10 | Deliberate duplication. |
| **Validator-invented** | **42** | `list.ts` only — no schema rule (e.g. `SIDECAR_FIELD_OVERRIDE`). Must be hand-written by any reimplementation. |

A third, synthesized tier never appears in either registry: `applyRules` builds
`SIDECAR_KEY_{REQUIRED,RECOMMENDED}` and `JSON_KEY_{REQUIRED,RECOMMENDED}` from the field's
requirement level. Most `subCode`s you see in the diff above belong to this tier.

That the code list moved between validator versions, and that downstream users depended on
`list.ts`, is [bids-validator#123](https://github.com/bids-standard/bids-validator/issues/123);
documenting the codes is [bids-validator#6](https://github.com/bids-standard/bids-validator/issues/6).

---

## Upstream status

Issues surfaced by this comparison, and where they stand:

| Finding | Status |
| --- | --- |
| `dataset.datatypes`/`dataset.modalities` never populated | Filed: [bids-validator#433](https://github.com/bids-standard/bids-validator/issues/433) (open) |
| `deprecated` fields flagged as missing (pre-release regression) | Filed: [bids-validator#434](https://github.com/bids-standard/bids-validator/issues/434); fix in progress: [bids-validator#436](https://github.com/bids-standard/bids-validator/pull/436) |
| Expression prose vs `meta.expression_tests` (incl. ordering-with-null) | Tracked: [bids-specification#2149](https://github.com/bids-standard/bids-specification/issues/2149) |
| `rules.checks.anat.PDT2Echos` calls undefined `len()` | Filed: [bids-schema#13](https://github.com/bids-standard/bids-schema/issues/13) (open) |
| Metadata files below the root have to have every required entity | Fix in progress: [bids-validator#212](https://github.com/bids-standard/bids-validator/pull/212) (draft), which drops the check for them at every level |
