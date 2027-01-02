"""What a failed query tells you.

`sibling()`-shaped queries are wide and hand-composed, so a SQL error is the message a user meets
most often. DuckDB says in it what is wrong, and where. These pin that its text survives, and that
it comes as a `RuntimeError`: the classes of DuckDB's client are no part of this package.
"""

from __future__ import annotations

import bidslake
import pytest

#: One mistake per case, with the fragments its message must carry. Each fragment is
#: asserted on its own so a message that loses one still reports what it kept.
BAD_SQL = {
    # The context saying what bidslake was doing, *and* the engine's message naming the table.
    "missing table": ("SELECT * FROM nosuchtable", ["running the query", "nosuchtable"]),
    # DuckDB offers near-misses, which is most of the value of forwarding its text.
    "unknown column": (
        "SELECT nosuchcolumn FROM all_files",
        ["nosuchcolumn", "Binder Error", "LINE 1:"],
    ),
    "syntax": ("SELECT * FROM all_files WHERE", ["Parser Error"]),
    # A join with `SELECT *` has two columns of one name, which a data frame can't have.
    "two columns of one name": ("SELECT 1 AS a, 2 AS a", ["'a'", "more than one"]),
    # Polars panics here, and `except Exception` doesn't catch a panic.
    "a type that Polars lacks": ("SELECT union_value(a := 1) AS u", ["Union", "not supported"]),
    # DuckDB answers this one, and the error is bidslake's: no duration can hold the answer.
    "months": (
        """SELECT INTERVAL 1 MONTH AS "subject's gap\"""",
        ['column "subject\'s gap"', "no fixed length", "a - b", "epoch("],
    ),
    "years": ("SELECT INTERVAL 1 YEAR AS gap", ["no fixed length"]),
    # Almost six million years, where a `Duration` ends at 292,271.
    "too many days": ("SELECT to_days(2147483647) AS days", ["Day to Microseconds"]),
}

MESSAGE_FRAGMENTS = [(case, frag) for case, (_, frags) in BAD_SQL.items() for frag in frags]


@pytest.fixture(scope="module")
def sql_error_messages(lake) -> dict[str, str]:
    """The message each mistake raises.

    `pytest.raises` here rather than in the tests is what keeps them honest: a statement
    that stopped raising fails the whole family loudly, instead of leaving assertions that
    silently never run.
    """
    messages = {}
    for case, (sql, _) in BAD_SQL.items():
        with pytest.raises(RuntimeError) as exc:
            lake.sql(sql)
        messages[case] = str(exc.value)
    return messages


@pytest.mark.parametrize(("case", "fragment"), MESSAGE_FRAGMENTS)
def test_the_message_carries_the_engines_diagnostic(sql_error_messages, case, fragment):
    assert fragment in sql_error_messages[case]


def test_an_error_in_a_transaction_says_that_it_needs_a_rollback(tmp_path):
    """For a query of a view, `sql` of DuckDB's client says "Interrupted!" and nothing else."""
    with bidslake.open(tmp_path / "new.duckdb", read_only=False) as lake:
        lake.sql("CREATE VIEW one AS SELECT 1 AS x; BEGIN")
        with pytest.raises(RuntimeError, match="no such number"):
            lake.sql("SELECT error('no such number')")

        with pytest.raises(RuntimeError, match="please ROLLBACK"):
            lake.table("one").pl()


# -- failures that are not a query -------------------------------------------


@pytest.fixture
def open_failure(tmp_path) -> tuple[str, str]:
    """The path asked for, and the message `open` raised for it."""
    missing = tmp_path / "does-not-exist.duckdb"
    with pytest.raises(RuntimeError) as exc:
        bidslake.open(str(missing))
    return str(missing), str(exc.value)


def test_open_failure_names_the_path(open_failure):
    path, message = open_failure

    assert path in message


def test_open_failure_says_what_it_was_doing(open_failure):
    _, message = open_failure

    assert "opening DuckDB database" in message


def test_closed_handle_is_its_own_message(lake_db):
    lake = bidslake.open(str(lake_db))
    lake.close()

    with pytest.raises(RuntimeError, match=r"operation on closed BidsLake"):
        lake.sql("SELECT 1")


# -- the typed accessors ------------------------------------------------------


@pytest.fixture(scope="module", params=["table", "columns"])
def unknown_table_message(request: pytest.FixtureRequest, lake) -> str:
    """Neither `table()` nor `columns()` reaches DuckDB with a bad name."""
    with pytest.raises(KeyError) as exc:
        getattr(lake, request.param)("nosuchtable")
    return str(exc.value)


def test_the_accessor_names_the_table_asked_for(unknown_table_message):
    assert "nosuchtable" in unknown_table_message


def test_the_accessor_lists_what_is_available(unknown_table_message):
    assert "all_files" in unknown_table_message
