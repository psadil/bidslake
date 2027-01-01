//! S3-backed [`BidsFileSystem`]: ingest a dataset straight from object storage, such as
//! OpenNeuro's public `s3://openneuro.org` bucket, anonymously or with AWS credentials.
//!
//! All of its I/O goes through DuckDB's **httpfs** extension: the object listings, the JSON
//! and TSV-header reads issued from Rust, and the tabular `read_csv`. There is no AWS SDK in
//! the build, so S3 ingest needs no cargo feature. httpfs is a loadable extension, installed
//! on first use, as is the `aws` extension for signed access. The first S3 ingest on a
//! machine therefore needs to reach DuckDB's extension repository.
//!
//! What keeps it fast, and its memory small:
//!
//! - **One flat listing for the names.** [`BidsFileSystem::walk`] is a single
//!   `glob('s3://bucket/prefix/**')`. With `s3_allow_recursive_globbing` off, httpfs pages
//!   through the prefix with `ListObjectsV2` rather than listing one directory level per
//!   request: 3 requests instead of 133 for ds000117. DuckDB holds about a kilobyte per object
//!   until the listing ends. For a dataset like HCP's, with millions of files of which few are
//!   read, that is the most memory an ingest from S3 needs at any time.
//! - **Further listings for the sizes.** [`BidsFileSystem::stat_many`] sends them side by side,
//!   each for up to 1,000 files whose paths begin alike. In the listing of the names, the sizes
//!   would take more than twice its memory.
//! - **Whole-object reads, fetched once.** Each read is one `read_blob` on a pooled
//!   connection, run on tokio's blocking pool, so `--read-concurrency` still caps how many
//!   are in flight. A single `read_text` over many files is never used, because httpfs reads
//!   such a list one file at a time. A TSV's header read fetches the whole object, and
//!   DuckDB's external file cache keeps it until the next part of the dataset is indexed. The
//!   tabular `read_csv` of that TSV then makes no request at all. Two kinds of file are fetched
//!   twice, because they are first checked in a DuckDB instance apart from the catalog's:
//!   recordings without a header, and the files of the ingestion schema's `matrix` engine.
//! - **The bucket's own region**, asked for once before anything else (see
//!   [`S3FileSystem::new`]). httpfs follows a wrong-region redirect by itself, but every new
//!   request session pays a round trip for it, and every file is a new session.
//!
//! Object keys are read literally: a key containing `*`, `[` or `\` names that object, not a
//! pattern. Only the listings are globs, and they run in a DuckDB instance of their own, whose
//! secret allows it.

use crate::fs::{BidsFileSystem, FileStat};
use anyhow::{Context as _, Result, bail};
use duckdb::arrow::array::AsArray as _;
use futures::future::BoxFuture;
use futures::stream::{StreamExt as _, TryStreamExt as _};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// The region to try first when the environment names none. The bucket corrects it (see
/// [`S3FileSystem::new`]). OpenNeuro's `openneuro.org` bucket is in us-east-1, so for the
/// common case the first guess is already right.
const FALLBACK_REGION: &str = "us-east-1";

/// A header read of an object larger than this waits for the other large ones (see
/// `S3FileSystem::read_first_line`).
const LARGE_OBJECT_BYTES: u64 = 16 * 1024 * 1024;

/// How many objects S3 names in one answer to a listing.
const LISTING_PAGE: usize = 1000;

/// The characters that have a meaning in a pattern. httpfs asks S3 for all keys that begin with what
/// comes before the first of them, and compares the rest itself.
const PATTERN_CHARS: [char; 3] = ['*', '[', '\\'];

/// Whether S3 requests are signed with AWS credentials or sent anonymously
/// (public buckets like OpenNeuro's). A named type instead of a bare `bool` so
/// call sites read `SigningMode::Anonymous` rather than an opaque `true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningMode {
    /// Sign requests with credentials from the AWS credential chain, through DuckDB's
    /// `aws` extension.
    Signed,
    /// Send unsigned (anonymous) requests: what public buckets allow.
    Anonymous,
}

impl SigningMode {
    /// Whether this is anonymous (unsigned) access.
    pub fn is_anonymous(self) -> bool {
        self == SigningMode::Anonymous
    }
}

/// How DuckDB has to be configured to open one S3 root's `s3://` URLs: what
/// [`configure_httpfs`] applies to a connection.
///
/// [`crate::bids::BidsParser::new`] takes one, so its read-preflight connection can sniff the
/// same files the write connection reads. Build it with [`S3FileSystem::httpfs`] rather than
/// by hand, so that neither connection can disagree with the backend about the region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Httpfs {
    /// The root every URL lies under, `s3://bucket/prefix/`. The secret is scoped to it, so
    /// connections can be configured for several roots at once.
    pub root: String,
    /// The bucket's region.
    pub region: String,
    /// Whether requests are signed or anonymous.
    pub signing: SigningMode,
}

