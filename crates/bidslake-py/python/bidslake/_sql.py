"""Small shared SQL-building helpers.

The one place identifier quoting lives, so `layout`, `_lazy`, and the wide-view
builder all quote the same way. (BIDS TSV headers / metadata fields can be
reserved words or mixed-case, so every identifier is double-quoted.)

The registry's name and the SQLAlchemy compilation step live here for the same
reason: both are shared, and neither can import `layout`, which imports this.

Attributes:
    ALL_FILES: The file registry with its BIDS-concept columns — the relation every
        file-keyed table joins to reach `sub`/`ses`/`task`/... (docs/adr/0006).
"""

from __future__ import annotations

from typing import Any

from sqlalchemy import Integer, String
from sqlalchemy.dialects.postgresql.base import PGCompiler, PGTypeCompiler
from sqlalchemy.dialects.postgresql.psycopg import PGDialect_psycopg
from sqlalchemy.sql import ClauseElement
from sqlalchemy.sql.compiler import SQLCompiler


class _TypeCompiler(PGTypeCompiler):
    def visit_FLOAT(self, type_: Any, **kw: Any) -> str:
        # `FLOAT` has 64 bits in PostgreSQL, and 32 in DuckDB.
        return "DOUBLE"


class _StatementCompiler(PGCompiler):
    def visit_floordiv_binary(self, binary: Any, operator: Any, **kw: Any) -> str:
        # DuckDB's `//` drops the fraction of whole numbers only: `5.5 // 2` is 2.75.
        if isinstance(binary.left.type, Integer) and isinstance(binary.right.type, Integer):
            return f"{self.process(binary.left, **kw)} // {self.process(binary.right, **kw)}"
        return super().visit_floordiv_binary(binary, operator, **kw)


class _Dialect(PGDialect_psycopg):
    """SQLAlchemy's default PostgreSQL dialect, changed where DuckDB reads the SQL differently.

    Two casts are left out. DuckDB gives a bare string the type of whatever it is compared with,
    as it does a quoted literal, so `acq_time > $1` takes `"2020-01-01"`. After `$1::VARCHAR`
    the string is text and nothing else, and DuckDB refuses to order a `TIMESTAMP` against that.
    An `Integer`'s cast rounds: SQLAlchemy gives each value of an `in_()` the type of the first,
    so `in_([2, 0.8])` would look for `0.8::INTEGER`, which is 1.

    The casts after other types stay. They give a value the type that the statement asks for:
    `literal(4, BigInteger)` is bound as an `INTEGER`, and `$1::BIGINT` makes it 64-bit. The
    base `PGDialect` would be plainer, but it drops that one too. A `BigInteger`'s cast rounds as
    well, and the models' whole-number columns have that type, so `row_idx.in_([2, 0.8])` looks
    for 1.
    """

    # The dialect's own version of each type. Psycopg's are what ask for the casts.
    colspecs = dict(PGDialect_psycopg.colspecs) | {String: String, Integer: Integer}
    # DuckDB's `/` keeps the fraction, so a divisor needs no cast.
    div_is_floordiv = False
    statement_compiler = _StatementCompiler
    type_compiler_cls = _TypeCompiler


# The dialect statements compile against. Built once: constructing one per call is pure
# overhead, and it holds no connection state.
_DIALECT = _Dialect(paramstyle="numeric_dollar")

ALL_FILES = "all_files"


def quote_ident(name: str) -> str:
    """Quote a SQL identifier for DuckDB (`"` doubled)."""
    return '"' + name.replace('"', '""') + '"'


def compile_statement(stmt: ClauseElement) -> tuple[str, list[Any]]:
    """A SQLAlchemy statement as `(sql, positional_params)` for the Rust executor.

    Compiled, never executed: bidslake's connection lives in Rust, and this exists so a
    statement can be *built* with SQLAlchemy and run by that engine. No `Engine`, no
    `Session`, no second database handle, and the result still arrives over the Arrow
    bridge as Polars.

    The dialect is PostgreSQL's with `paramstyle="numeric_dollar"`. DuckDB's SQL is close
    enough to PostgreSQL's for nearly everything a query builds — quoting, `IS NULL`, `IS NOT
    DISTINCT FROM`, `LATERAL` — and `_Dialect` changes how it writes divisions, floats and casts.
    Using SQLAlchemy's own dialect is what keeps `duckdb-engine`, and with it a second embedded
    DuckDB, out of the dependency list.

    `numeric_dollar` gives an expression the same `$1` wherever the statement uses it. That is
    how DuckDB knows that `GROUP BY floor(onset / $1)` groups by what the `SELECT` computes: two
    `?` could be two values.

    `render_postcompile` is what "compiled, never executed" costs. SQLAlchemy leaves the
    *expanding* parameters `in_()` builds as a single `__[POSTCOMPILE_x]` token and only
    expands them to one `$n` per value at execution time — which never comes here. Without
    the flag an `IN` clause emits that token verbatim and hands back one list-valued param,
    so the SQL has no placeholder to bind and DuckDB rejects it. Setting it moves the
    expansion into the compile step — the only step this function gets.

    Args:
        stmt: The statement to compile — any SQLAlchemy clause element.

    Returns:
        The SQL text and its bind values, the one for `$1` first. Compiled params come back
        as a *dict* under a positional paramstyle and `positiontup` is that order; pairing
        them any other way silently binds the wrong values to the wrong placeholders.

    Raises:
        TypeError: If `stmt` does not compile to SQL.
    """
    compiled = stmt.compile(dialect=_DIALECT, compile_kwargs={"render_postcompile": True})
    # `compile` is typed as returning the base `Compiled`; only the SQL compiler carries
    # `positiontup`. Narrowed rather than cast, so a statement that somehow compiled to
    # something else says so here instead of failing on a missing attribute.
    if not isinstance(compiled, SQLCompiler):
        msg = f"{type(stmt).__name__} did not compile to SQL (got {type(compiled).__name__})"
        raise TypeError(msg)
    # `positiontup` is None for a *named* paramstyle, where there are no positional
    # parameters to order; `_DIALECT` is numeric so it is always a list here, and `or ()`
    # keeps that from being an assumption.
    order = compiled.positiontup or ()
    # Read once: each access builds the dict of all values again.
    params = compiled.params
    return str(compiled), [params[k] for k in order]
