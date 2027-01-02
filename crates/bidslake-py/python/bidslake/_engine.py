"""The catalog's connection: DuckDB's own Python client, and what it leaves to us (ADR 0008)."""

from __future__ import annotations

import threading
from collections.abc import Callable, Mapping, Sequence
from datetime import datetime, time, timedelta
from decimal import Decimal
from typing import Any

import duckdb
import polars as pl

from ._sql import quote_ident

_MICROSECOND = timedelta(microseconds=1)
_DAY = 24 * 60 * 60 * 1_000_000


def _bind(value: Any) -> Any:
    """`value` as DuckDB's client should bind it, also inside a list or a dict."""
    # DuckDB's client refuses most of NumPy's numbers, and those of PyTorch.
    if getattr(value, "shape", None) == () and getattr(value.dtype, "kind", "f") in "biuf":
        value = value.tolist()  # not `item()`, which gives 0.0 for a masked value
    # The catalog stores the clock time that a file wrote, and its zone beside it. So a value with
    # a zone would be compared with times in other zones.
    if isinstance(value, (datetime, time)) and value.tzinfo is not None:
        raise TypeError(
            f"unsupported SQL parameter: {value!r} has a time zone, and a TIMESTAMP or TIME column "
            "has none. Convert it to the zone the files were written in, then drop the zone with "
            ".replace(tzinfo=None)"
        )
    # One sign for the days and the rest, because `greatest` and `least` compare the days first.
    if isinstance(value, timedelta):
        micros = value // _MICROSECOND
        sign = "-" if micros < 0 else ""
        days, rest = divmod(abs(micros), _DAY)
        return duckdb.IntervalValue(f"{sign}{days} days {sign}{rest} microseconds")
    # DuckDB's widest DECIMAL. A longer one would be bound as a DOUBLE, which rounds it.
    if isinstance(value, Decimal) and value.is_finite():
        _, digits, exponent = value.as_tuple()
        # For a number below 0.1, the client also counts the zero before the point.
        places = -exponent + (len(digits) < -exponent)
        if max(len(digits), places, len(digits) + exponent) > 38:
            raise TypeError(f"unsupported SQL parameter: {value!r} has more than 38 digits")
    if isinstance(value, Mapping):
        return {k: _bind(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_bind(v) for v in value]
    return value


def _micros(x: str, kind: Any, column: str) -> str | None:
    """SQL for `x` with each INTERVAL in it as microseconds, or None if it has none.

    Polars can't read an INTERVAL, which counts months, days and microseconds apart. A day has 24
    hours here, as in DuckDB's `epoch`. A month has no fixed length, so it is an error.
    """
    if kind.id == "interval":
        message = (
            f'column "{column}" has an INTERVAL with months, and a month has no fixed length. '
            "For the exact time between two timestamps, subtract them (`a - b`). For seconds, "
            "select `epoch(...)` of it, which counts a month as 30 days and a year as 365.25"
        ).replace("'", "''")
        months = f"datepart('year', {x}) <> 0 OR datepart('month', {x}) <> 0"
        return f"CASE WHEN {months} THEN error('{message}') ELSE epoch_us({x}) END"
    if kind.id in ("list", "array"):
        inner = _micros("_x", dict(kind.children)["child"], column)
        return inner and f"list_transform({x}, lambda _x: {inner})"
    if kind.id == "map":
        new = {n: _micros(f"(_x).{n}", k, column) for n, k in kind.children}
        if any(new.values()):
            entry = ", ".join(f"{n} := {v or f'(_x).{n}'}" for n, v in new.items())
            # A list, which `_duration` makes a map, because Polars can't cast the keys of one.
            return f"list_transform(map_entries({x}), lambda _x: struct_pack({entry}))"
    if kind.id in ("struct", "tuple"):  # a tuple is what `row(a, b)` makes, and has no names
        old = [f"struct_extract_at({x}, {i})" for i, _ in enumerate(kind.children, 1)]
        new = [_micros(o, k, column) for o, (_, k) in zip(old, kind.children, strict=True)]
        if any(new):
            names = [f"{quote_ident(n)} := " if n else "" for n, _ in kind.children]
            packed = ", ".join(n + (v or o) for n, v, o in zip(names, new, old, strict=True))
            pack = "struct_pack" if kind.id == "struct" else "row"
            return f"CASE WHEN {x} IS NOT NULL THEN {pack}({packed}) END"
    return None


def _duration(kind: Any, dtype: Any) -> Any:
    """Polars' `dtype` with a `Duration` where DuckDB's type `kind` has an INTERVAL."""
    if kind.id == "interval":
        return pl.Duration("us")
    if kind.id == "list":
        return pl.List(_duration(dict(kind.children)["child"], dtype.inner))
    if kind.id == "array":
        return pl.Array(_duration(kind.children[0][1], dtype.inner), kind.children[1][1])
    if kind.id == "map" and _micros("", kind, ""):  # the others are no lists
        types = zip(dtype.inner.fields, kind.children, strict=True)
        return pl.Map(*(_duration(k, field.dtype) for field, (_, k) in types))
    if kind.id in ("struct", "tuple"):
        types = zip(dtype.fields, kind.children, strict=True)
        return pl.Struct({field.name: _duration(k, field.dtype) for field, (_, k) in types})
    return dtype


def _text(statement: duckdb.Statement) -> str:
    """Its SQL up to the last semicolon. `project` nests it, and can't if a comment follows that."""
    sql = statement.query.encode()  # `tokenize` counts bytes
    for at, kind in reversed(duckdb.tokenize(statement.query)):
        if sql[at : at + 1] != b";" and kind != duckdb.token_type.comment:
            break
        sql = sql[:at]
    return sql.decode()


class Engine:
    """One connection, which one thread at a time can use.

    A cursor for each query would let threads run side by side, but it would lose temporary tables,
    variables, the changes of an open transaction and settings such as the time zone.
    """

    def __init__(self) -> None:
        # `duckdb.connect(path)` would share one database with every other connection of this
        # process to that file: what they `SET`, and the old data after the file was replaced.
        self._con = duckdb.connect()
        # With a plain lock, a signal handler that uses the lake during a query would wait forever.
        # DuckDB refuses such a call with an error. Only a lazy table still waits there, because
        # Polars collects it in another thread.
        self._lock = threading.RLock()

    def open(self, path: str, read_only: bool) -> None:
        self._run(f"opening DuckDB database at {path}", lambda: self._attach(path, read_only))

    def _attach(self, path: str, read_only: bool) -> None:
        file = path.replace("'", "''")
        # A catalog can have any name that a file can have. So `memory` makes room, for "/".
        self._con.execute("""ATTACH ':memory:' AS "/"; USE "/"; DETACH memory""")
        try:
            self._con.execute(f"ATTACH '{file}' (READ_ONLY {read_only})")
        except duckdb.ResourceInUseException:
            raise RuntimeError(
                f"{path} is already open in this process. Close it there first, because a catalog "
                "can be open once for writing or several times for reading"
            ) from None
        names = "SELECT database_name FROM duckdb_databases() WHERE NOT internal"
        ((name,),) = self._con.execute(f"{names} AND database_name <> '/'").fetchall()
        self._con.execute(f"""
            USE {quote_ident(name)}.main; DETACH "/";
            SET temp_directory = '{file}.tmp';  -- or a large query would fill the current folder
            SET TimeZone = 'UTC';  -- or `to_timestamp` would give another time on each computer
            SET enable_progress_bar = false;  -- or a slow query would print one, even into a pipe
            SET python_enable_replacements = false;  -- or `FROM time` would find Python's `time`
        """)

    def close(self) -> None:
        self._run("closing the catalog", self._con.close)

    def query(self, sql: str, params: Sequence[Any] | Mapping[str, Any]) -> pl.DataFrame:
        bound = _bind(params if isinstance(params, Mapping) else list(params)) or None
        return self._run("running the query", lambda: self._frame(self._relation(sql, bound)))

    def _run[T](self, doing: str, call: Callable[[], T]) -> T:
        """`call()`, while no other thread uses the connection, and with the errors we promise."""
        try:
            self._lock.acquire()  # not `with`, which keeps the lock if Ctrl-C comes right after it
            return call()
        except duckdb.ConnectionException:
            raise RuntimeError("operation on closed BidsLake") from None
        except (duckdb.Error, pl.exceptions.PolarsError, pl.exceptions.PanicException) as e:
            if isinstance(e, duckdb.NotImplementedException) and "python value" in str(e):
                raise TypeError(f"unsupported SQL parameter: {e}") from None
            # The client stops each query when the program ends. A thread that prints an error
            # then can crash Python, and one that raises this ends without a word.
            if "INTERRUPT Error" in str(e) and threading.current_thread().daemon:
                raise SystemExit from None
            raise RuntimeError(f"{doing}: {e}") from None
        except RuntimeError as e:
            if str(e) == "Query interrupted":  # what DuckDB's client makes of Ctrl-C
                raise KeyboardInterrupt from None
            raise
        finally:
            try:  # noqa: SIM105 - Ctrl-C could come in `suppress`, before the release
                self._lock.release()
            except RuntimeError:  # Ctrl-C came while this waited for the lock
                pass

    def _relation(self, sql: str, bound: Any) -> duckdb.DuckDBPyRelation | None:
        self._con.abort()  # an unfinished statement, as Ctrl-C leaves one, would block this one
        # This finds a typo in any statement before the first one runs.
        statements = self._con.extract_statements(sql)
        if not statements:
            return None
        # One at a time, or the rows would be those of the last statement that has any.
        for statement in statements[:-1]:
            self._con.execute(statement).complete()
        last = statements[-1]
        try:
            return self._con.sql(_text(last), params=bound)
        except duckdb.BinderException, duckdb.CatalogException, duckdb.InterruptException:
            # For a SELECT, only `execute` says in which line the mistake is, or that the
            # transaction needs a ROLLBACK and wasn't interrupted.
            if last.type == duckdb.StatementType.SELECT:
                self._con.execute(last, bound)
            raise

    @staticmethod
    def _frame(rows: duckdb.DuckDBPyRelation | None) -> pl.DataFrame:
        if rows is None:
            return pl.DataFrame()
        columns = list(zip(rows.columns, rows.types, strict=True))
        # By place, because DuckDB takes `a` and `A` for one name.
        new = {i: _micros(f"#{i}", kind, c) for i, (c, kind) in enumerate(columns, 1)}
        if not any(new.values()):
            return pl.DataFrame(rows)
        picks = (f"{new[i] or f'#{i}'} AS {quote_ident(c)}" for i, (c, _) in enumerate(columns, 1))
        df = pl.DataFrame(rows.project(", ".join(picks)))
        # By place here too, because `cast` takes a name such as `^a$` for a pattern.
        kinds = zip(df, rows.types, strict=True)
        return pl.DataFrame([s.cast(_duration(kind, s.dtype)) for s, kind in kinds])
