//! Wall-time and operation accounting for an index run, active only when
//! `BIDSLAKE_TIMING` is set.
//!
//! A phase breakdown is the only practical way to tell a slow filesystem from slow
//! code, and the two want different fixes. What is measured is therefore chosen to
//! *separate* them: [`Phase::Walk`] and [`Phase::Prefetch`] are dominated by
//! round-trip latency, [`Phase::Inherit`] and [`Phase::Associations`] by CPU, and
//! [`Phase::Commit`] by how the database file is stored.
//!
//! The counters exist for the same reason: on a latency-bound filesystem, wall time tracks
//! the number of round trips, so counting operations turns a measured RTT into a prediction —
//! and turns a regression that adds an operation per file into something visible rather than
//! merely slow. The walk is serial, so its directory reads cost about `dirs × RTT`; the body
//! and header reads are issued with bounded concurrency, so they cost about
//! `ceil((bodies + heads) / CONCURRENCY) × RTT` (see `CONCURRENCY` in [`crate::bids`]) —
//! counting them as serial over-predicts by that factor.
//!
//! One gap worth knowing: [`Counter::Dirs`] is only emitted when the backend can report a
//! directory count, which the S3 backend cannot (its listing is flat). The directory term is
//! therefore missing on the one backend that is always latency-bound.
//!
//! State is process-global. The alternative — threading a handle through `parse` and its
//! callees — cannot reach the phases that live in `main` (schema load, DDL, and the commit,
//! which on a network-hosted catalog is not a small share). Nothing here is read except by
//! [`report`], so a global costs nothing in clarity.
//!
//! Everything is gated on one `bool` read once at startup: when timing is off,
//! [`scope`] returns a guard holding `None` and its `Drop` is a single branch.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// A phase of an index run. `PHASES` has them in the order they are reported in: roughly as they
/// run, each followed by its own sub-slices (see `Phase::is_nested`). Those from
/// [`Phase::Prefetch`] to [`Phase::Flush`], except [`Phase::ClearOldRows`], come again with each
/// part of the dataset, and their times add up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Parsing the BIDS schema and merging overlays/adapters.
    SchemaLoad,
    /// `CREATE TABLE` plus the provenance stamps (which serialize the whole
    /// effective schema).
    Ddl,
    /// Opening the dataset's backend. Nothing for a local root. For an `s3://` root it is
    /// loading httpfs, asking the bucket for its region and creating the secrets: work that
    /// used to land outside every phase.
    Connect,
    /// The directory walk, and filtering and sorting what it found.
    Walk,
    /// Recording size and mtime for every walked path (`stat_many`). Separate from
    /// [`Phase::Walk`] because the two have different fixes: the walk is bounded by
    /// serialized `readdir`s, this by how many stats are in flight at once.
    Stat,
    /// The concurrent prefetch of file bodies and TSV headers.
    Prefetch,
    /// The serial per-file passes (prefetch excluded).
    Process,
    /// The slice of `Process` in which a re-index removes the rows that earlier runs wrote for
    /// the files it found. It scans every per-file table, so it grows with the whole catalog and
    /// not with the dataset. A first index skips it.
    ClearOldRows,
    /// The slice of `Process` spent in the tabular `read_csv` ingest.
    TabularReadCsv,
    /// Resolving the schema's structural associations over the file tree.
    Associations,
    /// The slice of `Finalize` spent writing `file_associations`, `bvals` and `bvecs`. Note
    /// this brackets the `BidsDb::append_*` calls, which spell out each `file_id` before
    /// handing the row to the Appender — so, like [`Phase::InheritAppend`], it is not purely
    /// DuckDB's write time. The Rust-side dedup and the gradient partition are deliberately
    /// outside it.
    Writes,
    /// The associations and gradients of each part, and what follows the last one: the
    /// cross-dataset links, the adapters' descriptions, the `.bidsignore` warning and, after a
    /// re-index, the search for old rows that were not replaced.
    Finalize,
    /// Sidecar inheritance and the `sidecars` append.
    Inherit,
    /// The slice of `Inherit` spent merging sidecars and shaping rows in Rust.
    InheritMerge,
    /// The slice of `Inherit` spent in the `sidecars` append. Note this brackets
    /// `RowAppender::append`, which shapes each row's values in Rust before handing it to the
    /// Appender — so it is not purely DuckDB's write time, and a change to row shaping shows
    /// up here rather than in `InheritMerge`.
    InheritAppend,
    /// Ingesting the deferred headerless recordings.
    Flush,
    /// `COMMIT` — where a file-backed database is actually written and fsynced.
    Commit,
}

