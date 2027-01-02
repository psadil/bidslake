# ADR 0008 — The Python package uses DuckDB's own client

```
ADR: 0008
Title: The Python package uses DuckDB's own client
Status: Provisional
Type: Design
Created: 02-Jan-2027
Requires: 0006
```

## Abstract

`bidslake-py` opens a catalog with `duckdb`, DuckDB's own Python client. The client binds the values
of a query, runs it, and hands the result to Polars over Arrow. `bidslake._engine` is the only
module that talks to it. It holds what the client leaves to its callers: how a lake is opened, the
few values and results that the client would change or refuse, and errors that don't depend on
DuckDB's classes.

The compiled extension stays, without a DuckDB inside it. It has what must agree with the index to
the last byte: the id of a file, and layouts.

So a catalog is read by the DuckDB that is installed beside the package, and not by the one that
wrote it. The package asks for a version that is at least as new as the one in `bidslake`, and a
test compares the two.

## Motivation

A query crosses two borders. Python's values become DuckDB's on the way in, and DuckDB's results
become Polars' on the way out. Each border is a table with one entry per type, and each release of
DuckDB, Polars or Arrow can change an entry.

A wrong entry is mostly silent. Bound as a `DOUBLE`, a `Decimal` makes `0.1 + 0.2 = 0.3` false, and
most integers above 2^53 come back as another number. Bound as a `BIGINT`, a small `int` matches no
function that takes an `INTEGER`. A test finds such an entry only if somebody thought of the type.

DuckDB maintains both tables for its own client, which has far more users than this package. A
client of our own means to write them a second time, and to follow each release.

## Rationale

### On a second DuckDB

With DuckDB's client, two versions of DuckDB are in play, because `bidslake` has its own compiled
in. Only one direction is a problem. A newer DuckDB reads the files of an older one, but DuckDB 1.x
can't open what 2.0 writes. That is why there is a minimum and no maximum.

The client also knows which files its process has open, and refuses a second connection if one of
the two writes. A DuckDB inside the extension could not know the files of the caller's own `duckdb`,
nor the other way around. On Linux and macOS, the operating system doesn't help either: it gives a
file lock to the process, so both would get it.

### On a database of its own for each lake

`duckdb.connect(path)` returns a connection to the database that the process already has open for
that path. Two lakes would share most of what one of them `SET`s, and a lake opened after the
catalog was built anew would still read the old file. So each lake opens an empty database in memory
and attaches the catalog to it.

### On one connection

A cursor for each query would let threads query a lake side by side. But temporary tables,
variables, an open transaction and settings such as the time zone belong to a connection, and the
next query would not find them. Since a catalog can be open several times for reading, a thread that
must not wait can open a lake of its own.

### On an `INTERVAL`

DuckDB counts months, days and microseconds apart, and Polars has no type for that. What a catalog
gives is the difference of two timestamps, and that has no months. So the query itself turns an
`INTERVAL` into microseconds, and the column becomes a `Duration`. A month has no fixed length.
DuckDB's `epoch` takes it for 30 days, which nobody would notice in a result, so a month is an error
instead.

### On what stays compiled

`file_id` is a stored key ([ADR 0006](0006-file-registry.md)), and a second implementation in Python
would be a second definition of it. If the two ever differed, an id made in Python would match no
file, without an error. The same holds for a layout, whose names have to agree with the term map
that the index reads ([ADR 0002](0002-adapters-and-layouts.md)). Neither of them needs DuckDB.

## Specification

### 1. The client is not older than the writer

`pyproject.toml` asks for `duckdb` at the version that `bidslake` compiles in, or a newer one.
`test_engine.py` compares it with `Cargo.lock`, so an upgrade of DuckDB in `bidslake` fails until
the minimum follows.

### 2. The extension contains no DuckDB

`bids-core` has `file_id`, and `bidslake` uses the same one. The extension depends on `bids-core`
and `bids-schema`, and not on `bidslake`, so that installing the package doesn't compile DuckDB.

