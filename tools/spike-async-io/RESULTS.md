# Spike: DuckDB 2.0 async I/O vs bidslake's own I/O (psadil/bidslake#39)

Branch `spike/async-io-39`, from `main` at e65ffaf (DuckDB 2.0.1). The 1.5.5 baseline is d382a1e,
the `main` before #41. Measured on an 18-core Mac (macOS, APFS SSD) on 2026-12-18.

The issue asks two questions:

- **A.** Does 2.0's async I/O make ingest faster?
- **B.** Does it let bidslake delete I/O machinery, with or without the new features?

## Verdicts

**A. Does 2.0's async I/O make ingest faster? No.** I turned it off with `async_threads=0,
read_ahead_depth=0` on both DuckDB instances. That changed nothing measurable anywhere:
- warm local disk;
- 1 ms and 10 ms of latency per file open;
- real S3 (ds000117: 36.98 s with it, 36.80 s without).

The same holds on main's read paths after #42 and #43; see "Re-check on main's read paths".

The reason is the shape of bidslake's reads. bidslake hands DuckDB many small files. DuckDB
overlaps them with its worker threads, one file per thread, so the number of files in flight
equals `threads` in every measurement, whatever `async_threads` is.

2.0.1 is 1.85× faster than 1.5.5 on S3, but that comes from httpfs reusing connections across
files, and it holds with the async pool off.

The spike did find where the latency goes, and two changes that remove it:

1. **Ordered tables are read one file at a time.**
   - Which tables: channels, electrodes, optodes, confounds and adapter matrix files.
   - Why it is serial: they are read with `parallel=false` under a global `row_number()`. The
     streaming window serializes the scan on both engines (peak 1 file in flight).
   - The fix: read in parallel into a `MATERIALIZED` CTE, then number rows. Line order stays
     exact: catalogs are byte-identical on the 108-dataset corpus ten times over, and on the
     adapter trees.
   - It wins in every regime:
     - 2.3× on local disk (confounds, 624 → 267 ms);
     - 10.5× at 10 ms per open (5,031 → 478 ms);
     - 2.4× on a whole S3 ingest of ds000117 (36.98 → 15.51 s).
2. **An S3 backend built on DuckDB alone, with httpfs's metadata cache on.**
   - ds000117 in 6.22 s instead of 37.02 s (5.95×); ds000001 in 1.69 s instead of 4.52 s
     (2.7×). Catalogs are byte-identical.
   - Why: the listing supplies every object's size and ETag, so each read is a single GET.
     `read_csv` is then served from DuckDB's external file cache with no request at all.

**B. Does it simplify anything? The async I/O doesn't. Dropping the AWS SDK would.**
- **Async I/O can take over none of bidslake's own I/O.** The Rust prefetch,
  `--read-concurrency` and the header grouping all stay:
  - DuckDB reads JSON synchronously.
  - A multi-file `read_text` over S3 reads one file at a time: 428 JSON files in 146 s,
    against about 4 s in the Rust prefetch.
  - DuckDB has no per-file header read.
- **`file_row_number` is blocked.** It would have deleted the ordered-read construction, but
  2.0.1's CSV reader refuses it ("not supported by this reader").
- **`union_by_name` instead of the Rust header grouping is ruled out.** A column a file lacks
  comes back as NULL, indistinguishable from a real `n/a`. DuckDB would also sniff every file
  (0.67 s per wide confounds file).
- **The AWS SDK can go.** The DuckDB backend works in the default build and is faster.
  Removing `aws-sdk-s3` and `aws-config` (done in #43) drops:
  - the 23 SDK crates and 55 more that only they used: `Cargo.lock` goes from 504 to 426
    packages. `aws-lc-rs` and its cmake-built `aws-lc-sys` stayed, because
    `bids-validator-rs` and `hed-validator-rs` reached them through `rustls`, until #46 moved
    the validators onto rustls's `ring` provider. `main` now has no `aws-*` crate (409
    packages);
  - 21.5 MB of binary;
  - the `s3` feature itself.

  The gaps before it could replace `S3Client` are listed under Experiment 4 and in
  follow-up 2.

## What 2.0's async I/O covers

DuckDB 2.0 issues reads from a dedicated thread pool. `async_threads` defaults to 4× cores
(72 here, capped at 256), and `read_ahead_depth = -1` sizes read-ahead from a memory budget. It
covers Parquet, uncompressed UTF-8 CSV and DuckDB's own storage. JSON stays synchronous. There
is no io_uring.

| bidslake I/O | Done by | Within reach of async I/O? |
|---|---|---|
| TSV bodies (batched `read_csv`), matrix files, headerless recordings | DuckDB | Yes |
| S3 TSV bodies | DuckDB httpfs | Yes |
| JSON, `.bval`/`.bvec`, adapter `read` bodies (`prefetch_contents`) | Rust, `--read-concurrency` 16 | No: DuckDB reads JSON synchronously |
| TSV headers (`read_head`, the grouping key) | Rust | No: DuckDB has no per-file header read |
| `stat_many` and the local walk | Rust / bids-core | No |
| S3 listing, JSON and header reads | `aws-sdk-s3` | Not used today; tested below as a backend |
| `COMMIT` and checkpoint writes | DuckDB | No |

On warm local disk nothing shows. 2,000 corpus `_events.tsv` files read in about 72 ms with any
combination of `read_ahead_depth` (−1 or 0) and `parallel` (true or false). The cost that
matters is per-file latency: 55 ms per file in `tabular read_csv` on the A2CPS NFS run, and the
httpfs body reads on S3.

## Instrument: an open-latency shim

`tools/latency-shim/latency_shim.c` interposes `open` and `openat` (`DYLD_INSERT_LIBRARIES` on
macOS; an untested `LD_PRELOAD` branch for Linux). It sleeps `LATENCY_OPEN_US` for paths under
`LATENCY_PREFIX`. At exit it prints the opens it delayed, the **peak number of opens in flight**
and `ru_maxrss`. Peak in flight answers the mechanism question directly: whether anything
overlaps per-file opens.

The shim was checked against a reader known to be serial before any number was used. The
DuckDB CLI with `threads=1, async_threads=0` over 200 files at 10 ms took 2.567 s with peak 1,
which is N × latency. With the defaults it took 0.181 s with peak 18.

It models per-open latency only. Real NFS also has attribute caching, READ round trips and
metadata-server contention. The bench's `SlowFs` could not stand in: it delays bidslake's own
reads and passes `read_csv_source` through, so it never sees DuckDB's.

## Experiment 1: what overlaps per-file latency (DuckDB CLI + shim)

200 corpus `_events.tsv` files, 10 ms per open, min of 3.

| Read shape | Wall | Peak opens in flight |
|---|---|---|
| `count(*)` over `read_csv([...])`, even with `parallel=false` | 0.17–0.19 s | 18 |
| Unordered: bidslake's events shape (`INSERT … read_csv` + `VALUES` join) | 0.176 s | 18 |
| **Ordered: `parallel=false` + global `row_number() OVER ()`** | **2.53 s** | **1** |

- The overlap follows **`threads`**, not the async pool. `threads` 18, 4 and 1 give peaks of
  18, 4 and 1. `async_threads` 0, 4, 16 and 72, and `read_ahead_depth=0`, change nothing in
  any shape.
- The ordered shape reads one file at a time under every setting. Dropping `parallel=false`
  alone still gives peak 1: the streaming window above the scan is what serializes it.

### Ordered variants (200 files)

| Variant | 0 ms | 10 ms | Peak at 10 ms | Same rows as shipped |
|---|---|---|---|---|
| shipped (`parallel=false` + window) | 0.027–0.052 s | 2.57–2.74 s | 1 | — |
| window kept, `parallel=false` dropped | 0.047 s | 2.82 s | 1 | yes |
| `UNION ALL` of per-file reads | 0.116 s | 2.73 s | 1 | yes |
| `CREATE TABLE AS` read, then number | 0.021 s | 0.179 s | 18 | yes |
| **`WITH … AS MATERIALIZED` read, then number** | 0.017 s | 0.238 s | 18 | yes |

The materialized CTE keeps the read parallel and numbers rows afterwards, in one statement.
Order stress: 4,641,830 rows (files of 3 M and 1.5 M lines plus 60 small ones), first column
the 1-based line number, 10 runs per variant. Shipped, `CREATE TABLE AS`, materialized CTE, and
materialized CTE with per-file `row_number() OVER (PARTITION BY file ORDER BY …)` all had
**0 misnumbered rows**, at 369% CPU, so the scan was genuinely parallel.

### Replaying bidslake's own SQL

`BIDSLAKE_TRACE_SQL=1` prints each batched statement. Replaying the real confounds SELECT from
the fMRIPrep fixture (300 files, a 137 KB statement):

| | 0 ms | 10 ms | Peak at 10 ms |
|---|---|---|---|
| shipped | 0.606 s | 5.06 s | 1 |
| materialized (`BIDSLAKE_SPIKE_ORDERED_READ=materialize`) | 0.146 s | 0.431 s | 18 |

`async_threads=0` and `read_ahead_depth=0` gave the same numbers.

## Experiment 2: whole ingests under the shim

Fixtures from `bidslake-synth`, in the scratchpad:
- **raw**: 6,003 files, 1,500 `_events.tsv` (unordered).
- **fMRIPrep**: 3,451 files, 300 confounds of 200 columns × 300 rows (ordered), indexed with
  `--adapter fmriprep --no-bidsignore`.

Configs:
- `v2`: 2.0.1 defaults.
- `v2_async_off`: `async_threads=0, read_ahead_depth=0`, applied to both DuckDB instances.
- `v2_mat`: the materialized ordered read.
- `v155`: the 1.5.5 build.

Min of 3. Cells are `tabular read_csv` / wall, in ms.

**fMRIPrep fixture**

| Config | 0 ms | 1 ms | 10 ms |
|---|---|---|---|
| v2 | 624 / 871 | 1,164 / 1,458 | 5,031 / 5,765 |
| v2_async_off | 616 / 858 | 1,168 / 1,460 | 4,901 / 5,612 |
| **v2_mat** | **267 / 515** | **278 / 570** | **478 / 1,198** |
| v155 | 309 / 523 | 779 / 1,050 | 4,248 / 4,951 |

**raw fixture**

| Config | 0 ms | 1 ms | 10 ms |
|---|---|---|---|
| v2 | 176 / 517 | 311 / 815 | 1,949 / 3,980 |
| v2_async_off | 180 / 519 | 310 / 825 | 1,946 / 3,990 |
| v2, `threads=4` | 224 / 580 | 910 / 1,434 | 7,397 / 9,449 |
| v155 | 133 / 428 | 274 / 743 | 1,939 / 3,953 |

- Async I/O on or off: no difference at any latency.
- 1.5.5 overlaps the unordered reads exactly as well (1,939 against 1,949 ms at 10 ms).
- Ordered reads are serial on both engines, and the materialized read removes that cost:
  confounds take 478 ms at 10 ms per open instead of 5,031 ms, and 267 ms instead of 624 ms on
  local disk.
- 2.0.1's serial ordered read is about 2× slower than 1.5.5's at 0 ms (624 against 309 ms).
  The materialized read is faster than either.
- Peak RSS: v2 371–380 MB, v2_mat 362–375 MB, v155 388–409 MB. Read-ahead does not raise it.
- `peak_in_flight` here is 32 for every config: it is the max over the whole run, set by the
  Rust prefetch (two 16-wide streams), and hides DuckDB's own peak. Experiment 1 isolates that.

**Side finding: 144 idle threads per ingest.** An ingest opens two DuckDB instances: the
catalog and the in-memory `validator`. Each starts its own async pool of 4× cores. A running
ingest here has **241 threads**; with `async_threads=0` it has **95**. On a 64-core node that
is 2 × 256 = 512 async threads per ingest. `--read-concurrency` caps none of them, and the
measurements above show they buy nothing.

## Experiment 3: real S3 (anonymous OpenNeuro, `s3://openneuro.org`)

