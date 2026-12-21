# Issues to file

Work items with an owner in the code rather than an unsettled design question — those live in the
`## Open Issues` section of the ADR that owns the subject. Each entry below is self-contained: title,
then a body that names the files it touches. Delete an entry once it is filed.

## Stream `get()` instead of materializing the whole frame

`BidsLake.get` in `crates/bidslake-py/python/bidslake/layout.py` is typed `Iterator[BidsFile]`, but it
builds the entire Arrow-IPC buffer and a Polars frame before yielding the first row, so its laziness
is cosmetic and its memory cost is the whole result set. The docstring says so; the fix is to make the
signature true. When the PyO3 PyCapsule stream bridge is available in
`crates/bidslake-py/src/lib.rs`, hand Arrow batches across the boundary and yield per batch, so
`get()` holds one batch at a time. Cover it with a test that iterates a partial result and asserts the
frame was never built.

## Expose `timing::snapshot()` so counter assertions run under `cargo test`

What is left of "Benchmark a tree wide enough for the tabular path to show" now that
`crates/bidslake-synth` exists. The corpus half landed — `benches/ingest.rs` ingests `7t_trt` and
`synthetic`, the only vendored trees with a `scans.tsv` or a `sessions.tsv` — and the wide-header
half is `bidslake-synth`'s `ingest_wide_tabular`, at the measured 1,841 × 450 confounds shape.
What remains: `crates/bidslake/src/timing.rs` exposes `count`/`count_max`/`report` but no
snapshot, so the counter assertions worth having (one tabular group per batched read, one
undeclared statement per distinct name) still need criterion baselines rather than failing under
`cargo test`. Adding one raises its own question about the thread-locals it would read.

## One name for a motion trace, whatever produced it

`fmriprep_confounds`, `qsiprep_confounds` and `feat_motion` now declare their six rigid-body columns
from one vocabulary — the `rot_*__confounds`/`trans_*__confounds` keys in
`crates/bids-schema/data/overlays/`, byte-identical in all three, so `trans_x` is one column
definition catalog-wide — but they are still three tables. Asking for a run's motion therefore means
knowing which tool wrote it, which is the thing the shared vocabulary was supposed to stop mattering.

Merging the tables is not the answer, and it is worth writing down why so it is not re-attempted. A
per-row table carries `file_id` and nothing else structural, so concepts come from joining
`all_files`; `fmriprep_confounds` is filled by the batched `read_csv` path, which never reads
`Ingestion::materialized_concepts` (that is consumed only in DDL generation,
`crates/bidslake/src/schema/dynamic.rs`), so a merged table would leave fMRIPrep's rows with NULL
concept columns. Beyond that: `TabularRule::identity_key` cannot express "extension in
`[.tsv, .par]`" (the tabular selector parser has `intersects([suffix], …)` and no extension
equivalent); the rules disagree on `undeclared` (fMRIPrep is `catalog` for ~1,800 columns) and only
one can own the `describes` view; and grouping picks the base rule by fewest selectors, a tie that
sorts `feat.*` before `fmriprep.*` and would rename the shipped `fmriprep_confounds` table.

The cheaper shape is a view keyed on the `timeseries` suffix these tables share, unioning every
table whose `rules.tabular_data` rule selects it. `describes`
(`crates/bidslake/src/schema/ingestion.rs`) is the only view mechanism today and is per-table, so
this needs a declaration it does not have — which is the design question to settle first.

## Author layouts for fMRIPrep, MRIQC and QSIPrep

`crates/bids-schema/data/layouts/feat.json` is the only layout, so code producing files in the other
three producers' conventions hardcodes its paths. Each is one layout document plus its `Examples`,
validated against `crates/bids-schema/data/layout-metaschema.json`; the `Examples` bind the write
direction against the read side at load time, and the round-trip check does the rest. The three have
overlays under `crates/bids-schema/data/overlays/` to name their vocabulary from, and no term map yet.
ADR 0002 (`docs/adr/0002-adapters-and-layouts.md`) records the gap.

## Surface BOLD (`_bold.func.gii`) still fails validation

The `bep011` overlay declares the *structural* surface family, so fMRIPrep's `.shape.gii`
morphometry and `.surf.gii` geometry now index and validate. Its surface BOLD does not:
`ds000001-fmriprep` holds 48 `_bold.func.gii`. `.func.gii` is not in the overlay because it is not
BEP-011's, and a vendored-schema bump was expected to bring it. `third_party/bids-schema` is now
pinned at BIDS 1.11.2 (schema 2.0.0), which does declare the extension (`objects.extensions.funcgii`),
but allows it only for PET surface derivatives (`rules.files.deriv.imaging.pet_pet_surface` and
`pet_pet_surface_atlas`). So with `.bidsignore` relaxed, every `_bold.func.gii` still raises
`EXTENSION_MISMATCH` against `rules.files.deriv.imaging.func_volumetric`, exactly as under 1.11.1.
bidslake indexes them the same under either schema (`extension` `.func.gii`, `suffix` `bold`,
`datatype` `func`). What is missing is a rule allowing `.func.gii` on BOLD derivatives, and no
bundled overlay supplies one: `bep011` covers only the structural family, and `fmriprep` declares no
file rules, only its confounds table.

Note the interaction with `crates/bids-schema/data/overlays/bep011.json` when the bump eventually
crosses BEP-011 itself: the merge is additive, so an upstream render carrying these terms verbatim
makes the overlay inert, and one carrying them with any edit makes it an `OverlayError::Conflict`
naming the pointer that drifted. Either is the signal to delete the overlay rather than reconcile
it, and `bids_schema::overlay::always_applied_overlay`'s doc comment says so.

## Validator issue output is nondeterministic run to run

Two runs of the same binary over the same dataset emit the same issues in a different order: 107 of
the 108 `bids-examples` datasets differ between two consecutive runs of an unmodified
`bids-validator`. The multiset is identical every time, so nothing is lost or invented — only the
sequence moves.

The cost is that validator output cannot be diffed. Any CI check, any parity comparison against the
TS validator, and any before/after review of a change has to normalize to a multiset first, which is
easy to forget and easy to get subtly wrong; it also makes `--json` unstable for anything
downstream. This was found while checking that the 2026-08 ingest performance work left validation
unchanged — the sequence diff was useless and the comparison had to be redone as multisets.

Two independent causes:

* **`HashMap` iteration.** `fields: HashMap<String, RequirementLevel>` in
  `crates/bids-validator-rs/src/rules/dataset_metadata.rs`, `.../rules/json.rs` and
  `.../rules/sidecars.rs`, plus `dataset_metadata_rules: HashMap<String, DatasetMetadataRuleDef>` in
  `crates/bids-validator-rs/src/schema.rs`. `RandomState` is seeded per process, so the
  required/recommended presence checks fire in a different order on every run. This is what
  reorders issues *within* one file — `HEDVersion`, `SourceDatasets` and `GeneratedBy` permute
  against `/dataset_description.json`.
* **`buffer_unordered(100)`** in `crates/bids-validator-rs/src/validator.rs`: each file's
  `DatasetIssues` merges in completion order, so issues from different files interleave differently.

Nothing sorts before output, so neither cause is absorbed downstream.

The fix that covers both is to order `issues.issues` once before it is rendered, on a total key —
`(location, code, subCode)` — since that is independent of which cause produced the disorder.
Changing the four maps to `BTreeMap` addresses only the first, but is worth doing anyway: it makes
the order rules are *evaluated* in reproducible, which is a property worth having on its own. Pin it
with a test asserting two runs over one fixture are byte-identical.
