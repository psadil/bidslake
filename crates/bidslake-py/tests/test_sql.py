"""The raw-SQL escape hatch, including the t-string form."""

from __future__ import annotations

from datetime import timedelta

import polars as pl
import pytest
from hypothesis import given
from hypothesis import strategies as st

#: A value that would drop the registry if it were concatenated into the statement text
#: rather than bound.
INJECTION = "bold'; DROP TABLE file_registry; --"


def test_sql_string_with_params(lake):
    df = lake.sql("SELECT count(*) AS n FROM all_files WHERE suffix = ?", ["bold"])

    assert df["n"][0] > 0


def test_sql_tstring_binds_interpolations(lake):
    suffix = "bold"
    task = "rest"

    df = lake.sql(t"SELECT count(*) AS n FROM all_files WHERE suffix = {suffix} AND task = {task}")

    assert df["n"][0] > 0


def test_an_injected_value_matches_nothing(lake):
    """Bound as a literal, so it is a suffix no file has rather than the end of the statement."""
    df = lake.sql(t"SELECT count(*) AS n FROM all_files WHERE suffix = {INJECTION}")

    assert df["n"][0] == 0


@pytest.fixture
def after_an_injection_attempt(lake):
    """The injecting value has already been through `sql` once."""
    lake.sql(t"SELECT count(*) AS n FROM all_files WHERE suffix = {INJECTION}")
    return lake


def test_the_registry_survives_an_injected_value(after_an_injection_attempt):
    """The other half: matching nothing would be small comfort if the `DROP` had run."""
    df = after_an_injection_attempt.sql("SELECT count(*) AS n FROM file_registry")

    assert df["n"][0] > 0


# -- an INTERVAL in the result ------------------------------------------------
#
# DuckDB exports one over Arrow as a type that Polars cannot import. Polars panicked, and
# `except Exception` does not catch that. The values that no duration can hold are in
# `test_errors.py`.

HOUR = timedelta(hours=1)


@given(a=st.datetimes(), b=st.datetimes())
def test_the_difference_of_two_timestamps_is_the_one_python_gives(lake, a, b):
    """DuckDB counts days apart from the time of day, and both are negative if `b` is later."""
    df = lake.sql("SELECT ? - ? AS gap", [a, b])

    assert df["gap"][0] == a - b


@pytest.mark.parametrize(
    ("interval", "expected"),
    [
        ("NULL::INTERVAL", None),
        ("[INTERVAL 1 HOUR, NULL]", [HOUR, None]),
        ("array_value(INTERVAL 1 HOUR)", [HOUR]),
        ("{'gaps': [INTERVAL 1 HOUR]}", {"gaps": [HOUR]}),
    ],
)
def test_an_interval_is_a_timedelta_at_any_depth(lake, interval, expected):
    """`list(a - b)` collects one per run, so the top level of a column is not enough."""
    df = lake.sql(f"SELECT {interval} AS found")

    assert df.to_dicts() == [{"found": expected}]


def test_an_interval_in_a_map_is_a_timedelta(lake):
    """Polars 2 reads a map as a `dict`, and Polars 1 as a list of its entries."""
    [found] = lake.sql("SELECT MAP {'gap': INTERVAL 1 HOUR} AS found").to_dicts()

    assert found["found"] in ({"gap": HOUR}, [{"key": "gap", "value": HOUR}])


def test_an_interval_column_without_rows_is_a_duration(lake):
    """A column has the same type whether or not the query finds anything."""
    df = lake.sql("SELECT INTERVAL 1 HOUR AS gap WHERE false")

    assert df.schema == {"gap": pl.Duration("us")}
