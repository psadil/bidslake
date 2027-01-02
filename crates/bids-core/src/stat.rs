//! What a listing says about a file without reading it.

/// What a walk can learn about a file besides its path.
///
/// Deliberately not a checksum. Hashing every file would mean *reading* every file, which
/// is a different order of cost from stat-ing it and is not something an index should do
/// by default. Size and mtime are what a consumer needs to answer "has this changed since
/// I looked" — which is what a content-addressed workflow engine asks, and what `verify`
/// can ask of a catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    /// Apparent size, as the backend already knows it: `len()` from a local `stat`, or the
    /// object's `Size` from the S3 listing.
    ///
    /// Local stats follow symlinks, so a symlinked or git-annexed file reports its *target's*
    /// size — and a broken symlink yields no [`FileStat`] at all rather than a zero. A
    /// pseudo-file (a directory the schema treats as one datafile: `.ds/`, `.ome.zarr/`) is
    /// stat-ed like any other walked path, so this is the size of the directory inode and
    /// says nothing about the data inside it.
    pub size_bytes: u64,
    /// Nanoseconds since the Unix epoch. Signed, because a pre-1970 mtime is legal and a
    /// backup restore does produce them; `i64` reaches year 2262, which is enough.
    pub mtime_ns: i64,
}

impl FileStat {
    /// From a `std::fs::Metadata`, or `None` if the platform gives no modification time.
    pub fn from_metadata(md: &std::fs::Metadata) -> Option<Self> {
        let mtime = md.modified().ok()?;
        let mtime_ns = match mtime.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).ok()?,
            // Before the epoch: `duration_since` errors and carries the magnitude.
            Err(e) => -i64::try_from(e.duration().as_nanos()).ok()?,
        };
        Some(Self {
            size_bytes: md.len(),
            mtime_ns,
        })
    }
}
