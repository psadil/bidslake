"""The connection to a catalog: what `bidslake._engine` adds to DuckDB's own Python client.

Left alone, the client would do each of these in another way. How a value is bound is in
`test_bind_values.py`, an `INTERVAL` in a result in `test_sql.py`, and the errors of a query in
`test_errors.py`.
"""

from __future__ import annotations

import os
import signal
import subprocess
import sys
import threading
import time
import tomllib
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import MagicMock

import bidslake
import duckdb
import pytest
from bidslake import BidsLake
from bidslake._engine import Engine


def test_the_client_is_not_older_than_the_duckdb_that_writes_catalogs(repo_root):
    """An older one may not be able to read them. `duckdb-rs` spells DuckDB 2.0.1 as 1.20001.0."""
    packages = tomllib.loads((repo_root / "Cargo.lock").read_text())["package"]
    (writes,) = (p["version"].split(".") for p in packages if p["name"] == "duckdb")
    manifest = tomllib.loads((repo_root / "crates/bidslake-py/pyproject.toml").read_text())
    (reads,) = (d for d in manifest["project"]["dependencies"] if d.startswith("duckdb"))

    major, minor, patch = map(int, reads.removeprefix("duckdb>=").split("."))

    assert [1, 10_000 * major + 100 * minor + patch] >= [int(n) for n in writes[:2]]


# -- opening a catalog --------------------------------------------------------


@pytest.fixture
def make_catalog(tmp_path: Path) -> Callable[..., Path]:
    """Write a DuckDB file with one table and one row. None of this depends on what it holds."""

    def make(name: str, table: str = "runs", x: int = 1) -> Path:
        path = tmp_path / name
        with duckdb.connect(path) as con:
            con.execute(f"CREATE TABLE {table} AS SELECT {x} AS x")
        return path

    return make


@pytest.fixture
def catalog(make_catalog) -> Path:
    return make_catalog("study.duckdb")


@pytest.fixture
def small_lake(catalog):
    """A lake of its own for each test, which can change the connection."""
    with bidslake.open(catalog) as lake:
        yield lake


@pytest.mark.parametrize(
    "name", ["memory.duckdb", "main.duckdb", "temp.duckdb", "a.b.duckdb", "it's.duckdb", 'a"b']
)
def test_a_catalog_can_have_any_name(make_catalog, name):
    """DuckDB names the database after the file, and has one called `memory` itself."""
    path = make_catalog(name)

    with bidslake.open(path) as lake:
        tables = lake.tables()

    assert tables == ["runs"]


def test_a_new_lake_reads_the_catalog_that_is_there_now(make_catalog, catalog):
    """`duckdb.connect` would share the database of the first lake, which is the old file."""
    first = bidslake.open(catalog)
    make_catalog("new.duckdb", x=2).replace(catalog)

    with bidslake.open(catalog) as second:
        x = second.table("runs").pl().item()

    assert x == 2
    first.close()


@pytest.mark.parametrize(
    ("first", "second"), [(False, False), (False, True), (True, False)], ids=str
)
def test_a_lake_that_writes_is_the_only_one_of_its_catalog(catalog, first, second):
    """Side by side in one process, each would overwrite or miss what the other one changes."""
    with (
        bidslake.open(catalog, read_only=first),
        pytest.raises(RuntimeError, match="already open in this process"),
    ):
        bidslake.open(catalog, read_only=second)


def test_a_closed_lake_makes_room_for_one_that_writes(catalog):
    """In a notebook, this is how to get from reading a catalog to changing it."""
    bidslake.open(catalog).close()

    with bidslake.open(catalog, read_only=False) as lake:
        inserted = lake.sql("INSERT INTO runs VALUES (2)").item()

    assert inserted == 1


#: The steps of an opening. The module's name is also that of a function, so it is looked up here.
OPENING = {
    "arguments": (sys.modules["bidslake.layout"], "to_uri"),
    "catalog": (Engine, "_attach"),
    "version": (BidsLake, "_warn_on_version_mismatch"),
}


@pytest.fixture(params=OPENING)
def kept_error(request, catalog):
    """What a notebook keeps of a failed opening, and with it everything that was there.

    Each step ends with a Ctrl-C here. A wrong argument, or a warning that is an error, fails there.
    """
    owner, step = OPENING[request.param]
    done = getattr(owner, step)

    def stopped(*args):
        done(*args)
        raise KeyboardInterrupt

    with pytest.MonkeyPatch.context() as patch, pytest.raises(KeyboardInterrupt) as error:
        patch.setattr(owner, step, stopped)
        bidslake.open(catalog, read_only=False, base_dir="/data")
    return error


