//! S3-backed [`BidsFileSystem`]: ingest a dataset straight from object storage, such as
//! OpenNeuro's public `s3://openneuro.org` bucket, anonymously or with AWS credentials.
//!
//! All of its I/O goes through DuckDB's **httpfs** extension: the object listing, the JSON
//! and TSV-header reads issued from Rust, and the tabular `read_csv`. There is no AWS SDK in
//! the build, so S3 ingest needs no cargo feature. httpfs is a loadable extension, installed
//! on first use, as is the `aws` extension for signed access. The first S3 ingest on a
//! machine therefore needs to reach DuckDB's extension repository.
//!
//! Four things make it fast:
//!
//! - **One flat listing.** [`BidsFileSystem::walk`] is a single
//!   `read_blob('s3://bucket/prefix/**')` that projects only `filename`, `size` and
//!   `last_modified`. httpfs answers that from `ListObjectsV2` pages, with no request per
//!   object. With `s3_allow_recursive_globbing` off it pages through the prefix rather than
//!   listing one directory level per request: 3 requests instead of 133 for ds000117. The
//!   listing also fills the stat cache, so [`BidsFileSystem::stat_many`] costs nothing.
//! - **The HTTP metadata cache.** It is on for the whole DuckDB instance. It keeps the size
//!   and ETag the listing reported for every object, so each later read is one GET with no
//!   HEAD before it.
//! - **Whole-object reads, fetched once.** Each read is one `read_blob` on a pooled
//!   connection, run on tokio's blocking pool, so `--read-concurrency` still caps how many
//!   are in flight. A single `read_text` over many files is never used, because httpfs reads
//!   such a list one file at a time. A TSV's header read fetches the whole object, and
//!   DuckDB's external file cache keeps it. The tabular `read_csv` of that TSV then makes no
//!   request at all.
//! - **The bucket's own region**, asked for once before anything else (see
//!   [`S3FileSystem::new`]). httpfs follows a wrong-region redirect by itself, but every new
//!   request session pays a round trip for it, and every file is a new session.
//!
//! Object keys are read literally: a key containing `*`, `[` or `\` names that object, not a
//! pattern. The listing is the only glob, and it resolves a secret of its own that allows it.

use crate::fs::{BidsFileSystem, FileStat};
use anyhow::{Context as _, Result, anyhow, bail};
use futures::future::BoxFuture;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// The region to try first when the environment names none. The bucket corrects it (see
/// [`S3FileSystem::new`]). OpenNeuro's `openneuro.org` bucket is in us-east-1, so for the
/// common case the first guess is already right.
const FALLBACK_REGION: &str = "us-east-1";

/// A header read of an object larger than this waits for the other large ones (see
/// `S3FileSystem::read_head`).
const LARGE_OBJECT_BYTES: u64 = 16 * 1024 * 1024;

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
/// Its connections are clones of the catalog's, so they share its DuckDB instance. That
/// shares the instance's secrets, its HTTP metadata cache and its external file cache. The
/// tabular `read_csv` reuses what the Rust-side reads already fetched for that reason. See
/// the module docs.
pub struct S3FileSystem {
    /// A connection to the catalog's instance, cloned for each pooled reader and for the
    /// listing. Behind a mutex because a `duckdb::Connection` is `Send` but not `Sync`.
    template: Arc<Mutex<duckdb::Connection>>,
    /// Idle reader connections, reused so a read does not pay for a new one.
    pool: Arc<Mutex<Vec<duckdb::Connection>>>,
    bucket: String,
    /// The key prefix, ending in `/` unless empty.
    prefix: String,
    /// The bucket's region: the one it named when [`S3FileSystem::new`] asked, otherwise the
    /// first guess.
    region: String,
    signing: SigningMode,
    /// Size and mtime per relative key, filled by [`BidsFileSystem::walk`].
    ///
    /// The listing reports both for every object, so on S3 a stat costs nothing and there
    /// is nothing to overlap. Caching them is what lets `stat_many` answer from memory
    /// instead of sending one request per object for numbers the listing already had.
    stats: Arc<Mutex<HashMap<PathBuf, FileStat>>>,
    /// A single permit, which header reads of objects over `LARGE_OBJECT_BYTES` take turns
    /// to hold.
    large_reads: Arc<tokio::sync::Semaphore>,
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
    /// **Shared instance state.** This also creates two secrets scoped to the root and turns
    /// on the instance's HTTP metadata cache (see the module docs). Both are instance-wide.
    /// The cache stays on for the rest of the instance's life, so it applies to anything else
    /// that instance reads.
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
        if prefix.contains(['*', '[', '\\']) {
            bail!(
                "s3://{bucket}/{prefix}: an S3 prefix containing `*`, `[` or `\\` is not \
                 supported, because the listing would read it as a glob pattern"
            );
        }
        let root = format!("s3://{bucket}/{prefix}");
        let template = conn.try_clone().context("clone the catalog connection")?;
        let (setup_bucket, setup_prefix) = (bucket.to_string(), prefix.clone());
        let (template, region) = tokio::task::spawn_blocking(move || -> Result<_> {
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
            // The listing URL `<root>**` matches this scope and the reader's. This one is
            // longer, so it wins, and it is the only one that lets a URL glob. A file under
            // the root resolves to the reader's secret unless its key begins with `**`.
            create_secret(
                &template,
                &secret_name("list", &root),
                &format!("{root}**"),
                &region,
                signing,
                false,
            )?;
            // Instance-wide. The listing then supplies every object's size and ETag, so a
            // read of a listed object is one GET with no HEAD before it. The later
            // `read_csv` of a TSV whose header read already fetched it is answered from the
            // external file cache, with no request at all.
            template
                .execute_batch("SET GLOBAL enable_http_metadata_cache = true;")
                .context("enable httpfs's HTTP metadata cache")?;
            Ok((template, region))
        })
        .await
        .context("join the S3 setup task")??;