/// Teach `conn` to open `s3://` URLs under `cfg.root` the way the backend reads them, so its
/// `read_csv` can open what [`BidsFileSystem::read_csv_source`] hands out.
///
/// This installs and loads httpfs, plus the `aws` extension for signed access. It then
/// creates a secret scoped to the root with `cfg`'s region and signing mode, path-style
/// addressing and literal keys.
///
/// Everything is a secret parameter rather than a `SET s3_*` setting, which DuckDB 2.0
/// deprecates. Path style is required for a dotted bucket name such as `openneuro.org`, whose
/// virtual-hosted host name does not match S3's TLS certificate. Literal keys mean that a key
/// containing `*`, `[` or `\` is read rather than expanded as a glob.
///
/// A secret created inside an open transaction is not visible to other connections until
/// that transaction commits. So call this on the connection that will run the `read_csv`.
///
/// httpfs is a loadable extension, so the first call on a machine needs network access to
/// install it.
pub fn configure_httpfs(conn: &duckdb::Connection, cfg: &S3Httpfs) -> Result<()> {
    load_extensions(conn, cfg.signing)?;
    create_secret(
        conn,
        &secret_name("conn", &cfg.root),
        &cfg.root,
        &cfg.region,
        cfg.signing,
        true,
    )
}

/// The S3 backend: a dataset under `s3://bucket/prefix`, read through DuckDB's httpfs.
///
/// Files are read on clones of the catalog's connection, so their reads share its DuckDB
/// instance: its secrets, its HTTP metadata cache and its external file cache. The tabular
/// `read_csv` reuses what the Rust-side reads already fetched for that reason. See the module
/// docs.
pub struct S3FileSystem {
    /// To read single objects, in the catalog's instance.
    objects: Connections,
    /// To list them, in an instance apart from it (see [`open_for_listing`]).
    listings: Connections,
    bucket: String,
    /// The key prefix, ending in `/` unless empty.
    prefix: String,
    /// The bucket's region: the one it named when [`S3FileSystem::new`] asked, otherwise the
    /// first guess.
    region: String,
    signing: SigningMode,
    /// A single permit, which header reads of objects over `LARGE_OBJECT_BYTES` take turns
    /// to hold.
    large_reads: tokio::sync::Semaphore,
}

/// Connections to one DuckDB instance, for requests that are sent side by side.
#[derive(Clone)]
struct Connections {
    /// Cloned for each further connection. Behind a mutex because a `duckdb::Connection` is
    /// `Send` but not `Sync`.
    template: Arc<Mutex<duckdb::Connection>>,
    /// Those that are idle, reused so a request does not pay for a new one.
    idle: Arc<Mutex<Vec<duckdb::Connection>>>,
}

impl Connections {
    fn new(template: duckdb::Connection) -> Self {
        Self {
            template: Arc::new(Mutex::new(template)),
            idle: Arc::default(),
        }
    }

    /// Run `f` on a connection that nothing else is using, on tokio's blocking pool, because
    /// DuckDB's calls block.
    async fn run<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&duckdb::Connection) -> Result<T> + Send + 'static,
    {
        let Self { template, idle } = self.clone();
        tokio::task::spawn_blocking(move || {
            let reused = idle.lock().unwrap_or_else(PoisonError::into_inner).pop();
            let conn = match reused {
                Some(conn) => conn,
                None => template
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .try_clone()
                    .context("clone an S3 connection")?,
            };
            let result = f(&conn);
            idle.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(conn);
            result
        })
        .await
        .context("join an S3 request task")?
    }
}