### 3. Opening a lake

- A lake is one connection to an in-memory database of its own, to which the catalog is attached.
  One thread at a time can use it, and the others wait.
- It only reads the catalog, unless asked to write. A file that a query attaches is opened for
  writing, unless `ATTACH` says `(READ_ONLY)`.
- In one process, a catalog can be open several times for reading or once for writing. Anything else
  is an error that says so.
- The time zone is UTC, so that a point in time reads the same on each computer.
- Temporary files go beside the catalog, and not into the folder that the program runs in.
- A name in a query is never looked up among Python's variables.

### 4. Values

DuckDB's client chooses the type, except for these, also inside a list or a mapping:

| Python | DuckDB |
|---|---|
| a `datetime` or `time` with a time zone | an error, because a catalog stores the clock time that each file wrote |
| a `timedelta` | days and microseconds with one sign, as `a - b` has them, because `greatest` compares the days first |
| a `Decimal` with more than 38 digits | an error, because it would be rounded |
| a number of NumPy or PyTorch, except a `longdouble` | as the same number of Python |

A `Decimal` is compared as if its number were written in the query. So DuckDB rounds a text to the
decimal places of the `Decimal`, and `'1.25' = ?` is true for `Decimal("1.3")`. A text or a whole
number with too many digits before the point is an error. With `x::DOUBLE = ?`, neither happens.

### 5. Results

An `INTERVAL` is a `Duration`, at any depth of a list, a struct or a map, and one with months is an
error. Everything else is what Polars makes of DuckDB's result.

Only an `ORDER BY` gives the rows an order. DuckDB keeps none in a join, and a view such as
`timeseries` is one, so the volumes of an image can be mixed up. It also computes a result with all
cores, so the rows can come in another order each time.

One string can hold several statements. DuckDB parses all of them before it runs the first, so that
none has run if one of them has a syntax error. The result is that of the last statement.

### 6. Errors

What DuckDB or Polars says about a query is the text of a `RuntimeError`. A value of a type that
can't be bound is a `TypeError`, and so is one that the table above refuses. Ctrl-C is a
`KeyboardInterrupt`.

## Backwards Compatibility

Catalogs stay as they are. Anything that needs DuckDB 1.x can't be installed beside the package.

## Rejected Ideas

**A client in Rust, inside the extension.** It reads a catalog with the DuckDB that wrote it, and
the caller needs no `duckdb`. But it has to maintain both tables of types, and each install compiles
DuckDB. Handing the result over as Arrow IPC also copies it. For 24 million rows with three columns
of numbers, that takes 0.6 s and 4.0 GB at its peak, against 0.2 s and 0.9 GB with DuckDB's client
(Apple M5 Pro). An Arrow PyCapsule would save the copy, but not the two tables. What speaks for it:
opening a catalog takes 6 ms instead of 9, and beside Python threads that compute, a small query
takes half the time or less. It also collects a result with a single core, so the rows of a join
change their order less often.

**`duckdb-engine`, or another DuckDB dialect for SQLAlchemy.** `BidsLake.sql` takes a SQLAlchemy
statement, and only compiles it. Run by SQLAlchemy, the result would be rows of Python objects,
which Polars would have to take apart again.

**A cursor for each query.** See the Rationale: the next query would not find a temporary table.

**A thread for each query, while the caller waits.** It answers Ctrl-C at once. Without it, DuckDB
looks for a signal only between two pieces of work, and not at all while Polars reads the rows. It
may also first finish what another of its threads has begun, such as the scan of a whole table. But
with such a thread, the caller could also wait forever. In a loop of short queries, about one Ctrl-C
in 6,000 did that, and so did a `__del__` that used the same lake.

**An `INTERVAL` as Polars can read it.** With an environment variable set, Polars takes one for a
struct of months, days and nanoseconds. It would do so in the whole process, for the caller's own
frames as well, and Polars calls it unstable.
