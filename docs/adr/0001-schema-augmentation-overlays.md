# ADR 0001 — Schema augmentation via additive overlays

```
ADR: 0001
Title: Schema augmentation via additive overlays
Status: Provisional
Type: Design
Created: 13-Jul-2026
```

## Abstract

bidslake derives its whole DuckDB schema at runtime from the vendored BIDS `schema.json`. An
**overlay** is a partial BIDS schema deep-merged onto that base before generation, turning
vocabulary the standard has not reached into real tables and columns: additive-only,
metaschema-checked by delta, applied as an unordered set, stamped into the catalog.

## Motivation

The standard evolves slowly and the flagship BIDS apps do not wait: fMRIPrep, MRIQC and QSIPrep emit
"bidsish" derivatives absent from the schema, hidden behind a `.bidsignore` to pass validation.
bidslake then indexes almost nothing a user wants: `*_desc-confounds_timeseries.tsv` routes nowhere
and is recorded `skipped`, and a transform's `from`/`to`/`mode` give no queryable columns, for DDL
or Python query alike, no BIDS entities of those names existing. `--schema-path`, the only lever,
replaces the schema wholesale. Vocabulary alone would not reach them either: the walker honors
`.bidsignore`, and fMRIPrep's lists `*_timeseries.tsv`, `*_xfm.*`, `*_boldref.nii.gz` — exactly what
an overlay exists to index.

## Rationale

Every consumer reads the schema as a `serde_json::Value` — the DuckDB table generators, the
validator's `BidsSchema::from_value` — so a merged fragment lights up new tables, columns and
generated entity columns with no per-consumer change. Stamped into the catalog, it reaches past
the process: Python query and `--from-db` stubgen recover a catalog's schema without re-passing it.

Additive-only merging keeps a typo from shadowing BIDS semantics — an overlay disagreeing with the
base fails at the JSON pointer rather than redeclaring `trans_x` as a string — and buys
order-independence for objects. Arrays do not: merging appends the overlay's new elements after the
base's, so folding over `[a, b]` and `[b, a]` differ in element order whenever two overlays extend
one array. Sorting the fold by serialized content, not by the caller's names, is what makes two
callers naming one set differently get one schema.

Validation is by delta because the base need not satisfy the metaschema it is checked against. That
metaschema is the bundled render's own release's, which the render satisfies outright, but a caller's
`--schema` may be any BIDS release: a 1.x render carries the `rules.dataset_metadata` that 1.11.2's
metaschema forbids (it moved into `rules.json` in schema 2.0.0), so validating a merged schema
outright would reject even a no-op overlay on it.
Reporting only error signatures — instance pointer plus message — absent from validating the base
alone catches an overlay-added bad key where a base-added one beside it is tolerated.

`--no-bidsignore` is a separate flag because relaxing a dataset-wide walk guard is not something a
vocabulary flag should change silently. On `third_party/bids-examples/ds000001-fmriprep`, without it
the tree's 48 `*_xfm.*` transforms and 12 `*_timeseries.tsv` confounds files are invisible; with it,
the transforms parse with `from`/`to`/`mode` and the confounds route to `fmriprep_confounds`.

## Specification

### 1. An overlay is a partial BIDS schema merged onto the base before generation

An overlay is a JSON object with the same `objects.*`/`rules.*` shape as `schema.json`, deep-merged
into the schema `Value` by `Schema::load_full` before any DDL is generated. Overlays arrive by path
(`--overlay`), from a dataset's `.bidslake/overlay.json`, or bundled under `--adapter <name>` beside
that producer's term map and ingestion fragment ([ADR 0002](0002-adapters-and-layouts.md)).

### 2. Merging is additive-only, atomic, and applied as a set

- **object ⊕ object**: recurse key by key; a key only the overlay has is inserted.
- **array ⊕ array**: append each overlay element not already present, by structural equality.
- **anything else**: equal values are a no-op, so re-applying an overlay is idempotent; a differing
  value, kind mismatches included, is an error naming the RFC 6901 pointer.