impl S3FileSystem {
    /// Open `s3://bucket/prefix` for reading through `conn`'s DuckDB instance.
    ///
    /// **Region.** The region is the bucket's own. `AWS_REGION`, `AWS_DEFAULT_REGION` or
    /// us-east-1 is only the first guess. Next comes one anonymous HEAD through httpfs, sent
    /// from a scratch in-memory instance with DuckDB's HTTP log on. If the guess is wrong, S3
    /// answers 301 and names the bucket's region in `x-amz-bucket-region`.
    ///
    /// S3 names the region even to a request it refuses, so the probe needs no credentials
    /// and works on private buckets. If the probe learns nothing, the guess stands. The probe
    /// uses a scratch instance so that the catalog's own logging state is never touched.
    ///
    /// **Signing.** `signing` decides how every read is sent: anonymously, as public buckets
    /// allow, or signed with credentials from the AWS chain (environment, `~/.aws`, SSO,
    /// instance role) through DuckDB's `aws` extension. When the chain finds no credentials,
    /// the error comes from here rather than from the middle of an ingest.
    ///
    /// **Shared instance state.** This also creates a secret scoped to the root and turns on
    /// the instance's HTTP metadata cache (see [`BidsFileSystem::read_first_line`]). Both are
    /// instance-wide. The cache stays on for the rest of the instance's life, so it applies to
    /// anything else that instance reads.
    ///
    /// A prefix containing `*`, `[` or `\` is refused: the listing is a glob over the prefix,
    /// and those characters would make it a pattern.
    pub async fn new(
        conn: &duckdb::Connection,
        bucket: &str,
        prefix: &str,
        signing: SigningMode,
    ) -> Result<Self> {
        if bucket.is_empty() {
            bail!("an s3:// URI has to name a bucket: s3://bucket/prefix");
        }
        let prefix = if !prefix.is_empty() && !prefix.ends_with('/') {
            format!("{prefix}/")
        } else {
            prefix.to_string()
        };
        if prefix.contains(PATTERN_CHARS) {
            bail!(
                "s3://{bucket}/{prefix}: an S3 prefix containing `*`, `[` or `\\` is not \
                 supported, because the listing would read it as a glob pattern"
            );
        }
        let root = format!("s3://{bucket}/{prefix}");
        let template = conn.try_clone().context("clone the catalog connection")?;
        let (setup_bucket, setup_prefix) = (bucket.to_string(), prefix.clone());
        let (template, listing, region) = tokio::task::spawn_blocking(move || -> Result<_> {
            load_extensions(&template, signing)?;
            let guess = region_guess();
            let region = probe_region(&setup_bucket, &setup_prefix, &guess).unwrap_or(guess);
            create_secret(
                &template,
                &secret_name("read", &root),
                &root,
                &region,
                signing,
                true,
            )?;
            template
                .execute_batch("SET GLOBAL enable_http_metadata_cache = true;")
                .context("enable httpfs's HTTP metadata cache")?;
            let listing = open_for_listing(&root, &region, signing)
                .context("open a DuckDB instance to list S3 objects with")?;
            Ok((template, listing, region))
        })
        .await
        .context("join the S3 setup task")??;

        Ok(Self {
            objects: Connections::new(template),
            listings: Connections::new(listing),
            bucket: bucket.to_string(),
            prefix,
            region,
            signing,
            large_reads: tokio::sync::Semaphore::new(1),
        })
    }

    /// The bucket's region, as resolved by [`S3FileSystem::new`].
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Whether reads are signed or anonymous.
    pub fn signing(&self) -> SigningMode {
        self.signing
    }

    /// What a connection that runs `read_csv` over this backend's URLs needs: pass it to
    /// [`configure_httpfs`] for the write connection, and to
    /// [`crate::bids::BidsParser::new`] for the read-preflight one.
    pub fn httpfs(&self) -> S3Httpfs {
        S3Httpfs {
            root: self.root(),
            region: self.region.clone(),
            signing: self.signing,
        }
    }

    fn url(&self, path: &Path) -> String {
        format!(
            "s3://{}/{}{}",
            self.bucket,
            self.prefix,
            path.to_string_lossy()
        )
    }

    /// Size and mtime of the files under the root that `pattern` matches, by their paths.
    async fn sizes(&self, pattern: String) -> Result<Vec<(String, FileStat)>> {
        let root = self.root();
        self.listings
            .run(move |conn| {
                list_sizes(conn, &root, &pattern)
                    .with_context(|| format!("list the sizes of {root}{pattern}"))
            })
            .await
    }
}