        Ok(Self {
            template: Arc::new(Mutex::new(template)),
            pool: Arc::default(),
            bucket: bucket.to_string(),
            prefix,
            region,
            signing,
            stats: Arc::default(),
            large_reads: Arc::new(tokio::sync::Semaphore::new(1)),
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

    /// Run `f` on a pooled reader connection, on tokio's blocking pool, because DuckDB's
    /// calls block.
    fn with_reader<T, F>(&self, f: F) -> BoxFuture<'static, Result<T>>
    where
        T: Send + 'static,
        F: FnOnce(&duckdb::Connection) -> Result<T> + Send + 'static,
    {
        let template = Arc::clone(&self.template);
        let pool = Arc::clone(&self.pool);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let idle = pool.lock().unwrap_or_else(PoisonError::into_inner).pop();
                let conn = match idle {
                    Some(conn) => conn,
                    None => template
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .try_clone()
                        .context("clone a reader connection")?,
                };
                let result = f(&conn);
                pool.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(conn);
                result
            })
            .await
            .context("join an S3 read task")?
        })
    }

    /// The object at `path`: all of it, or with `limit`, its first `limit` bytes.
    ///
    /// DuckDB fetches the whole object either way. `limit` only bounds what is copied out of
    /// its result, which is why the slice is taken from the borrowed blob.
    fn read_object(
        &self,
        path: &Path,
        limit: Option<usize>,
    ) -> BoxFuture<'static, Result<Vec<u8>>> {
        let url = self.url(path);
        self.with_reader(move |conn| {
            let sql = format!("SELECT content FROM read_blob({})", sql_string(&url));
            let read = conn.query_row(&sql, [], |row| {
                let bytes = row.get_ref(0)?.as_blob()?;
                let end = limit.map_or(bytes.len(), |n| n.min(bytes.len()));
                Ok(bytes[..end].to_vec())
            });
            match read {
                Ok(bytes) => Ok(bytes),
                Err(duckdb::Error::QueryReturnedNoRows) => Err(anyhow!("{url}: no such object")),
                Err(e) => Err(e).with_context(|| format!("read {url}")),
            }
        })
    }

    /// The listed size of `path`, if the walk saw it.
    fn listed_size(&self, path: &Path) -> Option<u64> {
        let stats = self.stats.lock().unwrap_or_else(PoisonError::into_inner);
        stats.get(path).map(|s| s.size_bytes)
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
        let template = Arc::clone(&self.template);
        let stats_slot = Arc::clone(&self.stats);
        let signing = self.signing;
        Box::pin(async move {
            let listing_root = root.clone();
            let rows = tokio::task::spawn_blocking(move || list_objects(&template, &listing_root))
                .await
                .context("join the S3 listing task")?
                .with_context(|| match signing {
                    // Credentials that work but lack S3 permissions get a 403 here, even on
                    // a public bucket that would answer an anonymous request.
                    SigningMode::Signed => format!(
                        "list {root} with AWS credentials (pass --no-sign-request to read a \
                         public bucket anonymously)"
                    ),
                    SigningMode::Anonymous => format!("list {root}"),
                })?;
            let mut files = Vec::with_capacity(rows.len());
            let mut stats = HashMap::with_capacity(rows.len());
            for Listed {
                url,
                size,
                mtime_ns,
            } in rows
            {
                let Some(rel) = url.strip_prefix(&root) else {
                    bail!("the listing of {root} returned {url}, which is outside it");
                };
                // A key ending in `/` is a directory placeholder, not a file.
                if rel.is_empty() || rel.ends_with('/') {
                    continue;
                }
                let rel = PathBuf::from(rel);
                if let (Some(size), Some(mtime_ns)) = (size, mtime_ns)
                    && let Ok(size_bytes) = u64::try_from(size)
                {
                    stats.insert(
                        rel.clone(),
                        FileStat {
                            size_bytes,
                            mtime_ns,
                        },
                    );
                }
                files.push(rel);
            }
            *stats_slot.lock().unwrap_or_else(PoisonError::into_inner) = stats;
            Ok(files)
        })
    }

    fn stat_many<'a>(
        &'a self,
        paths: &'a [PathBuf],
    ) -> BoxFuture<'a, Result<Vec<Option<FileStat>>>> {
        Box::pin(async move {
            // From the listing, with no request. `None` for a key the walk did not see,
            // which on S3 means the caller asked about something outside the prefix.
            let stats = self.stats.lock().unwrap_or_else(PoisonError::into_inner);
            Ok(paths.iter().map(|p| stats.get(p).copied()).collect())
        })
    }

    fn read_to_string(&self, path: &Path) -> BoxFuture<'_, Result<String>> {
        let url = self.url(path);
        let read = self.read_object(path, None);
        Box::pin(async move {
            String::from_utf8(read.await?).with_context(|| format!("{url} is not valid UTF-8"))
        })
    }

    /// The first `max_bytes` of the object, decoded lossily: byte for byte what a ranged GET
    /// of `bytes=0-(max_bytes-1)` returned.
    ///
    /// The whole object is fetched, because httpfs has no ranged read of a chosen length. It
    /// costs nothing extra: the tabular `read_csv` fetches that body anyway, and with the
    /// external file cache holding it, that later read makes no request.
    ///
    /// The fetched body is held in memory until it is sliced. Objects over 16 MiB therefore
    /// take turns, so `--read-concurrency` large TSVs cannot all be in memory at once.
    fn read_head(&self, path: &Path, max_bytes: usize) -> BoxFuture<'_, Result<String>> {
        let large = self
            .listed_size(path)
            .is_some_and(|size| size > LARGE_OBJECT_BYTES);
        let gate = large.then(|| Arc::clone(&self.large_reads));
        let read = self.read_object(path, Some(max_bytes));
        Box::pin(async move {
            // Taken before `read` is first polled, which is when its blocking task starts.
            let _turn = match gate {
                Some(gate) => Some(
                    gate.acquire_owned()
                        .await
                        .context("wait for a large read")?,
                ),
                None => None,
            };
            // The slice can split a multi-byte character at its end. Lossy decoding is fine,
            // because only complete leading lines (the header) are used.
            Ok(String::from_utf8_lossy(&read.await?).into_owned())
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

/// One object as the listing reports it.
struct Listed {
    url: String,
    size: Option<i64>,
    mtime_ns: Option<i64>,
}

/// Every object under `root`, from one flat listing.
fn list_objects(template: &Mutex<duckdb::Connection>, root: &str) -> Result<Vec<Listed>> {
    // A connection of its own, so this session setting stays off the pooled readers. The
    // recursive strategy lists one directory level per request. The flat one pages through
    // the whole prefix: 3 requests instead of 133 for ds000117.
    let conn = template
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .try_clone()
        .context("clone a listing connection")?;
    conn.execute_batch("SET s3_allow_recursive_globbing = false;")?;
    let sql = format!(
        "SELECT filename, size, epoch_ns(last_modified) FROM read_blob({})",
        sql_string(&format!("{root}**"))
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| {
        Ok(Listed {
            url: row.get(0)?,
            size: row.get(1)?,
            mtime_ns: row.get(2)?,
        })
    })?;
    rows.collect::<duckdb::Result<_>>().map_err(Into::into)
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

    #[test]
    fn sql_string_escapes_quotes() {
        assert_eq!(sql_string("s3://b/it's.json"), "'s3://b/it''s.json'");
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
}