An overlay may add and extend, never rewrite or delete; a failed merge names the offender and leaves
the base as found. `merge_all` sorts a set by serialized content when folding, so the effective
schema depends on *which* overlays were named, not their order, each overlay's array order surviving
as written.

### 3. An overlay is validated against the BIDS metaschema by delta

`validate_effective(pre_overlay, effective)` runs `METASCHEMA_JSON`, the metaschema of the bundled
schema's release, over both documents with the `jsonschema` crate and fails only on violations the
overlay introduces, tolerating those the base already carries. An overlay may use only constructs
that metaschema already permits.

### 4. Every catalog embeds the schema it was built from

`stamp_schema` writes one `bidslake_schema` row — `base_schema_version`, the full `effective_schema`
JSON, an `overlay_digest` over the applied overlays (NULL when none) — and, where overlays applied,
`bidslake_overlays`, one row each with `idx`, `source`, `sha256` and verbatim `content`.

### 5. The schema and the metaschemas are vendored from two pinned sources

`schema.json` comes from `bids-standard/bids-schema`, the metaschemas from
`bids-standard/bids-specification`, which ships the metaschema the schema repo lacks: one per BIDS
release, in `third_party/bids-specification/versions/<release>/` beside that release's
`SCHEMA_VERSION`, each at the commit its release tag points at. There are several because the
validator also loads schemas of other releases and takes from each one's metaschema which `rules`
sections it must have. A schema does not name its metaschema, so `bids_schema::metaschema` pairs
them by `schema_version`, and the build refuses a bundled schema whose release has none vendored.
Each file is pinned under `third_party/` as a lean file rather than a git subtree, beside a
`.pinned-commit`, refreshed by `tools/vendor-schema.sh` and embedded at build time.

### 6. Indexing overlay-described output requires `--no-bidsignore`

`index --no-bidsignore` walks every file regardless of the dataset's `.bidsignore`, nested ones
included; it is explicit, not implied by `--overlay` or `--adapter`. Walking is not indexing:
classification still decides what becomes a scan or a table, so `*.html` is walked, not indexed.

### 7. BIDS names a table before an adapter does, and an adapter before the caller

A table is named after a rule of `rules.tabular_data`. An overlay may add a rule for a file that is
described already, to give it a column. The table keeps its name, so `events` is where a query finds
the rows with or without the overlay, and the overlay's rule only adds its columns, whatever it and
its group are called. Where the rules come from decides which of them names the table and has its
columns first:

1. **BIDS**: the schema from before the merge has the rule.
2. **An overlay bidslake ships**, such as an adapter's. The rest of the adapter knows the table by
   this name. Called anything else, `fmriprep_confounds` would lose its ingestion policy, and with
   it the `timeseries` view ([ADR 0002](0002-adapters-and-layouts.md)).
3. **The caller's overlay**: an `--overlay` file, or the dataset's `.bidslake/overlay.json`.

As in the merge, the order of the flags plays no part. The merged schema cannot tell where a rule
came from, since the metaschema allows a rule no key to say so, and `Schema::load_full` therefore
looks in the documents it merged. An overlay is bidslake's if its content is that of a bundled one.
So a copy of an adapter's overlay in a dataset still counts as the adapter's, and an edited copy as
the caller's.

An overlay's rule joins the table when it selects on the same `path`, `suffix`, `extension` and
`datatype`, or has the same name. A rule that does neither gets a table of its own, and only files
that no rule from higher up the list matches go there. In the table that does get the file, the
overlay's column is an undeclared one, and `fmriprep_confounds` keeps only the names of those
([ADR 0004](0004-undeclared-column-policy.md)).

The same list decides how a table is keyed. A rule's `index_columns` identify a row within one file,
so they key a table only if that file fills it: if every rule from the highest place on the list
pins the file by `path`. An overlay's rule named `Events`, for a file of its own, joins a table that
BIDS fills from every run. With that rule's `index_columns` as the key, two events with the same
values there would become one row, without a warning. Where BIDS pins a file and leaves out its
`index_columns`, an overlay may state them.

