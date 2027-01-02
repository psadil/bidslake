//! The identity of a file in a catalog (ADR 0006).

use uuid::Uuid;

/// The stable identity of one file in the catalog: the first **128 bits** of
/// `SHA-256(dataset_id \x1f root_uri \x1f file_path)`, stored as a `UUID`.
///
/// This is a **stored** primary key that every satellite table foreign-keys to, so it must be
/// reproducible from the three identity columns alone — across runs, machines, ingest orders and
/// bidslake versions. Hence SHA-256, which is fixed by specification, rather than DuckDB's
/// `hash()` (an implementation detail with no cross-version guarantee) or Rust's `DefaultHasher`
/// (explicitly not stable across releases). An id that shifted would make every re-index insert
/// duplicates instead of matching.
///
/// `\x1f` (ASCII unit separator) delimits the parts because it cannot occur in a path or URI, so
/// no combination of the three can be confused for another.
///
/// `UUID` and not `HUGEINT`, though both are 128 bits, because the two cross the Arrow bridge
/// differently and only one of them survives it. DuckDB hands `HUGEINT` to Python as
/// `Decimal128(38, 0)`, whose maximum is `10^38 - 1` against `HUGEINT`'s `2^127 - 1` — a range
/// two ids in five fall outside of, which is what sent the key to `UBIGINT` before. `UUID`
/// exports as Arrow `Utf8` and arrives as a `str`, while remaining `PhysicalType::INT128`
/// inside the engine, so it keeps the integer join width, hashing and compression an id column
/// wants. ADR 0006 works that through.
///
/// [`uuid::Builder::from_custom_bytes`] is RFC 9562 version 8 — the version reserved for
/// vendor-specific ids — so it stamps the 6 version and variant bits and leaves the other 122
/// alone. Those 6 bits are the whole cost of the id being a *well-formed* UUID rather than a
/// raw digest prefix: `uuid.UUID(...).version` then reads `8` instead of whichever nibble the
/// hash happened to land on, which for a truncated SHA-256 is arbitrary and sometimes a
/// confidently wrong `4` or `6`. 122 bits leaves the birthday bound at `n² / 2^123`
/// — about `9 × 10⁻²²` at `10⁸` files.
pub fn file_id(dataset_id: &str, root_uri: &str, file_path: &str) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(dataset_id.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(root_uri.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(file_path.as_bytes());
    let digest = hasher.finalize();
    let bytes: [u8; 16] = digest[..16].try_into().expect("sha256 yields 32 bytes");
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}
