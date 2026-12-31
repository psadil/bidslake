"""What a Python value becomes when it is bound as a SQL parameter.

``py_to_duck_value`` tries the Python scalar types in order and takes the first that fits.
An ``int`` too large for ``i64`` therefore falls past the ``BigInt`` arm into the ``Double``
one, where it is not rejected — it is rounded to the nearest ``f64`` and comes back a
different number than the one that went in.

That matters because ``file_id`` is a ``UBIGINT`` derived from a SHA-256, so half of every
catalog's ids are above ``i64::MAX``. ``WHERE file_id = ?`` returned no rows for them.

Property-based rather than a case table for a reason worth keeping: the boundary anyone
would write by hand, ``2**63``, *passes*. It is exactly representable as an ``f64``, so the
round trip happens to be lossless there. The first value that fails is ``2**63 + 1``,
because ``f64`` spacing at that magnitude is 2048.

This is the other half of a trip docs/adr/0006 already documents. ``file_id`` moved from
``HUGEINT`` to ``UBIGINT`` because ``HUGEINT`` "does not survive the trip to Python" — the
Arrow bridge handed it over as ``Decimal128(38, 0)`` and 41% of the id space fell outside
its own declared type. That fixed the *result* direction. This is the *parameter*
direction, where ``i64`` was exactly as narrow for a ``UBIGINT`` as ``Decimal128`` was for a
``HUGEINT``.

Dates and times had the same gap, only louder. A catalog hands out ``date``, ``datetime`` and
``time`` values, and binding one of them again raised a ``TypeError``.

A small ``int`` had the opposite problem: its type was too wide. As a ``BIGINT`` it matched none
of the functions that take an ``INTEGER``, such as ``round(x, n)``.
"""

from __future__ import annotations

import datetime
from collections.abc import Callable
from zoneinfo import ZoneInfo

import bidslake
import pytest
from bidslake.schema.models import Scans
from hypothesis import example, given
from hypothesis import strategies as st
from sqlalchemy import literal, select

#: DuckDB's ``UBIGINT`` is the unsigned 64-bit range, so everything in it has an exact
#: representation and everything in it must survive the round trip.
UINT64_MAX = 2**64 - 1

#: Each integer type a value can be bound as, with the values that fit it and none before it.
INTEGER_TYPES = {
    "INTEGER": st.integers(-(2**31), 2**31 - 1),
    "BIGINT": st.integers(-(2**63), -(2**31) - 1) | st.integers(2**31, 2**63 - 1),
    "UBIGINT": st.integers(2**63, UINT64_MAX),
    "HUGEINT": st.integers(-(2**127), -(2**63) - 1) | st.integers(2**64, 2**127 - 1),
    "UHUGEINT": st.integers(2**127, 2**128 - 1),
}


@given(n=st.integers(min_value=0, max_value=UINT64_MAX))
@example(n=2**63 + 1)
def test_an_integer_bind_parameter_comes_back_as_the_same_integer(lake, n):
    """The regression: ``2**63 + 1`` bound as a parameter used to come back as ``2**63``.

    The ``@example`` is what makes this able to fail at ``max_examples=1``; the generated
    cases around it are there to catch the next place the fallthrough order goes wrong, not
    to carry this one.
    """
    bound = lake.sql("SELECT ?::UBIGINT AS bound", [n])

    assert bound["bound"][0] == n


@given(typed=st.one_of(*(st.tuples(st.just(kind), ints) for kind, ints in INTEGER_TYPES.items())))
@example(typed=("INTEGER", 2**31 - 1))
@example(typed=("BIGINT", 2**31))
def test_an_integer_binds_as_the_first_type_that_holds_it(lake, typed):
    """The types and their limits are the ones DuckDB's own Python client uses.

    Separate from the round trip above because it is a different failure: a value below
    ``2**53`` survives the ``f64`` arm numerically while still crossing as a ``DOUBLE``, so
    equality alone cannot see that the typed bind was skipped.
    """
    kind, n = typed

    bound = lake.sql("SELECT typeof(?) AS kind", [n])

    assert bound["kind"][0] == kind


