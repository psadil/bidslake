"""Lazy table access via the Polars IO source (projection, limits + correct predicates)."""

from __future__ import annotations

import polars as pl
import pytest

BOLD = pl.col("suffix") == "bold"


def test_lazy_matches_eager_with_predicate(lake):
    # The source must apply predicates (Polars does not re-apply them), so lazy
    # and eager results must be identical. Both halves are the claim, so the pair of
    # calls is one Act.
    cols = ["dataset_id", "file_path", "task"]
    pred = (pl.col("task") == "rest") & (pl.col("suffix") == "bold")

    eager = lake.all_files.pl().filter(pred).select(cols).sort("file_path")
    lazy = lake.all_files.lazy().filter(pred).select(cols).sort("file_path").collect()

    assert eager.equals(lazy)


@pytest.mark.parametrize("engine", ["in-memory", "streaming"])
@pytest.mark.parametrize(
    "query",
    [
        pytest.param(lambda files: files.head(20).filter(BOLD), id="limit, then filter"),
        pytest.param(lambda files: files.filter(BOLD).head(20), id="filter, then limit"),
        pytest.param(lambda files: files.sort("file_id").head(5), id="sort, then limit"),
        pytest.param(lambda files: files.filter(BOLD).select("desc"), id="filter, then columns"),
        pytest.param(lambda files: files.with_row_index("i").select("i"), id="row numbers alone"),
    ],
)
def test_a_lazy_query_keeps_its_order_of_steps(lake, query, engine):
    """Polars hands the source a limit and a filter at once, and the limit comes first.

    The streaming engine drops a column that the query didn't ask for. The in-memory one keeps it.
    """
    eager = query(lake.all_files.pl())

    lazy = query(lake.all_files.lazy()).collect(engine=engine)

    assert lazy.equals(eager)


def test_a_lazy_query_fetches_only_the_cells_it_needs(lake, monkeypatch):
    fetched = []
    query = lake._query

    def recorded(sql, params):
        fetched.append(query(sql, params))
        return fetched[-1]

    monkeypatch.setattr(lake, "_query", recorded)

    lake.all_files.lazy().head(20).filter(BOLD).select("file_path").collect()

    assert (fetched[-1].height, sorted(fetched[-1].columns)) == (20, ["file_path", "suffix"])


@pytest.fixture(scope="module")
def projected_sidecars(lake):
    """Two columns out of the widest table in the catalog."""
    return lake.sidecars.lazy().select("file_id", "RepetitionTime").collect()


def test_lazy_projection_selects_only_the_named_columns(projected_sidecars):
    assert projected_sidecars.columns == ["file_id", "RepetitionTime"]


def test_lazy_projection_keeps_every_row(projected_sidecars, lake):
    """Narrowing the columns must not narrow the rows."""
    assert projected_sidecars.height == lake.sidecars.pl().height


@pytest.fixture(scope="module")
def projected_files_view(lake):
    """The same, over the wide joined view rather than a stored table."""
    return (
        lake.files.lazy()
        .filter(pl.col("suffix") == "bold")
        .select("file_path", "sidecar__RepetitionTime")
        .collect()
    )


def test_lazy_over_files_view_projects(projected_files_view):
    assert projected_files_view.columns == ["file_path", "sidecar__RepetitionTime"]


def test_lazy_over_files_view_returns_rows(projected_files_view):
    assert projected_files_view.height > 0


def test_lazy_returns_lazyframe(lake):
    assert isinstance(lake.all_files.lazy(), pl.LazyFrame)