@pytest.mark.usefixtures("kept_error")
def test_a_failed_opening_does_not_keep_the_catalog_open(catalog):
    """Or the next one would say that it is open already."""
    with bidslake.open(catalog, read_only=False) as lake:
        tables = lake.tables()

    assert tables == ["runs"]


def test_a_lake_only_reads_unless_told_otherwise(small_lake):
    with pytest.raises(RuntimeError, match="read-only"):
        small_lake.sql("INSERT INTO runs VALUES (2)")


def test_the_tables_of_an_attached_catalog_are_not_the_lakes(small_lake, make_catalog):
    other = make_catalog("other.duckdb", table="elsewhere")
    small_lake.sql(f"ATTACH '{other}' (READ_ONLY)")

    tables = small_lake.tables()

    assert tables == ["runs"]


def test_the_tables_of_another_schema_are_not_the_lakes(catalog):
    with duckdb.connect(catalog) as con:
        con.execute("CREATE SCHEMA notes; CREATE TABLE notes.todo (x INTEGER)")

    with bidslake.open(catalog) as lake:
        tables = lake.tables()

    assert tables == ["runs"]


def test_a_large_query_puts_its_temporary_files_beside_the_catalog(small_lake, catalog):
    """And not into the folder that the program happens to run in."""
    folder = small_lake.sql("SELECT current_setting('temp_directory')").item()

    assert folder == f"{catalog}.tmp"


def test_a_point_in_time_reads_the_same_on_each_computer(catalog):
    """In a process of its own, because DuckDB looks up the computer's time zone only once."""
    code = "import bidslake, sys; print(bidslake.open(sys.argv[1]).sql(sys.argv[2]).item())"
    query = "SELECT to_timestamp(0)::TIMESTAMP"

    done = subprocess.run(
        [sys.executable, "-c", code, catalog, query],
        env=os.environ | {"TZ": "Asia/Tokyo"},
        capture_output=True,
        text=True,
        check=True,
    )

    assert done.stdout.strip() == "1970-01-01 00:00:00"


# -- one connection -----------------------------------------------------------


def test_a_temporary_table_is_there_for_the_next_query(small_lake):
    """Each query on a cursor of its own would lose it, and anything that was `SET`."""
    small_lake.sql("CREATE TEMP TABLE chosen AS SELECT 7 AS x")

    x = small_lake.table("chosen").pl().item()

    assert x == 7


def test_threads_can_share_a_lake(small_lake):
    """DuckDB refuses a second query on a connection while it runs the first."""
    numbers = range(400)

    with ThreadPoolExecutor(8) as pool:
        answers = pool.map(lambda n: small_lake.sql("SELECT ?", [n]).item(), numbers)

    assert list(answers) == list(numbers)


def test_a_name_in_a_query_is_never_a_python_variable(small_lake):
    """The client would look for a table `duckdb` among the names that `_engine.py` knows."""
    with pytest.raises(RuntimeError, match="Table with name duckdb does not exist"):
        small_lake.sql("SELECT * FROM duckdb")


# -- several statements in one string, or none --------------------------------


@pytest.mark.parametrize(
    "query", ["", " ; ", "-- a comment"], ids=["empty", "semicolon", "comment"]
)
def test_a_query_without_a_statement_has_an_empty_result(small_lake, query):
    df = small_lake.sql(query)

    assert df.shape == (0, 0)


def test_each_statement_runs_before_the_last_which_gets_the_values(small_lake):
    query = "CREATE TEMP TABLE chosen AS SELECT 7 AS x; SELECT x FROM chosen WHERE x = ?"

    x = small_lake.sql(query, [7]).item()

    assert x == 7


def test_the_result_is_that_of_the_last_statement(small_lake):
    """The client would return the rows of the last one that has any, here the first."""
    df = small_lake.sql("SELECT 1 AS x; CREATE TEMP TABLE chosen (x INTEGER)")

    assert df.height == 0


@pytest.fixture
def after_a_typo(small_lake):
    """Two statements went through `sql` at once, and the second can't be read."""
    with pytest.raises(RuntimeError, match="Parser Error"):
        small_lake.sql("CREATE TEMP TABLE chosen AS SELECT 1 AS x; SELEC x FROM chosen")
    return small_lake


def test_nothing_runs_if_one_statement_has_a_typo(after_a_typo):
    tables = after_a_typo.tables()

    assert tables == ["runs"]


# -- signals ------------------------------------------------------------------

