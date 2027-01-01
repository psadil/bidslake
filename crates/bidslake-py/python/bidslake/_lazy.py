"""Lazy table access: a Polars IO source backed by the Rust query bridge.

`Table.lazy()` returns a `pl.LazyFrame` whose source is registered here. When
Polars collects it, it hands the source the requested **columns** (projection), a
number of **rows** and a **predicate**; we push the projection and the limit into the
DuckDB `SELECT` (fetch only those columns — the big win for wide tables like
`sidecars`) and apply the predicate ourselves.

Note:
    Polars does **not** re-apply a predicate the source was given (verified) — the
    source owns it. We apply it via Polars on the fetched frame
    (`df.filter(predicate)`), which is always correct. That means the predicate is
    *not* pushed into DuckDB (DuckDB returns every row up to the limit); pushing
    predicates into SQL is a future optimization, but must never be the only place
    filtering happens.

    The limit counts rows before the predicate: `head(20).filter(...)` filters the
    first 20 rows. For `filter(...).head(20)`, Polars passes no limit and cuts the
    result itself.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import TYPE_CHECKING

import polars as pl
from polars.io.plugins import register_io_source

from ._sql import quote_ident

if TYPE_CHECKING:
    from .layout import BidsLake


def build_lazy(lake: BidsLake, base_sql: str) -> pl.LazyFrame:
    """A `LazyFrame` over `base_sql`, backed by the IO source this module registers.

    Args:
        lake: The catalog whose connection runs the query.
        base_sql: A whole table, or the wide-view query — wrapped as a subquery, so the
            projection is applied on top of it rather than rewritten into it.
    """
    # Full schema up front (Polars needs it to plan); zero-row fetch is cheap.
    schema = lake._query(f"SELECT * FROM ({base_sql}) AS _t LIMIT 0", []).schema

    def source(
        with_columns: list[str] | None,
        predicate: pl.Expr | None,
        n_rows: int | None,
        batch_size: int | None,
    ) -> Iterator[pl.DataFrame]:
        # `with_columns` includes the columns that only the predicate reads. It is empty if only
        # the number of rows matters, as in `with_row_index("i").select("i")`.
        select = "*" if with_columns is None else ", ".join(map(quote_ident, with_columns))
        limit = "" if n_rows is None else f" LIMIT {n_rows}"
        df = lake._query(f"SELECT {select or 'NULL'} FROM ({base_sql}) AS _t{limit}", [])
        if not select:
            df = pl.DataFrame(height=df.height)
        yield df if predicate is None else df.filter(predicate)

    return register_io_source(source, schema=schema)


__all__ = ["build_lazy"]