@pytest.mark.parametrize(
    "query",
    [("SELECT round(2.26::DOUBLE, ?)", [1]), (t"SELECT round(2.26::DOUBLE, {1})",)],
    ids=["plain SQL", "t-string"],
)
def test_a_small_integer_matches_a_function_that_takes_an_integer(lake, query):
    """The regression: DuckDB has no ``round(DOUBLE, BIGINT)``, and said so.

    It widens an ``INTEGER`` to fit a function, but never narrows a ``BIGINT``. A SQLAlchemy
    statement is not among the forms because it can write a cast of its own, ``?::INTEGER``, which
    would hide the type bound here.
    """
    rounded = lake.sql(*query)

    assert rounded.item() == 2.3


# -- dates, times and durations ----------------------------------------------

#: The three ways to write a query, here one that selects the value it binds. Each has a step of
#: its own before the bind: a t-string's values are taken out of its text, and a statement's out
#: of what SQLAlchemy compiles.
SELECT_THE_VALUE = {
    "plain SQL": lambda value: ("SELECT ? AS bound", [value]),
    "t-string": lambda value: (t"SELECT {value} AS bound",),
    "SQLAlchemy": lambda value: (select(literal(value).label("bound")),),
}


@pytest.mark.parametrize("form", SELECT_THE_VALUE)
@given(value=st.one_of(st.dates(), st.datetimes(), st.times()))
@example(value=datetime.date(1969, 12, 31))
@example(value=datetime.datetime(1969, 12, 31, 23, 59, 59, 999999))
@example(value=datetime.time(23, 59, 59, 999999))
def test_a_date_or_time_comes_back_as_the_same_value(lake, form, value):
    """One example per type, the first two from before 1970, where DuckDB counts backwards.

    Equality is enough to see the type as well: in Python a ``datetime`` never equals the
    ``date`` it falls on, nor a ``str``.
    """
    bound = lake.sql(*SELECT_THE_VALUE[form](value))

    assert bound["bound"][0] == value


#: What a Polars ``Duration`` holds: an ``i64`` of microseconds, 292,271 years either way.
DURATIONS = st.timedeltas(
    min_value=datetime.timedelta(microseconds=-(2**63)),
    max_value=datetime.timedelta(microseconds=2**63 - 1),
)


@pytest.mark.parametrize("form", SELECT_THE_VALUE)
@given(length=DURATIONS)
@example(length=datetime.timedelta(microseconds=-(2**63)))
@example(length=datetime.timedelta(microseconds=2**63 - 1))
def test_a_timedelta_comes_back_as_the_same_value(lake, form, length):
    """The examples are the two ends.

    duckdb-rs takes nanoseconds, and an ``i64`` of those ends at 292 years, so the days are bound
    apart from the rest.
    """
    bound = lake.sql(*SELECT_THE_VALUE[form](length))

    assert bound["bound"][0] == length


@given(length=DURATIONS, a=st.datetimes(), b=st.datetimes())
@example(
    length=datetime.timedelta(seconds=-1),
    a=datetime.datetime(2020, 1, 1, 12, 0, 0),
    b=datetime.datetime(2020, 1, 1, 12, 0, 2),
)
def test_a_timedelta_ranks_against_a_difference_as_in_python(lake, length, a, b):
    """Why the days and the rest are bound with one sign, as DuckDB has them in ``a - b``.

    Python has minus one second as minus one day and 86,399 seconds. ``greatest`` compares the
    days first, so it would put that below the difference in the example, minus two seconds.
    """
    df = lake.sql("SELECT greatest(?, ? - ?) AS longer", [length, a, b])

    assert df["longer"][0] == max(length, a - b)


@pytest.fixture(scope="module")
def scans_lake(tmp_path_factory: pytest.TempPathFactory, bidslake_cli: Callable[..., None]):
    """Two runs, acquired an hour apart. No dataset in the shared catalog has an ``acq_time``."""
    root = tmp_path_factory.mktemp("scans")
    func = root / "sub-01" / "func"
    func.mkdir(parents=True)
    (root / "dataset_description.json").write_text('{"Name":"scans","BIDSVersion":"1.11.1"}')
    for run in (1, 2):
        (func / f"sub-01_task-rest_run-{run}_bold.nii.gz").write_bytes(b"")
    (root / "sub-01" / "sub-01_scans.tsv").write_text(
        "filename\tacq_time\n"
        "func/sub-01_task-rest_run-1_bold.nii.gz\t2020-01-01T09:30:00\n"
        "func/sub-01_task-rest_run-2_bold.nii.gz\t2020-01-01T10:30:00\n"
    )

    db = tmp_path_factory.mktemp("db") / "scans.duckdb"
    bidslake_cli("index", "-i", root, "-o", db)
    with bidslake.open(str(db)) as lake:
        yield lake