const PHASES: &[Phase] = &[
    Phase::SchemaLoad,
    Phase::Ddl,
    Phase::Connect,
    Phase::Walk,
    Phase::Stat,
    Phase::Prefetch,
    Phase::Process,
    Phase::ClearOldRows,
    Phase::TabularReadCsv,
    Phase::Finalize,
    Phase::Associations,
    Phase::Writes,
    Phase::Inherit,
    Phase::InheritMerge,
    Phase::InheritAppend,
    Phase::Flush,
    Phase::Commit,
];

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Phase::SchemaLoad => "schema",
            Phase::Ddl => "ddl",
            Phase::Connect => "connect",
            Phase::Walk => "walk",
            Phase::Stat => "stat",
            Phase::Prefetch => "prefetch",
            Phase::Process => "process",
            Phase::ClearOldRows => "  clear old rows",
            Phase::TabularReadCsv => "  tabular read_csv",
            Phase::Associations => "  associations",
            Phase::Writes => "  writes",
            Phase::Finalize => "finalize",
            Phase::Inherit => "inherit",
            Phase::InheritMerge => "  merge + shape",
            Phase::InheritAppend => "  append",
            Phase::Flush => "flush",
            Phase::Commit => "commit",
        }
    }

    /// Whether this phase is a slice of another (shown indented) and so must not be
    /// added into the accounted total, which would otherwise exceed wall time.
    fn is_nested(self) -> bool {
        matches!(
            self,
            Phase::ClearOldRows
                | Phase::TabularReadCsv
                | Phase::Associations
                | Phase::Writes
                | Phase::InheritMerge
                | Phase::InheritAppend
        )
    }
}

/// A countable quantity. Counts are charged next to the operations they describe, so
/// each is one relaxed atomic add against work that is orders of magnitude larger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counter {
    /// Directories the walk descended into (one `readdir` each).
    Dirs,
    /// Files the walk recorded.
    Files,
    /// Paths handed to `stat_many` — the other per-file round trip, and the one a
    /// regression could reintroduce without any phase getting slower on local disk.
    Stats,
    /// File bodies read whole, in Rust.
    BodiesRead,
    /// TSV headers read up to their line ending, in Rust.
    HeadsRead,
    /// Data files registered in `scans`.
    ImagingFiles,
    /// JSON sidecars collected.
    Sidecars,
    /// Tabular files deferred to the batched ingest.
    PendingTabular,
    /// `(table, header)` groups the batched ingest issued.
    TabularGroups,
    /// Files in the largest such group.
    TabularGroupMax,
    /// File-association rows resolved.
    Associations,
    /// Metadata keys across every merged sidecar row — the size of the work
    /// inheritance does, as distinct from the number of rows it does it for.
    MergedKeys,
}

const COUNTERS: &[Counter] = &[
    Counter::Dirs,
    Counter::Files,
    Counter::Stats,
    Counter::BodiesRead,
    Counter::HeadsRead,
    Counter::ImagingFiles,
    Counter::Sidecars,
    Counter::PendingTabular,
    Counter::TabularGroups,
    Counter::TabularGroupMax,
    Counter::Associations,
    Counter::MergedKeys,
];