Two datasets:
- **ds000001**: 136 objects, 49 TSVs, all of them unordered (events and participants).
- **ds000117**: 2,076 objects, 383 TSVs: 240 events, 103 `meg_channels` (ordered), 39 scans,
  participants.

### Where the S3 time goes: replaying ds000117's statements

`exp3b_s3_replay.sh` replays each batched SELECT one real ingest sent, in the DuckDB CLI with
HTTP logging on. Peak in flight is computed from each logged request's start time and
duration. Fastest of 2.

| Statement | Files | default | async off | `threads=4` | Peak (default) |
|---|---|---|---|---|---|
| `meg_channels`, shipped | 103 | **25.19 s** | 24.78 s | 25.03 s | **1** |
| `meg_channels`, materialized | 103 | **2.95 s** | 2.56 s | 7.13 s | 18 |
| events | 96 | 2.30 s | 2.05 s | 6.20 s | 18 |
| events | 144 | 3.14 s | 2.88 s | — | 18 |
| scans | 23 | 1.29 s | 1.14 s | — | 18 |
| scans | 16 | 1.04 s | 1.00 s | — | 15 |
| participants | 1 | 0.43 s | 0.56 s | — | 1 |

- Every file costs exactly one HEAD and one GET, about 120–250 ms each.
- The ordered `meg_channels` batch is three quarters of the tabular phase, and it is serial.
- Async I/O off makes no difference. Concurrency follows `threads` here too.