impl BidsFileSystem for S3FileSystem {
    // The parser applies `.bidsignore` for S3 roots, because the object listing does not
    // consult it. A pseudo-file directory (`.ds/`, `.ome.zarr/`) is listed as the objects
    // inside it, not as one file (see docs/adr/0003).
    fn walk(
        &self,
        _pseudo_exts: &[String],
        _apply_bidsignore: bool,
    ) -> BoxFuture<'_, Result<Vec<PathBuf>>> {
        let root = self.root();
        Box::pin(async move {
            let listed = root.clone();
            let files = self
                .listings
                .run(move |conn| list_files(conn, &listed))
                .await
                .with_context(|| match self.signing {
                    // Credentials that work but lack S3 permissions get a 403 here, even on
                    // a public bucket that would answer an anonymous request.
                    SigningMode::Signed => format!(
                        "list {root} with AWS credentials (pass --no-sign-request to read a \
                         public bucket anonymously)"
                    ),
                    SigningMode::Anonymous => format!("list {root}"),
                })?;
            if files.is_empty() {
                bail!("there are no files under {root}");
            }
            Ok(files)
        })
    }

    fn stat_many<'a>(
        &'a self,
        paths: &'a [PathBuf],
    ) -> BoxFuture<'a, Result<Vec<Option<FileStat>>>> {
        Box::pin(async move {
            let mut stats = vec![None; paths.len()];
            // With their places in `paths`. A path that is not UTF-8 is none of S3's.
            let mut files: Vec<(&str, usize)> = paths
                .iter()
                .enumerate()
                .filter_map(|(i, path)| Some((path.to_str()?, i)))
                .collect();
            files.sort_unstable();

            let patterns = size_listings(&files, LISTING_PAGE);
            let listings: Vec<_> = patterns.into_iter().map(|p| self.sizes(p)).collect();
            let mut answers =
                futures::stream::iter(listings).buffer_unordered(crate::fs::stat_concurrency());
            while let Some(answer) = answers.try_next().await? {
                for (file, stat) in answer {
                    if let Ok(at) = files.binary_search_by_key(&file.as_str(), |&(file, _)| file) {
                        stats[files[at].1] = Some(stat);
                    }
                }
            }
            Ok(stats)
        })
    }

    fn read_to_string(&self, path: &Path) -> BoxFuture<'_, Result<String>> {
        let url = self.url(path);
        Box::pin(async move {
            // Forced to fetch the whole object, httpfs sends one GET. It would otherwise ask for
            // the size first, with a HEAD.
            let source = format!(
                "[{{'filename': {}, 'force_full_download': true}}]",
                sql_string(&url)
            );
            let bytes = self
                .objects
                .run(move |conn| read_object(conn, &source, |bytes| bytes))
                .await
                .with_context(|| format!("read {url}"))?;
            String::from_utf8(bytes).with_context(|| format!("{url} is not valid UTF-8"))
        })
    }

    /// The whole object is fetched, because httpfs has no ranged read of a chosen length. It
    /// costs nothing extra: the tabular `read_csv` needs the object's size and that body
    /// anyway. The HTTP metadata cache holds the one and the external file cache the other, so
    /// that later read makes no request.
    ///
    /// With `stat`, httpfs asks only for the contents, 2 MiB at a time. Without it, it first asks
    /// for the size and the time. An object that was replaced after they were listed is read as if
    /// it still had that size: the end of a longer one is missing, and the read of a shorter one
    /// fails.
    ///
    /// The fetched body is held in memory until its first line is copied. Objects over 16 MiB, and
    /// those of unknown size, therefore take turns, so `--read-concurrency` large TSVs cannot all
    /// be in memory at once.
    fn read_first_line(
        &self,
        path: &Path,
        stat: Option<FileStat>,
    ) -> BoxFuture<'_, Result<String>> {
        let url = self.url(path);
        Box::pin(async move {
            let source = match stat {
                Some(stat) => format!("[{}]", with_stat(&url, stat)),
                None => sql_string(&url),
            };
            let _turn = if stat.is_none_or(|stat| stat.size_bytes > LARGE_OBJECT_BYTES) {
                Some(self.large_reads.acquire().await?)
            } else {
                None
            };
            let line = self
                .objects
                .run(move |conn| read_object(conn, &source, first_line))
                .await
                .with_context(|| format!("read {url}"))?;
            Ok(String::from_utf8_lossy(&line).into_owned())
        })
    }

    fn read_csv_source(&self, path: &Path) -> BoxFuture<'_, Result<String>> {
        // httpfs opens `s3://` URLs itself (see `configure_httpfs`), so `read_csv` gets the
        // URL. Nothing is downloaded here.
        let url = self.url(path);
        Box::pin(async move { Ok(url) })
    }

    fn root(&self) -> String {
        format!("s3://{}/{}", self.bucket, self.prefix)
    }
}

/// The listings that say how large `files` are, each as a pattern relative to the root. `files` is
/// sorted and has none twice. What else is said of a file does not matter here.
fn size_listings<T: Copy>(files: &[(&str, T)], page: usize) -> Vec<String> {
    // If all files of a listing are in a folder like `size=6`, DuckDB takes that for a column of
    // theirs, which replaces the one of `read_blob` with this name. The query then fails. The
    // listing of all files is safe, unless the dataset has no file outside such a folder.
    if files.iter().any(|(file, _)| is_below_a_column(file)) {
        return vec!["**".to_string()];
    }
    let mut patterns = Vec::new();
    divide(files, page, &mut patterns);
    patterns
}

/// Whether the name of `file`, or of a folder above it, is that of a column that [`list_sizes`] asks
/// for, followed by `=`.
fn is_below_a_column(file: &str) -> bool {
    file.split(['/', '\\'])
        .filter_map(|folder| folder.split_once('='))
        .any(|(name, _)| {
            let is_name = |column: &&str| name.eq_ignore_ascii_case(column);
            ["filename", "size", "last_modified"].iter().any(is_name)
        })
}

