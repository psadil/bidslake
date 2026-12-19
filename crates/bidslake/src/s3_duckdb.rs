//! SPIKE (#39), not for merge: an S3 [`BidsFileSystem`](crate::fs::BidsFileSystem) that
//! does all of its I/O through DuckDB's httpfs extension, listing included, so it needs no
//! AWS SDK and builds without the `s3` feature.
//!
//! Selected by `BIDSLAKE_S3_BACKEND=duckdb`. It exists to answer one question: could
//! `aws-sdk-s3` and `aws-config` go? See `tools/spike-async-io/` for the measurements.
//!
//! - `walk`: `read_blob('s3://bucket/prefix/**')`, projecting only `filename`, `size` and
//!   `last_modified`. httpfs answers that from `ListObjectsV2` pages with no per-object
//!   request, so the stat cache is filled exactly as `S3Client::walk` fills it.
//! - `read_to_string` and `read_head`: one `read_blob` per file on a pooled connection,
//!   run on tokio's blocking pool, so the prefetch's `--read-concurrency` still caps the
//!   number in flight. A single `read_text` over a list of files is not used: httpfs reads
//!   such a list one file at a time.
//! - The HTTP metadata cache is on (`BIDSLAKE_S3_DUCKDB_METACACHE=0` turns it off), so the
//!   listing's metadata spares every later read its HEAD, and the tabular `read_csv` of a
//!   TSV whose head was read is served from DuckDB's external file cache.
//!
//! Known gaps, left open on purpose:
//! - The region comes from `AWS_REGION` / `AWS_DEFAULT_REGION` or defaults to us-east-1,
//!   with no `HeadBucket` probe. httpfs does follow a wrong-region redirect, but its listing
//!   is ~40× slower when it has to.
//! - Signed access uses DuckDB's `aws` extension (`PROVIDER credential_chain`). Untested.
//! - `read_head` downloads the whole object rather than a byte range.
//! - Keys are passed to `read_blob` as glob patterns, so a key containing `*`, `?` or `[`
//!   would be expanded rather than read.

use crate::fs::{BidsFileSystem, FileStat};
use anyhow::{Context as _, Result, bail};
use futures::future::BoxFuture;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The secret name this backend's own connections use. Distinct from the catalog
/// connection's `bidslake_s3`, which is created inside the ingest's open transaction and so
/// may not be visible to other connections until it commits.
const READER_SECRET: &str = "bidslake_s3_reader";

/// The region used when the environment names none. OpenNeuro's `openneuro.org` bucket
/// lives in us-east-1.
const FALLBACK_REGION: &str = "us-east-1";

/// Whether to turn on httpfs's HTTP metadata cache: on unless
/// `BIDSLAKE_S3_DUCKDB_METACACHE=0`, which exists to measure the difference.
fn spike_metadata_cache() -> bool {
    std::env::var("BIDSLAKE_S3_DUCKDB_METACACHE").as_deref() != Ok("0")
}

/// The region httpfs should target, from the environment.
pub fn region_from_env() -> String {
    std::env::var("AWS_REGION")
        .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
        .unwrap_or_else(|_| FALLBACK_REGION.to_string())
}

/// Load httpfs on `conn` and create an S3 secret named `name` for `region`.
///
/// Uses secret parameters (`URL_STYLE`, `USE_SSL`) rather than the `SET s3_region` /
/// `s3_url_style` / `s3_use_ssl` settings, which DuckDB 2.0 reports as deprecated.
/// Path-style addressing is required for a dotted bucket name such as `openneuro.org`,
/// whose virtual-hosted name does not match the TLS certificate. `scope` limits the secret
/// to one prefix, so it cannot shadow a broader one ambiguously.
pub fn configure_httpfs(
    conn: &duckdb::Connection,
    name: &str,
    scope: Option<&str>,
    region: &str,
    anonymous: bool,
) -> Result<()> {
    conn.execute_batch("INSTALL httpfs; LOAD httpfs;")
        .context("install/load the DuckDB httpfs extension")?;
    let scope = scope
        .map(|s| format!(", SCOPE '{}'", s.replace('\'', "''")))
        .unwrap_or_default();
    let sql = if anonymous {
        format!(
            "CREATE OR REPLACE SECRET {name} (TYPE S3, PROVIDER config, KEY_ID '', SECRET '', \
             REGION '{region}', URL_STYLE 'path', USE_SSL true{scope});"
        )
    } else {
        conn.execute_batch("INSTALL aws; LOAD aws;")
            .context("install/load the DuckDB aws extension")?;
        format!(
            "CREATE OR REPLACE SECRET {name} (TYPE S3, PROVIDER credential_chain, \
             REGION '{region}', URL_STYLE 'path', USE_SSL true{scope});"
        )
    };
    conn.execute_batch(&sql)
        .with_context(|| format!("create S3 secret {name}"))?;
    Ok(())
}

/// The S3 backend that needs no AWS SDK. See the module docs.
pub struct S3DuckDb {
    /// A connection to the catalog's DuckDB instance, cloned for each new pooled
    /// connection. Behind a mutex because a `duckdb::Connection` is `Send` but not `Sync`.
    template: Arc<Mutex<duckdb::Connection>>,
    /// Idle connections, reused across reads so a read does not pay for a new one.
    pool: Arc<Mutex<Vec<duckdb::Connection>>>,
    bucket: String,
    /// The key prefix, ending in `/` unless empty.
    prefix: String,
    /// Size and mtime per relative key, filled by [`BidsFileSystem::walk`].
    stats: Arc<Mutex<HashMap<PathBuf, FileStat>>>,
}

