"""The raw-SQL escape hatch, including the t-string form."""

from __future__ import annotations

import re
from datetime import timedelta

import polars as pl
import pytest
from hypothesis import given
from hypothesis import strategies as st
from sqlalchemy import literal, select, text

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


SUB, WIDTH = 1, 4


@pytest.mark.parametrize(
    ("query", "field"),
    [
        (t"SELECT {SUB}, {SUB:0>2}, {SUB}", "{SUB:0>2}"),
        (t"SELECT {SUB!s}", "{SUB!s}"),
        (t"SELECT {SUB!a:>4}", "{SUB!a:>4}"),
        (t"SELECT {SUB:0>{WIDTH}}", "{SUB:0>4}"),
    ],
)
def test_a_formatted_value_in_a_tstring_is_refused(lake, query, field):
    """It would always be bound as text, so the message says how to ask for that."""
    instead = f'Write {{f"{field}"}} for the formatted text, or {{SUB}} for the value'

    with pytest.raises(TypeError, match=re.escape(instead)):
        lake.sql(query)


def test_the_error_for_an_equals_sign_names_it(lake):
    """Python turns `{SUB=}` into `SUB={SUB!r}`, so the message has a `!r` that nobody wrote."""
    with pytest.raises(TypeError, match="no conversion, format or `=`"):
        lake.sql(t"SELECT * FROM all_files WHERE {SUB=}")


@pytest.mark.parametrize(
    ("query", "instead"),
    [
        (t"SELECT {SUB}", "{sub} in a t-string"),
        (select(literal(SUB)), "AllFiles.sub == sub in a SQLAlchemy statement"),
        (text("SELECT :sub"), "text(...).bindparams(sub=sub)"),
    ],
    ids=["t-string", "SQLAlchemy", "text"],
)
def test_params_beside_a_query_that_holds_its_values_are_refused(lake, query, instead):
    with pytest.raises(TypeError, match=re.escape(instead)):
        lake.sql(query, [99])


def test_empty_params_beside_a_tstring_are_allowed(lake):
    """A function that passes its own `params=()` on needs no case for a t-string."""
    bound = lake.sql(t"SELECT {SUB}", ())

    assert bound.item() == SUB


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
# DuckDB hands one over as a type that Polars cannot import, so the query turns it into a number
# first. The values that no duration can hold are in `test_errors.py`.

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
        ("MAP {'gap': INTERVAL 1 HOUR}", {"gap": HOUR}),
        ("MAP {INTERVAL 1 HOUR: 'gap'}", {HOUR: "gap"}),
        ("MAP {'gaps': MAP {1: [INTERVAL 1 HOUR]}}", {"gaps": {1: [HOUR]}}),
        ("""{'a "b"': INTERVAL 1 HOUR, 'n': 2}""", {'a "b"': HOUR, "n": 2}),
        ("row(INTERVAL 1 HOUR, 2)", {"element1": HOUR, "element2": 2}),
        ("NULL::STRUCT(gap INTERVAL)", None),
        ("{'gap': INTERVAL 1 HOUR, 'none': MAP {}}", {"gap": HOUR, "none": []}),
        # A count of nanoseconds, as Arrow has for an INTERVAL, would end at 292 years.
        ("to_hours(293 * 365 * 24)", timedelta(days=293 * 365)),
    ],
)
def test_an_interval_is_a_timedelta_at_any_depth(lake, interval, expected):
    """`list(a - b)` collects one per run, so the top level of a column is not enough."""
    df = lake.sql(f"SELECT {interval} AS found")

    assert df.to_dicts() == [{"found": expected}]


def test_an_interval_beside_a_column_that_differs_in_case(lake):
    """Polars takes `gap` and `GAP` for two names, and DuckDB for one."""
    df = lake.sql("SELECT INTERVAL 1 HOUR AS gap, 1 AS GAP")

    assert df.to_dicts() == [{"gap": HOUR, "GAP": 1}]


def test_an_interval_column_without_rows_is_a_duration(lake):
    """A column has the same type whether or not the query finds anything."""
    df = lake.sql("SELECT INTERVAL 1 HOUR AS gap WHERE false")

    assert df.schema == {"gap": pl.Duration("us")}


@pytest.mark.parametrize("name", ["^gap$", "*"], ids=["pattern", "star"])
def test_an_interval_can_have_a_name_that_polars_takes_for_a_pattern(lake, name):
    df = lake.sql(f'SELECT INTERVAL 1 HOUR AS gap, INTERVAL 1 HOUR AS "{name}"')

    assert df[name].to_list() == [HOUR]


def test_an_interval_can_have_a_name_with_a_quote(lake):
    df = lake.sql('SELECT INTERVAL 1 HOUR AS "the ""gap"""')

    assert df.columns == ['the "gap"']


def test_a_comment_can_follow_the_last_semicolon(lake):
    """The query is nested in another one if its result has an ``INTERVAL``."""
    gap = lake.sql("SELECT /* 3600 s, or 3600000000 µs */ INTERVAL 1 HOUR AS gap; -- one hour")

    assert gap.item() == HOUR