**`threads`, not `async_threads`, is the S3 dial.** Raising `threads` past the core count
raises the files in flight, up to 72. That cap is probably `http_client_pool_capacity` or
`async_threads`, both 72 here; untested.

| `threads` | events (144): wall | Peak | `meg_channels` materialized: wall | Peak |
|---|---|---|---|---|
| 18 (default) | 3.06 s | 18 | 2.64 s | 18 |
| 36 | 2.00 s | 36 | 2.57 s | 36 |
| 72 | 1.51 s | 72 | 1.76 s | 72 |
| 144 | 1.29 s | 72 | 1.48 s | 72 |

### Whole ingests (`exp3_s3.sh`)

Anonymous `bidslake index` of each dataset, 7 configs run round-robin within each of 5 rounds,
so network drift lands on every config alike. Median of 5 (min–max). Phases are medians.

**ds000117** (2,076 objects)

| Config | Wall | Walk | Prefetch | `tabular read_csv` |
|---|---|---|---|---|
| `v2` (2.0.1, SDK backend, shipped) | 36.98 s (35.16–40.07) | 1.01 s | 4.01 s | 31.30 s |
| `v2_async_off` | 36.80 s (36.01–38.56) | 1.04 s | 3.77 s | 30.06 s |
| `v155` (1.5.5) | 68.39 s (67.90–93.15) | 1.02 s | 3.80 s | 62.91 s |
| `v2_mat` (materialized ordered read) | 15.51 s (14.62–16.22) | 0.96 s | 3.85 s | 8.80 s |
| `v2_mat_t72` (+ `threads=72`) | 11.99 s (10.81–12.84) | 0.95 s | 3.74 s | 5.21 s |
| `duck` (DuckDB backend, no metadata cache) | 29.00 s (27.75–30.82) | 1.66 s | 7.09 s | 19.79 s |
| `duck_mat` | 13.01 s (12.02–55.84) | 1.56 s | 6.98 s | 3.98 s |