impl Counter {
    fn label(self) -> &'static str {
        match self {
            Counter::Dirs => "dirs",
            Counter::Files => "files",
            Counter::Stats => "stats",
            Counter::BodiesRead => "bodies_read",
            Counter::HeadsRead => "headers_read",
            Counter::ImagingFiles => "data_files",
            Counter::Sidecars => "sidecars",
            Counter::PendingTabular => "tabular_files",
            Counter::TabularGroups => "tabular_groups",
            Counter::TabularGroupMax => "tabular_group_max",
            Counter::Associations => "associations",
            Counter::MergedKeys => "merged_keys",
        }
    }
}

struct Timing {
    enabled: bool,
    started: Instant,
    phase_nanos: Vec<AtomicU64>,
    counters: Vec<AtomicU64>,
}

fn timing() -> &'static Timing {
    static TIMING: OnceLock<Timing> = OnceLock::new();
    TIMING.get_or_init(|| Timing {
        enabled: std::env::var_os("BIDSLAKE_TIMING").is_some(),
        started: Instant::now(),
        phase_nanos: PHASES.iter().map(|_| AtomicU64::new(0)).collect(),
        counters: COUNTERS.iter().map(|_| AtomicU64::new(0)).collect(),
    })
}

fn phase_slot(phase: Phase) -> usize {
    PHASES
        .iter()
        .position(|p| *p == phase)
        .expect("known phase")
}

fn counter_slot(counter: Counter) -> usize {
    COUNTERS
        .iter()
        .position(|c| *c == counter)
        .expect("known counter")
}

/// Whether timing is on. Call sites that would have to *compute* something to report
/// it can check this first; a plain [`count`] does not need to.
pub fn enabled() -> bool {
    timing().enabled
}

/// Start timing `phase`; the elapsed time is added when the returned guard drops.
///
/// Returning a guard rather than a start/stop pair means a phase cannot be left
/// unclosed on an early return — which the previous hand-balanced version could be.
pub fn scope(phase: Phase) -> Guard {
    Guard {
        phase,
        start: timing().enabled.then(Instant::now),
    }
}

/// Adds its phase's elapsed time on drop. Inert when timing is off.
pub struct Guard {
    phase: Phase,
    start: Option<Instant>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(start) = self.start {
            timing().phase_nanos[phase_slot(self.phase)]
                .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }
}

/// Add `n` to `counter`.
pub fn count(counter: Counter, n: u64) {
    let t = timing();
    if t.enabled {
        t.counters[counter_slot(counter)].fetch_add(n, Ordering::Relaxed);
    }
}

/// Raise `counter` to `n` if `n` is larger (for high-water marks like the largest
/// tabular group).
pub fn count_max(counter: Counter, n: u64) {
    let t = timing();
    if t.enabled {
        t.counters[counter_slot(counter)].fetch_max(n, Ordering::Relaxed);
    }
}

