"""The generated SQLAlchemy models, and `lake.sql` taking a statement.

These exist for the queries `get()` deliberately cannot express — joins, `OR`,
comparisons, subqueries. The statement is compiled to a string and run by the same Rust
engine as every other query, so none of this opens a second connection.
"""

from __future__ import annotations

import json
from collections.abc import Callable
from datetime import date, datetime

import bidslake
import pytest
from bidslake._sql import compile_statement
from bidslake.schema.models import AllFiles, Base, Events, Participants, Scans, Sidecars
from sqlalchemy import BigInteger, Float, cast, func, literal, or_, select, text


def test_every_catalog_table_has_a_model(lake) -> None:
    """A table that exists in a real catalog must have one, or a query cannot name it.

    The models are generated from the same introspection as `COLUMNS`, so the two cannot
    disagree without one of them being stale.
    """
    mapped = {m.class_.__tablename__ for m in Base.registry.mappers}

    missing = sorted(set(lake.tables()) - mapped)

    assert missing == []


def test_a_column_has_the_type_of_the_values_a_query_returns(lake, mistyped_columns) -> None:
    assert mistyped_columns(Base, lake) == {}


@pytest.fixture(scope="module")
def bold_paths_two_ways(lake):
    """The same query written as a statement and as text."""
    stmt = select(AllFiles.file_path).where(
        AllFiles.suffix == "bold", AllFiles.extension == ".nii.gz"
    )
    from_stmt = lake.sql(stmt)
    from_text = lake.sql(
        "SELECT file_path FROM all_files WHERE suffix = ? AND extension = ?",
        ["bold", ".nii.gz"],
    )
    assert from_stmt.height > 0, "fixture assumption: the catalog holds BOLD data files"
    return from_stmt, from_text


def test_a_statement_runs_through_the_rust_engine(bold_paths_two_ways) -> None:
    """`lake.sql(select(...))` is the same path as `lake.sql("...")`, not a second one.

    That the two agree is the claim, so the pair of calls is one Act.
    """
    from_stmt, from_text = bold_paths_two_ways

    assert from_stmt.equals(from_text)


@pytest.fixture(scope="module")
def join_result(lake):
    """The reason this surface exists: `get()` is one table and conjunction-only."""
    stmt = (
        select(AllFiles.file_path, Sidecars.RepetitionTime)
        .join(Sidecars, Sidecars.file_id == AllFiles.file_id)
        .where(AllFiles.suffix == "bold", AllFiles.extension == ".nii.gz")
    )
    return lake.sql(stmt)


def test_a_join_selects_from_both_tables(join_result) -> None:
    assert join_result.columns == ["file_path", "RepetitionTime"]


def test_a_join_returns_rows(join_result) -> None:
    assert join_result.height > 0


def test_or_and_comparison(lake) -> None:
    """Neither is expressible in `get()`'s filter language, which is `AND` of equalities.

    The three calls make one claim — the disjunction is exactly the two branches.
    """
    stmt = select(AllFiles.file_path).where(
        AllFiles.extension == ".nii.gz",
        or_(AllFiles.suffix == "bold", AllFiles.suffix == "T1w"),
    )

    both = lake.sql(stmt).height
    bold = len(list(lake.get(suffix="bold", extension=".nii.gz")))
    t1w = len(list(lake.get(suffix="T1w", extension=".nii.gz")))

    assert both == bold + t1w


def test_a_generated_model_reaches_the_catalog(lake) -> None:
    """A model attribute names a real column, so a `select` over it runs.

    The keyword-column case the model layer also handles — a column named `from`, which
    cannot be an attribute and is emitted as `from_` — is not reachable from here: the
    bundled schema declares no such column, so it is pinned in `test_overlay.py`, against a
    catalog whose fMRIPrep overlay does.
    """
    rows = lake.sql(select(Participants.participant_id))

    assert rows.height > 0


# -- the type a bound value has in DuckDB -------------------------------------