**ds000001** (136 objects)

| Config | Wall | Walk | Prefetch | `tabular read_csv` |
|---|---|---|---|---|
| `v2` | 4.35 s (3.80–4.95) | 0.36 s | 0.67 s | 1.87 s |
| `v2_async_off` | 4.81 s (3.43–5.28) | 0.36 s | 0.67 s | 1.95 s |
| `v155` | 3.95 s (3.73–4.13) | 0.35 s | 0.64 s | 2.33 s |
| `v2_mat` | 4.28 s (3.74–4.64) | 0.36 s | 0.60 s | 1.81 s |
| `v2_mat_t72` | 3.02 s (2.81–3.32) | 0.34 s | 0.66 s | 1.40 s |
| `duck` | 2.65 s (2.43–2.80) | 0.70 s | 0.96 s | 0.83 s |
| `duck_mat` | 2.61 s (2.50–2.80) | 0.76 s | 0.91 s | 0.84 s |

- **Async I/O: no gain on S3 either.** 36.98 s on, 36.80 s off.
- **2.0.1 is 1.85× faster than 1.5.5 on ds000117**, all of it in the httpfs tabular phase
  (31.3 s against 62.9 s). Since turning the async pool off keeps 2.0.1's speed, the gain
  comes from something else in 2.0's httpfs; see below.
- **The materialized ordered read is 2.4× on the whole ingest** (36.98 → 15.51 s), and 3.1×
  with `threads=72`.
- The SDK backend spends 0.4–1.6 s outside every timed phase. The only code that differs
  there is `S3Client::new` (config, region chain, `HeadBucket`); the DuckDB backend spends
  0.02 s in the same window.
- Every catalog is **byte-identical** across all seven configs: 21 tables, 106,648 rows. That
  includes 1.5.5 and the DuckDB backend, whose `file_registry` (every key with its size and
  mtime) therefore matches the SDK listing exactly.

## Experiment 4: an S3 backend built on DuckDB alone