/// Divide the question for the sizes of `files` into listings that can be sent side by side, and
/// add them to `patterns`.
///
/// A listing has every file whose path begins with some text, `page` of them at a time, and its
/// pages come one after the other. So files that begin alike are divided by the letter that comes
/// next, until they fit on a page. That works for a few folders with many files as for many with
/// few. Only after a character that has a meaning in a pattern it does not: each listing would go
/// through all files that begin with what is before it.
fn divide<T: Copy>(files: &[(&str, T)], page: usize, patterns: &mut Vec<String>) {
    let ([(first, _), ..], [.., (last, _)]) = (files, files) else {
        return;
    };
    // What the first and the last begin with, all of them do, because they are sorted.
    let start = common_start(first, last);
    if files.len() > page && !start.contains(PATTERN_CHARS) {
        let next_letter = |file: &str| file[start.len()..].chars().next();
        for group in files.chunk_by(|a, b| next_letter(a.0) == next_letter(b.0)) {
            divide(group, page, patterns);
        }
        return;
    }
    // With `*` in their place, other files can match as well.
    let literal = start.replace(PATTERN_CHARS, "*");
    let folder = start.rfind('/').map_or(0, |slash| slash + 1);
    if folder == start.len() {
        patterns.push(format!("{literal}**"));
        return;
    }
    // A `*` does not go beyond the name of one file or folder.
    let has_folder = |file: &(&str, T)| file.0[folder..].contains('/');
    let (below, own): (Vec<_>, Vec<_>) = files.iter().copied().partition(has_folder);
    if own.is_empty() {
        patterns.push(format!("{literal}*/**"));
    } else if below.is_empty() {
        patterns.push(format!("{literal}*"));
    } else {
        divide(&own, page, patterns);
        divide(&below, page, patterns);
    }
}

/// The text that both `a` and `b` begin with.
fn common_start<'a>(a: &'a str, b: &str) -> &'a str {
    let mut letters = a.char_indices().zip(b.chars());
    let end = match letters.find(|((_, a), b)| a != b) {
        Some(((at, _), _)) => at,
        None => a.len().min(b.len()),
    };
    &a[..end]
}

/// The path of every file under `root`, relative to it, from one flat listing.
///
/// The result is read while the listing goes on. All of it would be one more copy of the names.
///
/// The pattern is a parameter, here and in [`list_sizes`], so that the listing starts only once.
/// DuckDB sends its first request when it plans the query. With the pattern in the text, that would
/// happen when the statement is prepared, and again when it runs.
fn list_files(conn: &duckdb::Connection, root: &str) -> Result<Vec<PathBuf>> {
    let mut stmt = conn.prepare("SELECT file FROM glob(?)")?;
    let mut files = Vec::new();
    for batch in stmt.stream_arrow([format!("{root}**")])? {
        let batch = batch?;
        let urls = batch
            .column(0)
            .as_string_opt::<i32>()
            .context("the names in a listing are not text")?;
        for url in urls.iter().flatten() {
            let Some(file) = url.strip_prefix(root) else {
                bail!("the listing of {root} returned {url}, which is outside it");
            };
            // A key ending in `/` is a directory placeholder, not a file.
            if !file.is_empty() && !file.ends_with('/') {
                files.push(PathBuf::from(file));
            }
        }
    }
    Ok(files)
}

/// Size and mtime of each object under `root` that `pattern` matches, by its path relative to it.
///
/// Neither takes a request for each object: the listing has both. Only an empty object is asked for
/// as well, because httpfs does not trust a size of 0.
fn list_sizes(
    conn: &duckdb::Connection,
    root: &str,
    pattern: &str,
) -> Result<Vec<(String, FileStat)>> {
    let mut stmt =
        conn.prepare("SELECT filename, size, epoch_ns(last_modified) FROM read_blob(?)")?;
    let rows = stmt.query_map([format!("{root}{pattern}")], |row| {
        let url: String = row.get(0)?;
        let (size, mtime_ns): (Option<i64>, Option<i64>) = (row.get(1)?, row.get(2)?);
        Ok((url, size, mtime_ns))
    })?;
    let mut sizes = Vec::new();
    for row in rows {
        let (url, size, mtime_ns) = row?;
        if let (Some(file), Some(size), Some(mtime_ns)) = (url.strip_prefix(root), size, mtime_ns)
            && let Ok(size_bytes) = u64::try_from(size)
        {
            let stat = FileStat {
                size_bytes,
                mtime_ns,
            };
            sizes.push((file.to_string(), stat));
        }
    }
    Ok(sizes)
}

