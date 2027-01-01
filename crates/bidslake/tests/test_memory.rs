//! What an ingest holds in memory for each file of a dataset.
//!
//! A dataset can have millions of files, and what is kept for one of them until the end of the run
//! is multiplied by that. So a run works on one part of the dataset at a time
//! (`BidsParser::with_part_files`), and keeps little more than the path of every file. This test
//! fails when something new is kept, or when a part is not let go of.
//!
//! It counts what Rust allocates. DuckDB's memory is not in it.

use bidslake::bids::BidsParser;
use bidslake::db::BidsDb;
use bidslake::fs::{BidsFileSystem, FileStat};
use bidslake::schema::Schema;
use futures::future::BoxFuture;
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// The system's allocator, counting the bytes in use and the most there have been.
struct Counting;

static IN_USE: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is passed on to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let in_use = IN_USE.fetch_add(layout.size(), Relaxed) + layout.size();
        MOST.fetch_max(in_use, Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        IN_USE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A dataset that exists only as a list of names. Every `.json` in it says the same.
struct Names(Vec<PathBuf>);

impl Names {
    /// Subjects with eight files each: images, each with a sidecar.
    fn of(subjects: usize) -> Self {
        let files = (0..subjects).flat_map(|sub| {
            (0..8).map(move |n| {
                let (run, extension) = (n / 2, ["json", "nii.gz"][n % 2]);
                let image = format!("sub-{sub:05}_task-rest_run-{run}_desc-preproc_bold");
                PathBuf::from(format!("sub-{sub:05}/func/{image}.{extension}"))
            })
        });
        Self(files.collect())
    }
}

impl BidsFileSystem for Names {
    fn walk(&self, _: &[String], _: bool) -> BoxFuture<'_, anyhow::Result<Vec<PathBuf>>> {
        Box::pin(async { Ok(self.0.clone()) })
    }

    fn stat_many<'a>(
        &'a self,
        paths: &'a [PathBuf],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Option<FileStat>>>> {
        let stat = FileStat {
            size_bytes: 1,
            mtime_ns: 1,
        };
        Box::pin(async move { Ok(vec![Some(stat); paths.len()]) })
    }

    fn read_to_string(&self, path: &Path) -> BoxFuture<'_, anyhow::Result<String>> {
        let known = path.extension().is_some_and(|e| e == "json");
        Box::pin(async move {
            anyhow::ensure!(known, "no such file");
            let timing: Vec<f64> = (0..60).map(f64::from).collect();
            Ok(serde_json::json!({ "RepetitionTime": 2.0, "SliceTiming": timing }).to_string())
        })
    }

    fn read_first_line(
        &self,
        path: &Path,
        _: Option<FileStat>,
    ) -> BoxFuture<'_, anyhow::Result<String>> {
        self.read_to_string(path)
    }

    fn read_csv_source(&self, path: &Path) -> BoxFuture<'_, anyhow::Result<String>> {
        let source = path.display().to_string();
        Box::pin(async { Ok(source) })
    }

    fn root(&self) -> String {
        "file:///names".to_string()
    }
}

/// The most memory in use at once, beyond what there was before, while a dataset is indexed 200
/// files at a time.
async fn memory_to_index(subjects: usize) -> anyhow::Result<usize> {
    let schema = Schema::load(None)?;
    let db = BidsDb::new(":memory:")?;
    db.create_tables(&schema)?;
    let files = Names::of(subjects);
    let expected = files.0.len() as i64;

    let before = IN_USE.load(Relaxed);
    MOST.store(before, Relaxed);
    let mut parser = BidsParser::new(
        Box::new(files),
        Some("names".to_string()),
        schema,
        None,
        true,
        true,
    )
    .with_part_files(200);
    let txn = db.conn.unchecked_transaction()?;
    parser.parse(&db).await?;
    txn.commit()?;
    let most = MOST.load(Relaxed) - before;

    let registered: i64 = db
        .conn
        .query_row("SELECT count(*) FROM file_registry", [], |r| r.get(0))?;
    assert_eq!(registered, expected);
    Ok(most)
}

#[tokio::test]
async fn a_file_takes_little_memory_beyond_its_part() -> anyhow::Result<()> {
    // The first run also makes what is made once in the process.
    memory_to_index(10).await?;
    let (few, many) = (memory_to_index(100).await?, memory_to_index(500).await?);

    let per_file = (many.saturating_sub(few)) / (400 * 8);
    println!("{few} bytes for 100 subjects, {many} for 500: {per_file} more for each file");
    // 143 when this was written, and the same in every run.
    assert!(per_file < 200, "{per_file} bytes for each file");
    Ok(())
}