@pytest.fixture(scope="module")
def acq_times(scans_lake) -> list[datetime.datetime]:
    """When each of the two runs was acquired, as the catalog hands it out."""
    times = scans_lake.sql("SELECT acq_time FROM scans ORDER BY acq_time")["acq_time"].to_list()
    assert len(times) == 2, "fixture assumption: both runs have a row in `scans`"
    return times


#: The three forms again, as a filter on a column of the catalog.
SCANS_AFTER = {
    "plain SQL": lambda when: ("SELECT acq_time FROM scans WHERE acq_time > ?", [when]),
    "t-string": lambda when: (t"SELECT acq_time FROM scans WHERE acq_time > {when}",),
    "SQLAlchemy": lambda when: (select(Scans.acq_time).where(Scans.acq_time > when),),
}


@pytest.mark.parametrize("form", SCANS_AFTER)
def test_a_time_read_from_the_catalog_filters_the_next_query(scans_lake, acq_times, form):
    """The regression: this raised ``unsupported SQL parameter type: datetime`` in every form."""
    first, second = acq_times

    later = scans_lake.sql(*SCANS_AFTER[form](first))

    assert later["acq_time"].to_list() == [second]


@pytest.fixture(scope="module")
def gap(scans_lake) -> datetime.timedelta:
    """The time between the two runs, as a query returns it."""
    return scans_lake.sql("SELECT max(acq_time) - min(acq_time) FROM scans").item()


#: And as a filter on the difference between two of its rows.
A, B = Scans.__table__.alias("a"), Scans.__table__.alias("b")
SCANS_APART = {
    "plain SQL": lambda gap: (
        "SELECT a.acq_time FROM scans a, scans b WHERE a.acq_time - b.acq_time >= ?",
        [gap],
    ),
    "t-string": lambda gap: (
        t"SELECT a.acq_time FROM scans a, scans b WHERE a.acq_time - b.acq_time >= {gap}",
    ),
    "SQLAlchemy": lambda gap: (select(A.c.acq_time).where(A.c.acq_time - B.c.acq_time >= gap),),
}


@pytest.mark.parametrize("form", SCANS_APART)
def test_a_duration_read_from_the_catalog_filters_the_next_query(scans_lake, acq_times, gap, form):
    """The regression: this raised ``unsupported SQL parameter type: timedelta`` in every form."""
    _, second = acq_times

    apart = scans_lake.sql(*SCANS_APART[form](gap))

    assert apart["acq_time"].to_list() == [second]


@given(
    when=st.builds(
        datetime.datetime.combine, st.dates(), st.times(min_value=datetime.time(microsecond=1))
    )
)
@example(when=datetime.datetime(2020, 1, 1, 12, 30))
def test_a_datetime_does_not_equal_the_date_it_falls_on(lake, when):
    """Why the value is bound with its type, and not as ISO text.

    A bound string takes the type of the other side. Against a ``DATE`` it would lose its time of
    day, so ``ScanDate = ?`` would match the whole day and say nothing.
    """
    same = lake.sql("SELECT ?::DATE = ? AS same", [when.date(), when])

    assert same["same"][0] is False


@given(value=st.one_of(st.datetimes(timezones=st.timezones()), st.times(timezones=st.timezones())))
@example(value=datetime.datetime(2020, 1, 1, tzinfo=datetime.UTC))
@example(value=datetime.time(12, 30, tzinfo=ZoneInfo("Europe/Berlin")))
def test_a_value_with_a_time_zone_is_refused(lake, value):
    """Binding it without the zone would compare two different clocks.

    Berlin's offset depends on the day, so a ``time`` there has a zone but no ``utcoffset()``.
    Python calls such a value naive, and it is refused all the same.
    """
    with pytest.raises(TypeError, match="time zone"):
        lake.sql("SELECT ?", [value])