/// The object at `url`, for the list of files that `read_blob` or `read_csv` is given, with what
/// httpfs would otherwise send a HEAD for. It takes the three facts only together. The listings have
/// no ETag, and an empty one is not checked.
pub(crate) fn with_stat(url: &str, stat: FileStat) -> String {
    format!(
        "{{'filename': {url}, 'file_size': {size}, 'last_modified': make_timestamp({time}), \
         'etag': ''}}",
        url = sql_string(url),
        size = stat.size_bytes,
        time = stat.mtime_ns / 1000,
    )
}

/// What `part` takes of the object that `source` tells `read_blob` to read.
///
/// DuckDB fetches the whole object either way. `part` only bounds what is copied out of its
/// result, which is why it is given the borrowed blob.
fn read_object(
    conn: &duckdb::Connection,
    source: &str,
    part: fn(&[u8]) -> &[u8],
) -> Result<Vec<u8>> {
    let sql = format!("SELECT content FROM read_blob({source})");
    let bytes = conn.query_row(
        &sql,
        [],
        |row| Ok(part(row.get_ref(0)?.as_blob()?).to_vec()),
    )?;
    Ok(bytes)
}

/// The first line of `bytes`, without its line ending.
fn first_line(bytes: &[u8]) -> &[u8] {
    let mut lines = bytes.split(|byte| matches!(byte, b'\n' | b'\r'));
    lines.next().unwrap_or_default()
}

/// A connection to a new DuckDB instance that can list what is under `root`.
///
/// Listings have an instance of their own, because a secret decides whether a URL may be a
/// pattern, and DuckDB takes the one whose scope matches most of the URL. The secret by which
/// keys are read literally would also be the one for a listing of any folder under the root.
/// Nor does the catalog's instance then keep what a listing says of every object, in case it is
/// read.
fn open_for_listing(root: &str, region: &str, signing: SigningMode) -> Result<duckdb::Connection> {
    let conn = duckdb::Connection::open_in_memory()?;
    load_extensions(&conn, signing)?;
    create_secret(
        &conn,
        &secret_name("list", root),
        root,
        region,
        signing,
        false,
    )?;
    // The recursive strategy lists one directory level per request. The flat one pages through
    // the whole prefix. And a listing has nothing to compute, so it needs no threads of its own.
    conn.execute_batch(
        "SET GLOBAL s3_allow_recursive_globbing = false; \
         SET GLOBAL enable_external_file_cache = false; \
         SET GLOBAL threads = 1;",
    )?;
    Ok(conn)
}

/// Install and load httpfs on `conn`, plus the `aws` extension for signed access.
fn load_extensions(conn: &duckdb::Connection, signing: SigningMode) -> Result<()> {
    conn.execute_batch("INSTALL httpfs; LOAD httpfs;")
        .context("install/load the DuckDB httpfs extension")?;
    if signing == SigningMode::Signed {
        conn.execute_batch("INSTALL aws; LOAD aws;")
            .context("install/load the DuckDB aws extension, which signed S3 access needs")?;
    }
    Ok(())
}

/// Create (or replace) the S3 secret `name` on `conn`'s instance, scoped to `scope`.
///
/// `literal_keys` sets `URL_COMPATIBILITY_MODE`, under which httpfs reads a URL as the key
/// it names rather than as a glob pattern.
fn create_secret(
    conn: &duckdb::Connection,
    name: &str,
    scope: &str,
    region: &str,
    signing: SigningMode,
    literal_keys: bool,
) -> Result<()> {
    let provider = match signing {
        // Empty credentials make every request unsigned.
        SigningMode::Anonymous => "PROVIDER config, KEY_ID '', SECRET ''",
        SigningMode::Signed => "PROVIDER credential_chain",
    };
    let sql = format!(
        "CREATE OR REPLACE SECRET {name} (TYPE S3, {provider}, REGION {region}, \
         URL_STYLE 'path', USE_SSL true, URL_COMPATIBILITY_MODE {literal_keys}, SCOPE {scope});",
        region = sql_string(region),
        scope = sql_string(scope),
    );
    conn.execute_batch(&sql).with_context(|| match signing {
        SigningMode::Signed => {
            format!("create S3 secret {name} with credentials from the AWS credential chain")
        }
        SigningMode::Anonymous => format!("create S3 secret {name}"),
    })
}

/// A secret name of `kind` that is unique to `root`. Backends for two roots can then share
/// one instance without replacing each other's secrets, and a second backend for the same
/// root replaces the first one's secrets instead of piling up beside them.
fn secret_name(kind: &str, root: &str) -> String {
    let mut hasher = DefaultHasher::new();
    root.hash(&mut hasher);
    format!("bidslake_s3_{kind}_{:016x}", hasher.finish())
}