impl S3DuckDb {
    /// A backend for `s3://bucket/prefix` whose connections share `conn`'s DuckDB instance,
    /// and so its secrets and external file cache.
    pub fn new(
        conn: &duckdb::Connection,
        bucket: &str,
        prefix: &str,
        region: &str,
        anonymous: bool,
    ) -> Result<Self> {
        let prefix = if !prefix.is_empty() && !prefix.ends_with('/') {
            format!("{prefix}/")
        } else {
            prefix.to_string()
        };
        if prefix.contains(['*', '?', '[', '{']) || bucket.contains(['*', '?', '[', '{']) {
            bail!(
                "s3://{bucket}/{prefix}: glob characters in the bucket or prefix are not supported"
            );
        }
        let template = conn.try_clone().context("clone the catalog connection")?;
        let scope = format!("s3://{bucket}/{prefix}");
        configure_httpfs(&template, READER_SECRET, Some(&scope), region, anonymous)?;
        if spike_metadata_cache() {
            // Instance-wide. The listing then supplies each object's size and ETag, so a read
            // of a listed object is one GET with no HEAD before it, and the later `read_csv` of
            // a TSV that `read_head` already fetched is answered by the external file cache
            // with no request at all.
            template
                .execute_batch("SET GLOBAL enable_http_metadata_cache = true;")
                .context("enable the HTTP metadata cache")?;
        }
        Ok(Self {
            template: Arc::new(Mutex::new(template)),
            pool: Arc::default(),
            bucket: bucket.to_string(),
            prefix,
            stats: Arc::default(),
        })
    }

    fn url(&self, path: &Path) -> String {
        format!(
            "s3://{}/{}{}",
            self.bucket,
            self.prefix,
            path.to_string_lossy()
        )
    }

    /// Run `f` on a pooled connection on tokio's blocking pool.
    fn with_conn<T, F>(&self, f: F) -> BoxFuture<'static, Result<T>>
    where
        T: Send + 'static,
        F: FnOnce(&duckdb::Connection) -> Result<T> + Send + 'static,
    {
        let template = Arc::clone(&self.template);
        let pool = Arc::clone(&self.pool);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let idle = pool.lock().unwrap_or_else(|e| e.into_inner()).pop();
                let conn = match idle {
                    Some(conn) => conn,
                    None => template
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .try_clone()
                        .context("clone a reader connection")?,
                };
                let result = f(&conn);
                pool.lock().unwrap_or_else(|e| e.into_inner()).push(conn);
                result
            })
            .await
            .context("join an S3 read task")?
        })
    }

    /// The whole object at `url`, as bytes.
    fn read_bytes(&self, url: String) -> BoxFuture<'static, Result<Vec<u8>>> {
        self.with_conn(move |conn| {
            let sql = format!(
                "SELECT content FROM read_blob('{}')",
                url.replace('\'', "''")
            );
            conn.query_row(&sql, [], |row| row.get::<_, Vec<u8>>(0))
                .with_context(|| format!("read {url}"))
        })
    }
}

impl BidsFileSystem for S3DuckDb {
    // `.bidsignore` is applied by the parser for S3 roots, as for `S3Client`, and pseudo-file
    // directories are listed as the objects inside them, as `S3Client` lists them.
    fn walk(
        &self,
        _pseudo_exts: &[String],
        _apply_bidsignore: bool,
    ) -> BoxFuture<'_, Result<Vec<PathBuf>>> {
        let root = format!("s3://{}/{}", self.bucket, self.prefix);
        let stats_slot = Arc::clone(&self.stats);
        let listing = self.with_conn(move |conn| {
            // The recursive strategy issues one listing per directory level; a flat listing
            // pages through the prefix (3 requests rather than 133 for ds000117).
            conn.execute_batch("SET s3_allow_recursive_globbing = false;")?;
            let sql = format!(
                "SELECT filename, size, epoch_ns(last_modified) FROM read_blob('{}**')",
                root.replace('\'', "''")
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok((root, out))
        });
        Box::pin(async move {
            let (root, rows) = listing.await.context("list the S3 prefix through DuckDB")?;
            let mut files = Vec::with_capacity(rows.len());
            let mut stats = HashMap::with_capacity(rows.len());
            for (url, size, mtime_ns) in rows {
                let Some(rel) = url.strip_prefix(&root) else {
                    bail!("listing returned {url}, outside {root}");
                };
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
            *stats_slot.lock().unwrap_or_else(|e| e.into_inner()) = stats;
            Ok(files)
        })
    }

    fn stat_many<'a>(
        &'a self,
        paths: &'a [PathBuf],
    ) -> BoxFuture<'a, Result<Vec<Option<FileStat>>>> {
        Box::pin(async move {
            let stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            Ok(paths.iter().map(|p| stats.get(p).copied()).collect())
        })
    }

    fn read_to_string(&self, path: &Path) -> BoxFuture<'_, Result<String>> {
        let read = self.read_bytes(self.url(path));
        Box::pin(async move {
            String::from_utf8(read.await?).context("Failed to convert S3 object to string")
        })
    }

    fn read_head(&self, path: &Path, _max_bytes: usize) -> BoxFuture<'_, Result<String>> {
        // The whole object: httpfs has no ranged read of a caller-chosen length. Only the
        // leading lines are used, so a lossy conversion is fine, as in `S3Client::read_head`.
        let read = self.read_bytes(self.url(path));
        Box::pin(async move { Ok(String::from_utf8_lossy(&read.await?).into_owned()) })
    }

    fn read_csv_source(&self, path: &Path) -> BoxFuture<'_, Result<String>> {
        let url = self.url(path);
        Box::pin(async move { Ok(url) })
    }

    fn root(&self) -> String {
        format!("s3://{}/{}", self.bucket, self.prefix)
    }
}