@pytest.fixture(scope="module")
def dated_lake(tmp_path_factory: pytest.TempPathFactory, bidslake_cli: Callable[..., None]):
    """Two PET scans a year apart: the shared catalog has no `acq_time` and no `ScanDate`."""
    root = tmp_path_factory.mktemp("dated")
    pet = root / "sub-01" / "pet"
    pet.mkdir(parents=True)
    (root / "dataset_description.json").write_text('{"Name":"dated","BIDSVersion":"1.11.1"}')
    scans = "filename\tacq_time\n"
    for run, day in ((1, "2019-06-01"), (2, "2020-06-01")):
        name = f"sub-01_run-{run}_pet"
        (pet / f"{name}.nii.gz").write_bytes(b"")
        (pet / f"{name}.json").write_text(json.dumps({"ScanDate": day}))
        scans += f"pet/{name}.nii.gz\t{day}T09:30:00\n"
    (root / "sub-01" / "sub-01_scans.tsv").write_text(scans)

    db = tmp_path_factory.mktemp("db") / "dated.duckdb"
    bidslake_cli("index", "-i", root, "-o", db)
    with bidslake.open(str(db)) as lake:
        yield lake


@pytest.mark.parametrize(
    ("column", "condition", "expected"),
    [
        (Scans.acq_time, Scans.acq_time > "2020-01-01", datetime(2020, 6, 1, 9, 30)),
        (
            Scans.acq_time,
            Scans.acq_time.between("2020-01-01", "2030-01-01"),
            datetime(2020, 6, 1, 9, 30),
        ),
        (Sidecars.ScanDate, Sidecars.ScanDate > "2020-01-01", date(2020, 6, 1)),
    ],
    ids=["timestamp", "timestamp-between", "date"],
)
def test_a_time_column_is_ordered_against_text(dated_lake, column, condition, expected) -> None:
    """The text is read as a date, as a quoted literal is in plain SQL.

    That takes a bare `$1`. After `$1::VARCHAR` it is text and nothing else, which DuckDB
    compares with a date for equality only.
    """
    later = dated_lake.sql(select(column).where(condition))

    assert later.rows() == [(expected,)]


def test_a_value_has_the_type_it_is_given(lake) -> None:
    """Why the dialect keeps the cast after a `BigInteger`.

    Each of these numbers is bound as an `INTEGER`, which their product does not fit.
    `$1::BIGINT` is what makes them 64-bit.
    """
    product = lake.sql(select(literal(4, BigInteger) * 1024 * 1024 * 1024))

    assert product.item() == 4 * 1024**3


# -- a statement against the same query in plain SQL --------------------------

MEAN_AGE = select(func.avg(Participants.age)).scalar_subquery()
SD_AGE = select(func.stddev(Participants.age)).scalar_subquery()
TEN_SECONDS = func.floor(Events.onset / 10)


@pytest.mark.parametrize(
    ("stmt", "sql"),
    [
        pytest.param(
            select(60 / Sidecars.RepetitionTime).order_by(Sidecars.RepetitionTime),
            'SELECT 60 / "RepetitionTime" FROM sidecars ORDER BY "RepetitionTime"',
            id="division by a float",
        ),
        pytest.param(
            select((Participants.age - MEAN_AGE) / SD_AGE).order_by(Participants.age),
            """SELECT (age - (SELECT avg(age) FROM participants))
                    / (SELECT stddev(age) FROM participants)
               FROM participants ORDER BY age""",
            id="division by a subquery",
        ),
        pytest.param(
            select(
                literal(5) // 2,
                literal(1798000000123456999) // 1000,
                literal(5.5) // 2,
                literal(5) // 0.8,
            ),
            "SELECT 5 // 2, 1798000000123456999 // 1000, floor(5.5 / 2), floor(5 / 0.8)",
            id="floor division",
        ),
        pytest.param(select(cast(literal(0.1), Float)), "SELECT 0.1::DOUBLE", id="cast to a float"),
        pytest.param(
            select(func.count()).where(Sidecars.RepetitionTime.in_([2, 0.8])),
            'SELECT count(*) FROM sidecars WHERE "RepetitionTime" IN (2, 0.8)',
            id="list of a whole number and a fraction",
        ),
        pytest.param(
            select(TEN_SECONDS, func.count()).group_by(TEN_SECONDS).order_by(TEN_SECONDS),
            "SELECT floor(onset / 10) AS bin, count(*) FROM events GROUP BY bin ORDER BY bin",
            id="repeated expression",
        ),
    ],
)
def test_a_statement_computes_what_plain_sql_does(lake, stmt, sql) -> None:
    """The statement is written for PostgreSQL, and DuckDB reads some of that differently."""
    expected = lake.sql(sql)

    computed = lake.sql(stmt)

    assert (computed.dtypes, computed.rows()) == (expected.dtypes, expected.rows())