Today S3 ingest needs the `s3` feature. That feature pulls in `aws-sdk-s3` and `aws-config`,
which bring 25 `aws-*` crates into bidslake's build, including the cmake-built `aws-lc-sys`. The SDK lists the bucket and
reads JSON and TSV headers; httpfs reads the TSV bodies. The question is whether httpfs can do
all of it.

### Gate: can httpfs list, read and find the region? (DuckDB CLI, HTTP logging)

**(a) Listing.** `SELECT filename, size, last_modified FROM read_blob('s3://openneuro.org/<ds>/**')`
returns every key with its size and mtime, straight from `ListObjectsV2` pages. It makes no
per-object HEAD or GET.

| Dataset | Objects | Recursive glob (default) | Flat (`s3_allow_recursive_globbing=false`) | AWS CLI |
|---|---|---|---|---|
| ds000001 | 136 | 1 request, 0.67–0.80 s | — | — |
| ds000117 | 2,076 | 133 requests, 16.9 s | 3 requests, 1.6 s | 5.9 s with CLI startup |
| ds002785 | 125,408 | 168 requests, 51.7 s, 15 s CPU | 168 requests, 57.6 s | 37.4 s |

- Key sets, sizes and mtimes match the AWS CLI listing exactly for ds000117 and ds002785.
- The recursive strategy lists one directory level per request; the flat one pages through
  the prefix. Flat is the one to use.
- At 125k keys the flat listing is about 50% slower than the SDK's serial pagination.

**(b) Bulk reads.** One `read_text([...])` over ds000117's 428 JSON files took **145.7 s**:
428 HEADs plus 428 GETs, one file at a time. A read-many through DuckDB is therefore a
non-starter. A backend has to issue per-file reads concurrently, as the Rust prefetch does now.

**(c) Region.** Given the wrong region, httpfs logs a warning, retries in the right one and
carries on. Reads stay fast; the listing slows from 0.67 s to about 29 s. The region still
has to be right up front.

DuckDB 2.0 also warns that `SET s3_region`, `s3_url_style` and `s3_use_ssl` are deprecated.
Those are the three settings `s3::configure_httpfs` uses; the replacements are secret
parameters (`REGION`, `URL_STYLE 'path'`, `USE_SSL true`).

### The prototype: `S3DuckDb` (`crates/bidslake/src/s3_duckdb.rs`)

It is selected with `BIDSLAKE_S3_BACKEND=duckdb`, works in a build **without** the `s3`
feature, and runs on clones of the catalog connection, so it shares that instance's secrets
and external file cache.

| Method | Implementation |
|---|---|
| `walk` | The flat `read_blob` listing; fills the stat cache exactly as `S3Client::walk` does |
| `stat_many` | From that cache |
| `read_to_string` | One `read_blob` per file on a pooled connection, on tokio's blocking pool; the prefetch's 16-wide `--read-concurrency` still applies |
| `read_head` | The whole object through `read_blob` (httpfs has no ranged read of a chosen length) |
| `read_csv_source`, `root` | Unchanged |

Known gaps:
- The region comes from `AWS_REGION` / `AWS_DEFAULT_REGION`, defaulting to us-east-1, with no
  `HeadBucket` probe.
- Signed access would go through DuckDB's `aws` extension (`PROVIDER credential_chain`);
  that path is written but untested.
- `read_head` downloads whole objects. With the metadata cache on (below), that is the body
  `read_csv` fetches anyway, so it costs no extra transfer. The external file cache has to
  hold it until the tabular phase.
- Keys reach `read_blob` as glob patterns, so a key containing `*`, `?` or `[` would expand.

### The HTTP metadata cache is what makes it fast

`enable_http_metadata_cache` (off by default) keeps each object's size and ETag after the first
time httpfs learns them, and a listing counts. In the CLI, on one listed ds000001 TSV:

| | Listing | `read_blob` of the file | `read_csv` of it afterwards |
|---|---|---|---|
| cache off | 1 GET | 1 HEAD + 1 GET | 1 HEAD, body from the external file cache |
| **cache on** | 1 GET | **1 GET** | **no request** |

The prototype turns it on (`SET GLOBAL enable_http_metadata_cache = true`). `read_head` already
fetches the whole TSV, so DuckDB's external file cache, on by default in 2.0, holds every body
before the tabular phase starts. `read_csv` then reads them without touching the network, and
the serial ordered read stops mattering.

### Results

Same method as Experiment 3: 5 rounds, round-robin, medians (min–max), one time window.

**ds000117**