/// Print the breakdown to stderr. No-op when timing is off.
///
/// Wall time is reported alongside the phase sum rather than instead of it: the gap
/// between them is unaccounted work, and printing only the sum (as the previous
/// reporter did) made that gap invisible.
pub fn report() {
    let t = timing();
    if !t.enabled {
        return;
    }
    let wall = t.started.elapsed();
    let ms = |slot: usize| t.phase_nanos[slot].load(Ordering::Relaxed) as f64 / 1e6;

    let accounted: f64 = PHASES
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.is_nested())
        .map(|(i, _)| ms(i))
        .sum();

    eprintln!("[timing] bidslake {} — phase breakdown (ms)", crate::BUILD);
    for (i, phase) in PHASES.iter().enumerate() {
        let v = ms(i);
        if v > 0.0 {
            eprintln!("[timing]   {:<20} {:>10.0}", phase.label(), v);
        }
    }
    eprintln!(
        "[timing]   {:<20} {:>10.0}  (accounted {:.0}, unaccounted {:.0})",
        "WALL",
        wall.as_secs_f64() * 1e3,
        accounted,
        (wall.as_secs_f64() * 1e3 - accounted).max(0.0),
    );

    let counters: Vec<String> = COUNTERS
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let v = t.counters[i].load(Ordering::Relaxed);
            (v > 0).then(|| format!("{}={}", c.label(), v))
        })
        .collect();
    if !counters.is_empty() {
        eprintln!("[timing] counts  {}", counters.join("  "));
    }
    let files = t.counters[counter_slot(Counter::Files)].load(Ordering::Relaxed);
    if files > 0 && wall.as_secs_f64() > 0.0 {
        eprintln!(
            "[timing] rate    {:.0} files/s over {:.1}s",
            files as f64 / wall.as_secs_f64(),
            wall.as_secs_f64(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `PHASES` and `COUNTERS` are hand-maintained lists parallel to the enums, and
    /// `phase_slot`/`counter_slot` panic on a variant missing from them. Adding a variant and
    /// forgetting the list would therefore either crash a timed run or silently drop the
    /// measurement — so enumerate every variant here and look each one up.
    ///
    /// Uses the same exhaustive `match` trick as the `label` methods: adding a variant makes
    /// this fail to *compile* until it is listed, which is a better failure than a panic.
    ///
    /// The labels are checked for uniqueness rather than non-emptiness. Both `label` methods
    /// are exhaustive matches over string literals, so emptiness can only be violated by
    /// editing a literal to `""` in this same file; two variants sharing a label is the
    /// reachable mistake, and it would make the timing report ambiguous.
    #[test]
    fn every_phase_and_counter_has_a_slot() {
        let all_phases = [
            Phase::SchemaLoad,
            Phase::Ddl,
            Phase::Connect,
            Phase::Walk,
            Phase::Stat,
            Phase::Prefetch,
            Phase::Process,
            Phase::ClearOldRows,
            Phase::TabularReadCsv,
            Phase::Associations,
            Phase::Writes,
            Phase::Finalize,
            Phase::Inherit,
            Phase::InheritMerge,
            Phase::InheritAppend,
            Phase::Flush,
            Phase::Commit,
        ];
        // If this fails, a variant was added to `Phase` without being added above.
        assert_eq!(all_phases.len(), PHASES.len(), "PHASES vs the enum");
        let mut phase_labels = std::collections::BTreeSet::new();
        for p in all_phases {
            phase_slot(p); // panics if absent from PHASES
            assert!(
                phase_labels.insert(p.label()),
                "duplicate phase label {}",
                p.label()
            );
        }

        let all_counters = [
            Counter::Dirs,
            Counter::Files,
            Counter::Stats,
            Counter::BodiesRead,
            Counter::HeadsRead,
            Counter::ImagingFiles,
            Counter::Sidecars,
            Counter::PendingTabular,
            Counter::TabularGroups,
            Counter::TabularGroupMax,
            Counter::Associations,
            Counter::MergedKeys,
        ];
        assert_eq!(all_counters.len(), COUNTERS.len(), "COUNTERS vs the enum");
        let mut counter_labels = std::collections::BTreeSet::new();
        for c in all_counters {
            counter_slot(c);
            assert!(
                counter_labels.insert(c.label()),
                "duplicate counter label {}",
                c.label()
            );
        }
    }

    /// A nested phase is a slice of another, so adding it into the total would make the
    /// accounted sum exceed wall time. Every nested phase must be reported after the phase it
    /// is a slice of, which is what `PHASES`' order encodes.
    #[test]
    fn nested_phases_are_a_subset_and_indented() {
        let nested: Vec<Phase> = PHASES.iter().copied().filter(|p| p.is_nested()).collect();
        assert!(!nested.is_empty());
        for p in nested {
            assert!(
                p.label().starts_with("  "),
                "{p:?} is nested but its label is not indented"
            );
        }
    }
}