#: Twenty seconds on a fast computer, so a signal always comes while it runs.
LONG_QUERY = "SELECT count(*) FROM range(20_000_000_000) WHERE range % 7 = 3"
#: The rows of the first one, which nobody reads, would stay open and block all later queries.
TWO_QUERIES = "SELECT md5(range::VARCHAR) FROM range(1_000_000_000); SELECT 1"


@pytest.fixture(params=[LONG_QUERY, TWO_QUERIES], ids=["one query", "two queries"])
def after_ctrl_c(request, small_lake):
    """The lake after a Ctrl-C, 0.3 s into a long query, and the seconds that the query ran."""
    # With more threads, DuckDB may first finish what one of the others has begun.
    small_lake.sql("SET threads = 1")
    # A shell that runs the tests in the background makes them ignore Ctrl-C.
    handler = signal.signal(signal.SIGINT, signal.default_int_handler)
    ctrl_c = threading.Timer(0.3, signal.raise_signal, [signal.SIGINT])
    start = time.monotonic()
    ctrl_c.start()
    try:
        with pytest.raises(KeyboardInterrupt):
            small_lake.sql(request.param)
    finally:
        ctrl_c.cancel()
        signal.signal(signal.SIGINT, handler)
    return small_lake, time.monotonic() - start


def test_ctrl_c_stops_a_query(after_ctrl_c):
    _, seconds = after_ctrl_c

    assert seconds < 10


def test_the_lake_still_works_after_ctrl_c(after_ctrl_c):
    lake, _ = after_ctrl_c

    answer = lake.sql("SELECT 1").item()

    assert answer == 1


def test_ctrl_c_while_a_catalog_opens_is_a_keyboard_interrupt(catalog, monkeypatch):
    """DuckDB's client makes this error of it, which a program could catch and go on."""
    client = MagicMock()
    client.execute.side_effect = RuntimeError("Query interrupted")
    monkeypatch.setattr(duckdb, "connect", lambda: client)

    with pytest.raises(KeyboardInterrupt):
        bidslake.open(catalog)


def test_ctrl_c_does_not_keep_the_lock(small_lake, monkeypatch):
    """Python lets it in right after `with` took one. Each lazy table would then wait forever."""
    lock = MagicMock()
    lock.acquire.side_effect = lock.__enter__.side_effect = KeyboardInterrupt
    monkeypatch.setattr(small_lake._lake, "_lock", lock)

    with pytest.raises(KeyboardInterrupt):
        small_lake.sql("SELECT 1")

    assert lock.release.called


def test_ctrl_c_can_come_while_another_thread_has_the_lock(small_lake, monkeypatch):
    lock = MagicMock()
    lock.acquire.side_effect = KeyboardInterrupt
    lock.release.side_effect = RuntimeError("cannot release un-acquired lock")
    monkeypatch.setattr(small_lake._lake, "_lock", lock)

    with pytest.raises(KeyboardInterrupt):
        small_lake.sql("SELECT 1")


def run_program(code: str) -> subprocess.CompletedProcess:
    """In a process of its own, which can be given a time limit, and whose output can be read."""
    return subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60)


@pytest.fixture(scope="module")
def slow_program() -> subprocess.CompletedProcess:
    """A program whose query takes some seconds, and whose signal handler uses the same lake."""
    return run_program("""
import bidslake, signal
lake = bidslake.open(":memory:", read_only=False)
def handler(*_):
    for call in (lake.tables, lake.close):
        try:
            call()
        except RuntimeError as error:
            print(error)
signal.signal(signal.SIGALRM, handler)
signal.setitimer(signal.ITIMER_REAL, 0.3)
lake.sql("SELECT count(*) FROM range(3_000_000_000) WHERE range % 7 = 3")
""")


def test_a_signal_handler_can_not_wait_for_the_query_it_interrupts(slow_program):
    """Python runs it in the thread that runs the query, so a plain lock would block forever."""
    refused = [line.split(": Resource In Use")[0] for line in slow_program.stdout.splitlines()]

    assert refused == ["running the query", "closing the catalog"]


def test_a_slow_query_prints_no_progress_bar(slow_program):
    """DuckDB shows one after two seconds, in a notebook and into a pipe as well."""
    assert (slow_program.stdout.count("\n"), slow_program.stderr) == (2, "")


def test_a_program_can_end_while_a_thread_runs_a_query():
    """The client stops the query, and Python can crash if the thread then prints an error."""
    done = run_program(f"""
import bidslake, threading, time
lake = bidslake.open(":memory:", read_only=False)
threading.Thread(target=lake.sql, args=["{LONG_QUERY}"], daemon=True).start()
time.sleep(0.5)
""")

    assert (done.returncode, done.stderr) == (0, "")