### 8. BIDS decides how a file it describes is read

An overlay's rule gives a file columns. It does not change what the file is. The pipeline works that
out from which rules match, and in two places a caller's rules do not count:

- **Whether the file has a header.** A `motion` recording has none, because the `_channels.tsv`
  beside it names its columns. bidslake can tell because BIDS has no column rule for the recording.
  If an overlay's rule counted, the first sample would be read as a header and lost without a
  warning. This holds where BIDS stores the recording, in `motion/`. A pipeline's own
  `func/*_motion.tsv` is the overlay's to describe, and is read with its header.
- **Which datatype a file above the datatype directories belongs to.** A `channels.tsv` in a
  subject's directory belongs to `eeg` if BIDS has a channels rule for no other datatype below that
  directory. A caller's rule that names no datatype matches under every one of them, so if it
  counted, the file could belong to any. The rules of a bundled adapter do count, as in §7. A rule
  that selects by neither `suffix` nor `path` never counts, not even one of BIDS's: `Phenotype`
  takes every file in `phenotype/`, whatever it is called, and so would take a `groups.tsv` beside
  that directory.

BIDS has no column rule for `motion` and `stim`, and so none that could name their tables (§7).
Those are called after the suffix. An overlay's rule joins one when it names that suffix and no
other, and no datatype or extension that the recording does not have.

## Backwards Compatibility

A catalog built without overlays is unaffected. Tables are created `IF NOT EXISTS`, so an
overlay-added table appears on the first run carrying it, while the columns of a table already
present are frozen by the run that created it: widening an overlay over an existing table needs a
fresh catalog ([ADR 0006](0006-file-registry.md)). Statically typed overlay columns must be
regenerated by stubgen from the stored `effective_schema`; runtime query needs no regeneration,
validating columns against the live `information_schema`.

## Rejected Ideas

**A full-replacement schema.** `--schema-path` does this and is the wrong tool: the user forks all
of `schema.json` and re-merges on every BIDS release, where an overlay carries only the delta.

**A bespoke augmentation mini-format.** It would need its own parser and evaluator; an overlay
reuses the metaschema, the merge, and every generator that already reads the schema `Value`.

**Canonicalizing each array's appended tail.** Deterministic and wrong: an overlay's array order is
intent. `rules.entities` is the BIDS entity ordering, so reordering `from`, `to`, `mode` makes
`from-X_to-Y_mode-Z` fail entity-order validation; the test
`one_overlays_own_array_order_is_preserved` pins it.

**A BIDS schema field for row-order.** Rows of `*_desc-confounds_timeseries.tsv` are positional and
BIDS has no way to say so, but a field declaring it makes bidslake the de facto author of BIDS
semantics; `row_order` is proposed upstream at
[bids-2-devel#98](https://github.com/bids-standard/bids-2-devel/issues/98) and bidslake does not
front-run it. Such a concern gets a bidslake schema of its own
([ADR 0002](0002-adapters-and-layouts.md)), and the same refusal defers a declarable `row_identity`.
What BIDS does declare is `index_columns`, the columns that identify a row within one file, and they
key a table whose rule pins that file by `path`. `sessions` and `scans` have a key although their
rules match many files, and that is still a hardcoded match on table name in
`crates/bidslake/src/schema/tabular.rs`.

**Loosening the metaschema in memory.** The same authorship problem from the other side: it would
let an overlay declare constructs BIDS has not adopted.

## Open Issues

- **Should an adapter relax `.bidsignore` by itself?** Implying `--no-bidsignore`, or un-ignoring
  only what the effective schema recognizes, would make the common case one flag: MRIQC's metrics
  live in `*_T1w.json`/`*_bold.json` sidecars its `.bidsignore` hides, so `--adapter mriqc` reaches
  none.