| Config | Wall | Walk | Prefetch | `tabular read_csv` |
|---|---|---|---|---|
| `v2` (SDK backend, shipped) | 37.02 s (36.17–38.67) | 1.09 s | 3.98 s | 31.20 s |
| `v2_mat` | 16.40 s (15.35–16.58) | 1.06 s | 4.13 s | 9.37 s |
| **`duck_meta`** | **6.22 s (5.88–6.69)** | 1.65 s | 4.14 s | **0.20 s** |
| `duck_meta_mat` | 6.29 s (5.97–6.97) | 1.61 s | 4.41 s | 0.19 s |

**ds000001**

| Config | Wall | Walk | Prefetch | `tabular read_csv` |
|---|---|---|---|---|
| `v2` | 4.52 s (4.28–4.70) | 0.38 s | 0.66 s | 1.85 s |
| `v2_mat` | 4.57 s (3.46–4.84) | 0.40 s | 0.64 s | 1.89 s |
| **`duck_meta`** | **1.69 s (1.61–1.74)** | 0.77 s | 0.67 s | **0.14 s** |
| `duck_meta_mat` | 1.75 s (1.50–2.51) | 0.75 s | 0.68 s | 0.14 s |

Without the metadata cache (`duck`, from Experiment 3) the prototype took 29.00 s on ds000117:
each prefetch read paid a HEAD, and each `read_csv` paid one more to validate its cached body.