/// The region to try first: `AWS_REGION`, then `AWS_DEFAULT_REGION`, then us-east-1.
fn region_guess() -> String {
    ["AWS_REGION", "AWS_DEFAULT_REGION"]
        .iter()
        .find_map(|var| std::env::var(var).ok().filter(|r| !r.trim().is_empty()))
        .unwrap_or_else(|| FALLBACK_REGION.to_string())
}

/// The region S3 names for `bucket` in answer to one anonymous request. `None` when the answer
/// names none: unless the request failed outright, `guess` was already right.
///
/// The request is a HEAD of `<prefix>dataset_description.json`. It does not matter whether
/// that object exists or whether the bucket lets an anonymous caller see it. Sent to the
/// wrong region, S3 answers 301 with `x-amz-bucket-region`, and httpfs then retries in the
/// named region by itself. DuckDB's HTTP log keeps that 301 either way.
///
/// The probe uses a scratch instance, so the catalog's logging state is never touched. It is
/// anonymous, so it needs no credentials. Any failure here only means the guess stands.
/// Whatever is actually wrong (no network, no such bucket) is reported by the listing, with
/// a better error than a probe could give.
fn probe_region(bucket: &str, prefix: &str, guess: &str) -> Option<String> {
    let probe = duckdb::Connection::open_in_memory().ok()?;
    probe
        .execute_batch("LOAD httpfs; CALL enable_logging('HTTP', storage = 'memory');")
        .ok()?;
    let url = format!("s3://{bucket}/{prefix}dataset_description.json");
    create_secret(
        &probe,
        "bidslake_s3_probe",
        &url,
        guess,
        SigningMode::Anonymous,
        true,
    )
    .ok()?;
    // Only the logged responses matter, not whether the read succeeded.
    let _ = probe.query_row(
        &format!("SELECT size FROM read_blob({})", sql_string(&url)),
        [],
        |_| Ok(()),
    );
    probe
        .query_row(
            "SELECT response.headers['x-amz-bucket-region'] FROM duckdb_logs_parsed('HTTP') \
             WHERE response.headers['x-amz-bucket-region'] IS NOT NULL \
             ORDER BY request.start_time LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .filter(|region| is_region_name(region))
}

/// Whether `s` looks like an AWS region name (`us-east-1`, `eu-west-2`, `us-gov-west-1`).
/// A header value goes into SQL only after this check.
fn is_region_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `s` as a SQL string literal.
fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rstest::rstest;

    #[test]
    fn sql_string_escapes_quotes() {
        assert_eq!(sql_string("s3://b/it's.json"), "'s3://b/it''s.json'");
    }

    /// The patterns that [`divide`] makes of `files`.
    fn patterns(files: &[impl AsRef<str>], page: usize) -> Vec<String> {
        let mut files: Vec<(&str, ())> = files.iter().map(|file| (file.as_ref(), ())).collect();
        files.sort_unstable();
        size_listings(&files, page)
    }

    #[test]
    fn a_small_dataset_takes_one_listing() {
        let files = ["README", "sub-01/anat/T1w.nii", "sub-02/anat/T1w.nii"];
        assert_eq!(patterns(&files, 3), ["**"]);
        assert!(patterns(&[""; 0], 3).is_empty());
    }

    /// Paths that begin alike are divided by the letter that comes next, until no more than a page
    /// of them is left. A file and a folder that begin alike take a listing each, because a `*` ends
    /// at the next `/`.
    #[test]
    fn a_large_dataset_is_listed_by_how_its_paths_begin() {
        let files = [
            "README",
            "sub-01/anat/T1w.json",
            "sub-01/anat/T1w.nii",
            "sub-01/func/bold.json",
            "sub-01/func/bold.nii",
            "sub-02.html",
            "sub-02/anat/T1w.nii",
            "sub-02/func/bold.nii",
        ];
        assert_eq!(
            patterns(&files, 3),
            [
                "README*",
                "sub-01/anat/T1w.*",
                "sub-01/func/bold.*",
                "sub-02.html*",
                "sub-02/**",
            ]
        );
    }

    /// Neither a request for each file of a folder with many, nor one page after the other.
    #[test]
    fn a_folder_with_many_files_of_its_own_is_divided() {
        let files: Vec<String> = (0..100).map(|i| format!("reports/{i:02}.html")).collect();
        let patterns = patterns(&files, 10);
        assert_eq!(patterns.len(), 10);
        assert_eq!(patterns[3], "reports/3*");
    }

    /// S3 is asked for all keys that begin with `data/scan`, whatever the rest of a pattern is.
    #[test]
    fn files_are_not_divided_by_what_comes_after_a_bracket() {
        let files: Vec<String> = (0..100).map(|i| format!("data/scan[{i:02}].dcm")).collect();
        assert_eq!(patterns(&files, 10), ["data/scan**"]);
    }

    #[test]
    fn a_folder_called_like_a_column_is_not_listed_by_itself() {
        let files = |folder| {
            [
                "README".to_string(),
                format!("{folder}/a.nii"),
                format!("{folder}/b.nii"),
            ]
        };
        for column in ["size=6", "x/Last_Modified=2020", "filename=a/sub-01"] {
            assert_eq!(patterns(&files(column), 1), ["**"], "{column}");
        }
        for other in ["kernel=6", "size-6", "my_size=6"] {
            assert_eq!(patterns(&files(other), 1).len(), 3, "{other}");
        }
    }

    /// Whether httpfs finds `file` with `pattern`. It compares the two folder by folder. A `*`
    /// stands for any part of a name, and `**` at the end for everything from there on.
    fn finds(pattern: &str, file: &str) -> bool {
        fn is_named(name: &str, pattern: &str) -> bool {
            let Some((start, rest)) = pattern.split_once('*') else {
                return name == pattern;
            };
            name.strip_prefix(start).is_some_and(|name| {
                let ends = name.char_indices().map(|(at, _)| at).chain([name.len()]);
                ends.into_iter().any(|at| is_named(&name[at..], rest))
            })
        }
        let mut names = file.split('/').filter(|name| !name.is_empty());
        for pattern in pattern.split('/').filter(|pattern| !pattern.is_empty()) {
            match names.next() {
                Some(_) if pattern == "**" => return true,
                Some(name) if is_named(name, pattern) => {}
                _ => return false,
            }
        }
        names.next().is_none()
    }

    proptest! {
        /// Every file is in one of the listings, whatever its name has in it. A file that is in
        /// none would silently have no size.
        #[test]
        fn no_file_is_left_out_of_the_listings(
            files in proptest::collection::btree_set(r"([ab*?\[\\é]{1,2}/{1,2}){0,3}[ab*?\[\\é]{1,3}", 0..40),
            page in 1..6_usize,
        ) {
            let files: Vec<String> = files.into_iter().collect();
            let patterns = patterns(&files, page);
            for file in &files {
                prop_assert!(patterns.iter().any(|p| finds(p, file)), "{file}: {patterns:?}");
            }
        }

        /// No listing goes on to a second page, where the names are like those of a dataset.
        #[test]
        fn a_listing_has_one_page(
            files in proptest::collection::btree_set("(sub-[0-9]{2}/){0,1}((anat|func)/){0,1}[a-c]{2}[.](nii|json)", 0..60),
            page in 1..9_usize,
        ) {
            let files: Vec<String> = files.into_iter().collect();
            for pattern in patterns(&files, page) {
                let start = pattern.split('*').next().unwrap();
                let listed = files.iter().filter(|file| file.starts_with(start)).count();
                prop_assert!(listed <= page, "{pattern}: {listed} files");
            }
        }
    }

    #[test]
    fn region_names_are_checked_before_reaching_sql() {
        for ok in ["us-east-1", "eu-west-2", "us-gov-west-1", "ap-southeast-3"] {
            assert!(is_region_name(ok), "{ok}");
        }
        for bad in ["", "us-east-1'; --", "US-EAST-1", "us east 1"] {
            assert!(!is_region_name(bad), "{bad}");
        }
    }

    #[test]
    fn secret_names_are_per_root_and_stable() {
        let a = secret_name("read", "s3://openneuro.org/ds000001/");
        assert_eq!(a, secret_name("read", "s3://openneuro.org/ds000001/"));
        assert_ne!(a, secret_name("read", "s3://openneuro.org/ds000117/"));
        assert_ne!(a, secret_name("list", "s3://openneuro.org/ds000001/"));
        // A plain identifier, so it needs no quoting in `CREATE SECRET`.
        assert!(a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    }

    /// Refused before anything touches DuckDB or the network.
    #[tokio::test]
    async fn rejects_a_glob_prefix_and_a_missing_bucket() {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        for prefix in ["ds*", "ds[1]", "a\\b"] {
            let err = S3FileSystem::new(&conn, "bucket", prefix, SigningMode::Anonymous)
                .await
                .err()
                .unwrap_or_else(|| panic!("prefix {prefix:?} was accepted"));
            assert!(err.to_string().contains("glob"), "{err}");
        }
        assert!(
            S3FileSystem::new(&conn, "", "ds000001", SigningMode::Anonymous)
                .await
                .is_err()
        );
    }

    #[rstest]
    #[case(b"a\tb\n1\t2\n")]
    #[case(b"a\tb\r\n1\t2\r\n")]
    #[case(b"a\tb\r1\t2\r")]
    #[case(b"a\tb")]
    fn a_line_stops_at_any_line_ending(#[case] object: &[u8]) {
        assert_eq!(first_line(object), b"a\tb");
    }
}
