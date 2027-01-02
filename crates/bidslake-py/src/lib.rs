//! What the Python package shares with the index, which is how a file's id is derived and the
//! layouts, and how a path is joined to its root. Python queries the catalog with DuckDB's own
//! client (`python/bidslake/_engine.py`).

use std::collections::BTreeMap;

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

/// Resolve a dataset-relative `file_path` against a `root_uri`
/// (`file:///abs/path` or `s3://bucket/prefix`) into a full URI, collapsing the
/// join to a single separator.
#[pyfunction]
fn resolve_uri(root_uri: &str, file_path: &str) -> String {
    let root = root_uri.trim_end_matches('/');
    let rel = file_path.trim_start_matches('/');
    if rel.is_empty() {
        root.to_string()
    } else {
        format!("{root}/{rel}")
    }
}

/// The `file_id` of a file, derived exactly as the ingest derives it.
///
/// Returns the canonical UUID spelling as a `str` — the same thing a query hands back, so
/// the two are directly comparable. The derivation is specified in ADR 0006 and stable
/// across runs, machines and bidslake versions, so this is the supported way to compute an
/// id by hand: checking one, or building a query key without a round-trip through the
/// catalog. Before this, the only way was to reimplement SHA-256 and the `\x1f` join from a
/// Rust doc comment.
///
/// `root_uri` is the root the `file_path` is relative to, not the dataset's only root: a
/// dataset may span several (ADR 0005), and the same relative path under two of them is two
/// files with two ids.
#[pyfunction]
fn file_id(dataset_id: &str, root_uri: &str, file_path: &str) -> String {
    bids_core::file_id::file_id(dataset_id, root_uri, file_path).to_string()
}

/// A compiled, validated bidslake **layout**: the concepts-to-path direction, for
/// naming an output file before it exists.
///
/// Rendering lives here rather than in Python so there is exactly one implementation
/// of the template semantics, and because constructing it is what runs the round-trip
/// check against the layout's term map (see `bids_schema::layout`) — a layout whose
/// rendered paths do not read back as declared fails to load rather than silently
/// producing a tree nothing can index.
#[pyclass(module = "bidslake._bidslake")]
struct PyLayout {
    layout: bids_schema::layout::Layout,
    name: String,
}

#[pymethods]
impl PyLayout {
    /// Load a bundled layout by name (`feat`, `freesurfer`).
    #[new]
    fn new(name: &str) -> PyResult<Self> {
        let layout = bids_schema::layout::bundled_layout(name).ok_or_else(|| {
            PyRuntimeError::new_err(format!(
                "unknown layout {name:?}; bundled layouts are {:?}",
                bids_schema::layout::BUNDLED_LAYOUT_NAMES
            ))
        })?;
        Ok(Self {
            layout,
            name: name.to_string(),
        })
    }

    /// The declared role names, sorted.
    fn roles(&self) -> Vec<String> {
        self.layout.roles().into_iter().map(String::from).collect()
    }

    /// The term map this layout is checked against.
    fn term_map(&self) -> &str {
        self.layout.term_map_name()
    }

    /// One role's human-readable description, if it declares one.
    fn description(&self, role: &str) -> Option<String> {
        self.layout.role(role).and_then(|r| r.description.clone())
    }

    /// Render `role` relative to a unit's output root. `None` when the role is unknown
    /// or a `{placeholder}` is unbound — an unbound placeholder must not render as
    /// empty, since that yields a plausible path pointing at the wrong file.
    fn render(&self, role: &str, bindings: BTreeMap<String, String>) -> Option<String> {
        self.layout.render(role, &bindings)
    }

    /// Every role that renders under `root`, with what the filesystem says about it.
    ///
    /// Returns `(role, exists, size_bytes, mtime_ns)` per role, in the layout's own order.
    /// A role whose placeholders `bindings` does not supply is **omitted** rather than
    /// reported absent: unaddressable and missing are different answers, and a caller that
    /// conflated them would report a tree incomplete because it forgot a binding.
    ///
    /// One `stat` per role, here rather than in Python, so that "is this role present, and
    /// has it changed" has one implementation — the same question `bidslake verify` asks of
    /// a catalog's registry rows, against the same `FileStat` meaning of size and mtime.
    /// Twenty-three sequential stats is not worth overlapping; `verify`'s million are, and
    /// that path uses the concurrent `BidsFileSystem::stat_many`.
    fn present(
        &self,
        root: &str,
        bindings: BTreeMap<String, String>,
    ) -> Vec<(String, bool, Option<u64>, Option<i64>)> {
        let root = std::path::Path::new(root);
        self.layout
            .roles()
            .iter()
            .filter_map(|role| {
                let rel = self.layout.render(role, &bindings)?;
                let path = root.join(rel);
                let stat = std::fs::metadata(&path)
                    .ok()
                    .as_ref()
                    .and_then(bids_core::stat::FileStat::from_metadata);
                Some(match stat {
                    Some(st) => (
                        (*role).to_string(),
                        true,
                        Some(st.size_bytes),
                        Some(st.mtime_ns),
                    ),
                    // `exists` is false for anything that could not be stat-ed, which
                    // folds "absent" together with "there but unreadable". For a tree this
                    // process just wrote, that distinction has no consumer.
                    None => ((*role).to_string(), false, None, None),
                })
            })
            .collect()
    }

    fn __repr__(&self) -> String {
        format!(
            "PyLayout({:?}, roles={})",
            self.name,
            self.layout.roles().len()
        )
    }
}

#[pymodule]
fn _bidslake(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyLayout>()?;
    m.add_function(wrap_pyfunction!(resolve_uri, m)?)?;
    m.add_function(wrap_pyfunction!(file_id, m)?)?;
    Ok(())
}