**Requests DuckDB made**, from its HTTP log (one run each; the SDK's own requests are not in it):

| | ds000001 | ds000117 |
|---|---|---|
| SDK backend: DuckDB's share (tabular phase only) | 98 (49 HEAD + 49 GET) | 766 (383 HEAD + 383 GET) |
| DuckDB backend, cache off: everything | 154 (101 HEAD + 53 GET) | — |
| **DuckDB backend, cache on: everything** | **54 (1 HEAD + 53 GET)** | **816 (1 HEAD + 815 GET)** |

With the cache on, the whole ds000117 ingest makes 816 requests: 3 listing pages, 428 JSON
reads, 382 TSV reads and a handful of probes. The SDK backend makes about twice that. Its
tabular phase alone makes 766, and the SDK adds roughly 814 of its own: one `GetObject` per
JSON body and TSV header (the timing counts show 428 and 382), plus `HeadBucket` and the
listing. Those SDK requests are not logged; the figure is counted from the code path.

- **5.95× faster on ds000117** (37.02 → 6.22 s) and **2.7× on ds000001** (4.52 → 1.69 s).
- **Byte-identical catalogs** with and without the materialized read. The key list with sizes
  and mtimes (`file_registry`) matches the SDK listing exactly.
- **A default build ingests S3**: the `bidslake` binary built without the `s3` feature, so
  with no AWS code, indexes ds000117 in 6.5 s to the identical catalog. That build is 71.4 MB
  against 92.9 MB for the `--features s3` one.
- The walk is about 0.6 s slower: DuckDB's listing pages are slower than the SDK's. At 125k
  keys that is about 50% (gate (a)).
- Prefetch costs the same as the SDK's, because the metadata cache removes the HEADs.
- The SDK backend's 0.4–1.6 s of setup (Experiment 3) does not go away when `AWS_REGION` is
  set: 0.45–0.55 s with or without it, over 3 runs each. The DuckDB backend's setup takes
  0.02 s.

### Why 2.0.1 beats 1.5.5 on S3: connection reuse, not async I/O

Logged ds000117 ingests with the SDK backend:

| Engine | Tabular requests | HEAD mean | GET mean | Peak in flight | `tabular read_csv` |
|---|---|---|---|---|---|
| 1.5.5 | 383 HEAD + 383 GET | 335 ms | 160 ms | 23 | 65.9 s |
| 2.0.1 | 383 HEAD + 383 GET | 128 ms | 124 ms | 18 | 31.6 s |

Same requests and similar overlap; 1.5.5's requests are just slower, the first one per file
most of all. That is the signature of a new TLS connection per file. 2.0.1 with
`httpfs_connection_caching=false`, replaying the 144-file events statement:

| 2.0.1 | Wall | HEAD mean | GET mean |
|---|---|---|---|
| default | 2.76 s | 125 ms | 126 ms |
| `httpfs_connection_caching=false` | 6.74 s | 329 ms | 332 ms |

With caching off, 2.0.1's requests slow to about 330 ms, as slow as 1.5.5's HEADs. 2.0's S3
gain is httpfs reusing connections across files, which works the same with the async pool off.

## Is the materialized ordered read correct?

`BIDSLAKE_SPIKE_ORDERED_READ=materialize` changes two statements:
- `build_tabular_batch_select`: an ordered batch reads with the default parallel scan into
  `WITH __read AS MATERIALIZED (…)`, numbers rows from that CTE, and takes `row_idx` as
  `row_number() OVER (PARTITION BY __src ORDER BY __grn) - 1`.
- `matrix_read_from`: the same for headerless matrix files.

The shipped construction instead uses `parallel=false` and rebases a global `row_number()` per
file. Checks:

| Check | Result |
|---|---|
| Order stress: 4.6 M rows, files up to 3 M lines, 10 runs (Experiment 1c) | 0 misnumbered rows |
| Corpus: 108 bids-examples datasets, 1,050 tables, 452,561 rows; shipped twice for the self-diff, then materialized 10 times | baseline self-diff 0; **10 of 10 materialized runs byte-identical** |
| Ordered tables in that corpus | 60: `eeg`/`emg`/`ieeg`/`meg`/`motion`/`nirs` channels, `eeg`/`emg`/`ieeg` electrodes, `nirs` optodes |
| FreeSurfer and FEAT synthetic trees (matrix and reader paths, which bids-examples cannot reach), 3 materialized runs each | byte-identical to shipped; every file's `row_idx` starts at 0 and is contiguous (`freesurfer_aparc`, `_aseg`, `_labels`, `_measures`, `feat_icstats`, `feat_motion`) |
| S3 catalogs (ds000001, ds000117) | byte-identical |
| `cargo test -p bidslake`, shipped | 360 passed, 0 failed |
| `cargo test -p bidslake --no-fail-fast`, materialized | 359 passed, 1 failed: `order_sensitive_per_row_reads_sequentially`, which asserts that the ordered batch SQL contains `parallel=false`. That assertion is exactly what the change removes; #42 replaced it with one that asserts the new shape. `channels_preserve_line_order`, `xeeg_mixed_line_endings_batch_correctly`, the recording and the adapter tests all pass |

## Re-check on main's read paths (2026-12-19)

After #42 and #43 merged, main reads ordered batches through the materialized CTE and does all
of its S3 I/O through httpfs with the metadata cache. main has no switch for DuckDB settings,
so this re-check uses the spike build (`bidslake-v2-nos3-meta`, built without the `s3`
feature) with both paths turned on (`BIDSLAKE_SPIKE_ORDERED_READ=materialize`,
`BIDSLAKE_S3_BACKEND=duckdb`). It compares the defaults against `async_threads=0,
read_ahead_depth=0`. Driver: `mainlike_runs.sh`.

**Under the shim** (fastest of 3; wall / `tabular read_csv`, in ms)

| Fixture | Latency per open | async on | async off |
|---|---|---|---|
| fMRIPrep | 0 ms | 508 / 259 | 514 / 262 |
| fMRIPrep | 10 ms | 1,219 / 492 | 1,230 / 496 |
| raw | 0 ms | 513 / 178 | 516 / 178 |
| raw | 10 ms | 3,954 / 1,902 | 3,967 / 1,930 |

**OpenNeuro S3** (5 rounds, round-robin; median wall (min–max), median `tabular read_csv`)

| Dataset | async on | async off |
|---|---|---|
| ds000117 | 5.57 s (5.45–5.73), tabular 0.18 s | 5.48 s (5.45–5.55), tabular 0.18 s |
| ds000001 | 1.54 s (1.50–1.69), tabular 0.13 s | 1.53 s (1.50–1.61), tabular 0.13 s |

All 20 S3 runs exited 0.

**Threads** in a running local ingest (raw fixture at 10 ms per open; peak of `ps -M` over the
run, 3 runs each): 234–241 with the async pools, 91–94 with `async_threads=0`.

Async I/O still buys nothing. Over S3 the tabular phase makes no request at all, and the reads
that remain are per-file `read_blob` calls, which async I/O does not cover.

## Reproducing

Everything here is driven by the scripts in this directory:

| Script | Experiment |
|---|---|
| `../latency-shim/latency_shim.c` | The open-latency shim (`cc -O2 -dynamiclib -o liblatency_shim.dylib latency_shim.c`) |
| `exp1_shapes.sh` | Experiment 1: read shapes × settings × latency in the DuckDB CLI |
| `exp1b_ordered_variants.sh` | Ordered-read variants, checked row for row against the shipped one |
| `exp1c_order_stress.sh` | Line-order stress test on multi-million-line files |
| `exp2_ingest.sh` | Experiment 2: whole ingests under the shim |
| `exp3_s3.sh`, `summarize_exp3.sql` | Experiments 3 and 4: whole S3 ingests, round-robin |
| `exp3b_s3_replay.sh` | Replays an ingest's traced statements against S3 with HTTP logging |
| `http_log_summary.py` | Summarizes DuckDB's HTTP log from stdout (requests, peak in flight) |
| `dump_catalog.sh`, `corpus_dump.sh` | Catalog dumps for `diff -r` |
| `adapter_order_check.sh` | Shipped vs materialized on FreeSurfer and FEAT synthetic trees |
| `mainlike_runs.sh` | Re-check: async on vs off with main's read paths turned on |

The spike-only knobs, none of them for merge:

| Knob | Effect |
|---|---|
| `BIDSLAKE_DUCKDB_SETTINGS=name=value,...` | DuckDB settings at instance creation, for the catalog and the validator |
| `BIDSLAKE_SPIKE_INIT_SQL=...` | SQL run on both instances right after they open (e.g. `CALL enable_logging('HTTP', storage = 'stdout')`) |
| `BIDSLAKE_TRACE_SQL=1` | Prints every batched tabular and matrix statement to stderr |
| `BIDSLAKE_SPIKE_ORDERED_READ=materialize` | The materialized ordered read |
| `BIDSLAKE_S3_BACKEND=duckdb` | The DuckDB-only S3 backend, in any build |
| `BIDSLAKE_S3_DUCKDB_METACACHE=0` | That backend without the HTTP metadata cache |

## Recommended follow-ups

Status on 2026-12-19: follow-ups 1 and 2 are merged, as #42 and #43.

1. **Land the materialized ordered read.** It is a small, local change to
   `build_tabular_batch_select` and `matrix_read_from`. Catalogs are identical, and it is
   faster in every regime. The spike's env gate would become the only code path.
2. **Decide whether the DuckDB backend replaces `S3Client`.** That is your call: it removes the
   `s3` feature and puts S3 in the default build. Before merging:
   - **Region discovery.** httpfs follows a wrong-region redirect, but its listing is about
     40× slower when it has to. A `HeadBucket`-style probe through httpfs, or a documented
     `AWS_REGION`, would cover it.
   - **Signed access.** It is written against DuckDB's `aws` extension
     (`PROVIDER credential_chain`) and untested.
   - **Keys containing `*`, `?` or `[`.** `read_blob` takes its argument as a glob, so these
     need escaping or a non-glob read.
   - **Whole-object header reads.** These cost nothing extra while DuckDB reads every tabular
     body anyway. The external file cache does have to hold the bodies until the tabular phase;
     it evicts under memory pressure, and a read after eviction costs one GET.
   - **The listing is slower than the SDK's,** about 0.6 s on ds000117 and about 50% at
     125k keys.
   - **Extensions on first use.** httpfs, and `aws` for signed access, install on first use.
     That is already true of httpfs today; air-gapped sites have to pre-install them.
3. **Cap `async_threads` on both instances**, for example to `--read-concurrency`. That takes an
   ingest here from 241 threads to 95, and nothing measured is lost.
4. **If the SDK backend stays**, two fixes to it:
   - Move `s3::configure_httpfs` off the deprecated `SET s3_region` / `s3_url_style` /
     `s3_use_ssl` and onto secret parameters.
   - Fix the `S3Client::new` comment that puts OpenNeuro's buckets in us-west-2:
     `openneuro.org` is in us-east-1.
5. **Optional: a `threads` dial for remote reads.** Raising `threads` past the core count
   raises the number of files in flight, up to 72 (events: 3.06 → 1.29 s). It is moot for the
   DuckDB backend, whose tabular phase does not touch the network.
6. **Upstream:** `file_row_number` support in the CSV reader would let the ordered read drop
   its window altogether.

Seen in passing, not caused by this spike and identical with and without it: two corpus
datasets lose a batch to `Duplicate named argument … struct_pack`. ds002 loses its events and
ds009 its scans. Their headers carry two columns that differ only in case (ds002 has both
`feedback` and `Feedback`), and DuckDB treats names case-insensitively.