# -- compilation, which happens without a database ---------------------------


@pytest.fixture(scope="module")
def three_equalities():
    """A statement with three bound values, compiled once."""
    stmt = select(AllFiles.file_path).where(
        AllFiles.sub == "SUBJ", AllFiles.task == "TASK", AllFiles.suffix == "SUFFIX"
    )
    return compile_statement(stmt)


def test_one_placeholder_per_bound_value(three_equalities) -> None:
    sql, _ = three_equalities

    assert sql.count("$") == 3


def test_params_follow_the_placeholders_not_dict_order(three_equalities) -> None:
    """A compiled statement's params come back as a dict.

    Pairing them in any order but `positiontup` binds the wrong value to the wrong `$n`,
    silently.
    """
    _, params = three_equalities

    assert params == ["SUBJ", "TASK", "SUFFIX"]


def test_values_are_never_interpolated_into_the_sql(three_equalities) -> None:
    sql, _ = three_equalities

    assert "SUBJ" not in sql


def test_plus_on_a_timestamp_does_not_join_text() -> None:
    """SQLAlchemy writes an operator by the type of the column, and `+` on a `String` is `||`.

    DuckDB runs that on a `TIMESTAMP` too, so a wrong type gives a wrong answer, not an error.
    """
    sql, _ = compile_statement(select(Scans.acq_time + text("INTERVAL 1 HOUR")))

    assert "acq_time + INTERVAL 1 HOUR" in sql


@pytest.fixture(scope="module")
def compiled_in_clause():
    """`in_()` builds an *expanding* param, and nothing on this path ever expands it.

    SQLAlchemy expands it when it executes the statement, which never happens here.
    Unexpanded, the SQL keeps a literal `__[POSTCOMPILE_x]` token and the param stays one
    nested list, so there is nothing for DuckDB to bind. No `lake` fixture: this needs no
    database, and the guard should still run where the bids-examples submodule is missing.
    """
    return compile_statement(select(AllFiles.file_path).where(AllFiles.suffix.in_(["bold", "T1w"])))


def test_an_expanding_param_is_expanded(compiled_in_clause) -> None:
    sql, _ = compiled_in_clause

    assert "__[POSTCOMPILE" not in sql


def test_an_in_clause_gets_one_placeholder_per_value(compiled_in_clause) -> None:
    sql, _ = compiled_in_clause

    assert sql.count("$") == 2


def test_an_in_clause_binds_a_flat_list(compiled_in_clause) -> None:
    _, params = compiled_in_clause

    assert params == ["bold", "T1w"]


@pytest.fixture(scope="module")
def compiled_empty_in_clause():
    """The empty sequence takes a separate branch.

    SQLAlchemy renders `IN (NULL) AND (1 != 1)` rather than an empty `IN ()`, which is not
    valid SQL. Matching nothing is also what `get()` means by an empty sequence
    (`_compile_filters` emits `FALSE`), so both spellings of the query agree.
    """
    return compile_statement(select(AllFiles.file_path).where(AllFiles.suffix.in_([])))


def test_an_empty_expanding_param_is_expanded(compiled_empty_in_clause) -> None:
    sql, _ = compiled_empty_in_clause

    assert "__[POSTCOMPILE" not in sql


def test_an_empty_in_clause_binds_nothing(compiled_empty_in_clause) -> None:
    sql, params = compiled_empty_in_clause

    assert (sql.count("$"), params) == (0, [])


def test_in_clause_matches_the_same_rows_as_get(lake) -> None:
    """The compiled form has to survive the round trip, not just look right.

    `get()`'s hand-rolled `IN` is the reference, and the statement must select the same
    files. Compared by `file_id` because `file_path` is dataset-relative and collides across
    the fixture's datasets, where a set comparison would quietly dedupe the difference away.

    An empty result would prove nothing, so it is ruled out rather than asserted around.
    """
    stmt = select(AllFiles.file_id).where(AllFiles.suffix.in_(["bold", "T1w"]))

    from_sql = sorted(lake.sql(stmt)["file_id"])
    from_get = sorted(f.file_id for f in lake.get(suffix=["bold", "T1w"]))

    assert from_sql == from_get != []
