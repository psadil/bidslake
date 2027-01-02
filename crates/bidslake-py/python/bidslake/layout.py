"""The BIDSLayout-analog: open a bidslake DuckDB database and query it."""

from __future__ import annotations

import json
import os
import warnings
from collections.abc import Iterator, Mapping, Sequence
from contextlib import suppress
from string.templatelib import Interpolation, Template
from typing import Any, Unpack

# Import the types by name: the `Table.pl`/`Table.lazy` methods would otherwise
# shadow a `pl` module alias inside the class body's annotations.
from polars import DataFrame, LazyFrame
from sqlalchemy.sql import ClauseElement
from upath import UPath

from . import _bidslake
from ._arrow import ipc_to_df
from ._lazy import build_lazy
from ._sql import ALL_FILES, compile_statement, quote_ident
from .file import BidsFile
from .paths import to_text, to_upath, to_uri
from .relations import Relation
from .schema._generated import SCHEMA_VERSION, GetFilters


class Table:
    """A queryable view of one database table, materializable as Polars/Arrow.

    The view may instead be over a derived SQL query, as the wide `files` view is.
    """

    def __init__(self, lake: BidsLake, name: str, *, sql: str | None = None) -> None:
        """Bind a table name to the catalog that will run the query.

        Args:
            lake: The opened catalog the rows are read from.
            name: The table or view name, which is also what `repr` shows.
            sql: A `SELECT` to read instead of the named table, for a derived view.
        """
        self._lake = lake
        self._name = name
        self._sql = sql

    def _base_sql(self) -> str:
        return self._sql if self._sql is not None else f"SELECT * FROM {quote_ident(self._name)}"

    def pl(self) -> DataFrame:
        """The whole table as an eager Polars DataFrame (virtual columns included)."""
        return self._lake._query(self._base_sql(), [])

    def lazy(self) -> LazyFrame:
        """A Polars LazyFrame over the table.

        Backed by a Polars IO source that pushes column projection and limits into DuckDB and
        applies predicates via Polars (see `_lazy`). Projection pushdown is the win for wide
        tables.
        """
        return build_lazy(self._lake, self._base_sql())

    def arrow(self) -> Any:
        """The table as a `pyarrow.Table` (requires pyarrow)."""
        return self.pl().to_arrow()

    def __repr__(self) -> str:
        """The table's name, as `Table('scans')`."""
        return f"Table({self._name!r})"


class BidsLake:
    """An opened bidslake database.

    Exposes each table as a `Table` and the headline `get` iterator that yields `BidsFile`
    handles for files matching BIDS-concept filters.
    """

    def __init__(
        self,
        path: str | os.PathLike[str] | UPath,
        *,
        read_only: bool = True,
        base_dir: str | os.PathLike[str] | UPath | None = None,
        root_override: Mapping[str, str | os.PathLike[str] | UPath] | None = None,
    ) -> None:
        """Open the catalog at `path`.

        Args:
            path: The DuckDB database to open.
            read_only: Open without taking DuckDB's write lock, which is the default; a
                writable handle holds that lock until `close`.
            base_dir: Rebase every root under this parent, keeping the root's own directory
                name.
            root_override: Redirect one root, keyed by its `root_uri` with or without a slash at
                the end, or a whole dataset, keyed by `dataset_id`. A per-root entry wins over a
                per-dataset one, and either wins over `base_dir`. The key of a local root is
                `to_uri` of its path, because a plain path would be taken for an id.
        """
        self._path = to_text(path)
        self._lake = _bidslake.PyLake(self._path, read_only)
        self._col_cache: dict[str, dict[str, str]] = {}
        self._root_uris: dict[str, list[str]] | None = None
        self._sense_fields: dict[str, str] | None = None
        # Path rebasing: a stored `root_uri` is absolute to the ingest host, so a
        # moved dataset (or another machine) needs it redirected at query time.
        self._base_dir = to_uri(base_dir) if base_dir is not None else None
        overrides = {k: to_uri(v) for k, v in (root_override or {}).items()}
        for key in overrides:
            if not isinstance(key, str):
                raise TypeError(
                    f"a key of root_override is a dataset's id or `to_uri` of a root, not {key!r}"
                )
        # A root is looked up as the catalog spells it. The key as given stays as well, because
        # it can be the id of a dataset, which is free text and may contain a URI.
        self._root_override = {to_uri(k): v for k, v in overrides.items() if "://" in k} | overrides
        self._warn_on_version_mismatch()

    # -- lifecycle ---------------------------------------------------------

    def close(self) -> None:
        """Close the underlying DuckDB connection.

        Releases its file handle and — for a `read_only=False` handle — its write lock,
        without waiting for garbage collection. Idempotent; any later query raises
        `RuntimeError`.
        """
        self._lake.close()

    def __enter__(self) -> BidsLake:
        """The lake itself, so `with BidsLake(path) as lake` binds the open handle."""
        return self

    def __exit__(self, *exc: object) -> None:
        """Close on the way out, whether or not the block raised."""
        self.close()

    # -- table access ------------------------------------------------------

    @property
    def all_files(self) -> Table:
        """One row per file the walk saw, with its BIDS concepts.

        The dataset's manifest: data files, sidecars, tabular files, gradients, and the
        documentation a dataset ships. Every file-keyed table joins this on `file_id`.
        """
        return Table(self, ALL_FILES)

    @property
    def scans(self) -> Table:
        """The BIDS `scans.tsv` table: acquisition metadata per data file.

        Not the file registry — that is `all_files`. Keyed by `file_id`, so join it to
        `all_files` to see which file a row is about.
        """
        return Table(self, "scans")

    @property
    def sidecars(self) -> Table:
        """The JSON sidecar fields of each data file, with inheritance already resolved.

        Keyed by `file_id`: one row per described file, holding the nearest-wins merge of
        every sidecar that applies to it, so an inherited `task-*_bold.json` costs no second
        lookup. Schema fields are columns under their BIDS names, with a list or an object as
        JSON text; anything else is JSON in `other_data`. `BidsFile.metadata` is the same
        content for a single file, with the JSON parsed.
        """
        return Table(self, "sidecars")

    @property
    def participants(self) -> Table:
        """The BIDS `participants.tsv` table: one row per person per dataset.

        Keyed by `(dataset_id, participant_id)` rather than by file, so a dataset spread over
        several ingest roots (docs/adr/0005) still lists each person once. `participant_id`
        carries the `sub-` prefix, as it does in the TSV. Declared columns (`age`, `sex`, …)
        are typed; anything else is JSON in `other_data`.
        """
        return Table(self, "participants")

    @property
    def sessions(self) -> Table:
        """The BIDS `sessions.tsv` table: one row per session of one participant.

        Keyed by `(dataset_id, participant_id, session_id)` — entities the file states
        outright, not a `file_id` (docs/adr/0003). Declared columns (`acq_time`, …) are
        typed; anything else is JSON in `other_data`.
        """
        return Table(self, "sessions")

    @property
    def events(self) -> Table:
        """Every task-event row in the catalog, as it is stored.

        Keyed by the `file_id` of the `events.tsv` itself, not of the run it describes: an
        inherited events file is stored once and pointed at each of its runs through
        `file_associations` (docs/adr/0003). `BidsFile.get_events` is that join for one data
        file, ordered by `onset`.
        """
        return Table(self, "events")

    @property
    def files(self) -> Table:
        """One row per walked file, widened with sidecar/participant/dataset columns.

        The whole registry — narrow with `extension` when you mean only the primary data
        files (`datatype` does not discriminate: a sidecar sits in the same datatype
        directory as its image; a non-data file's `sidecar__*`/`scan__*` columns are
        simply NULL). Hides the joins (sidecars and scans by `file_id`; files↔participants by
        `sub`/path-prefix). Joined-table columns are namespaced
        `sidecar__*`/`participant__*`/`dataset__*`/`scan__*` (BIDS's own `__` convention) so
        they never collide with the registry's own columns.

        The order of the rows is not defined, and it depends on the columns that a lazy query
        reads. Sort them before you take a `head`.
        """
        return Table(self, "files", sql=self._files_sql())

    def table(self, name: str) -> Table:
        """A `Table` for any table in the database (validated).

        Raises:
            KeyError: If the database holds no table of that name; the message lists the
                ones it does.
        """
        if name not in self.tables():
            raise KeyError(f"no table {name!r}; available: {sorted(self.tables())}")
        return Table(self, name)

    def tables(self) -> list[str]:
        """Every base table and view in the database."""
        return self._lake.list_tables()

    def resolve(self, dataset_id: str, file_path: str, root_uri: str | None = None) -> UPath:
        r"""One handle that opens the file a registry row names.

        The same resolution `BidsFile.path` uses — honoring `base_dir` and `root_override` —
        but for any row in any table, not just `all_files`.

        Its main use is reading what the catalog deliberately did not store. A table whose
        ingestion policy is `undeclared: catalog` keeps only the columns its schema declares;
        the file on disk stays the record of the rest, and the file registry is the index of
        those files:

            row = (lake.all_files.pl()
                   .filter(pl.col("file_path").str.contains("confounds.tsv"))
                   .row(0, named=True))
            path = lake.resolve(row["dataset_id"], row["file_path"], row["root_uri"])
            full = pl.read_csv(path.open("rb"), separator="\t", null_values="n/a")
            full.select("^a_comp_cor_.*$")   # the columns the catalog did not store

        To learn which names those are without touching disk, read
        `tabular_undeclared_columns`.

        Args:
            dataset_id: The dataset the row belongs to.
            file_path: The row's path, relative to the root it was walked from.
            root_uri: The root the file was walked from. Optional only because a single-root
                dataset has nothing to disambiguate; pass it (every file-keyed row can reach
                it through `file_registry`) for a dataset that spans several roots, which is
                what a study processed one subject at a time falls into (docs/adr/0005).

        Returns:
            A `upath.UPath`. Read through its `.open()` rather than `str(path)`: a `UPath`
            stringifies back to a URI, scheme and all, and going through it is what keeps
            the recipe above working for a remote dataset.
        """
        return to_upath(self._resolve(dataset_id, root_uri, file_path))

    # -- cross-dataset links (docs/adr/0003) -------------------------------

    def datasets(self) -> DataFrame:
        """One row per dataset in the catalog (the `dataset_description` table)."""
        return self._query("SELECT * FROM dataset_description", [])

    def roots(self, dataset_id: str | None = None) -> DataFrame:
        """The ingest roots in this catalog: `(dataset_id, root_uri, tenure)`.

        A dataset may have several (`docs/adr/0005`), so `root_uri` is the only thing that
        says *which tree* a row is about — and `file_path` is meaningless without it.

        `tenure` says what may be concluded from those rows (`docs/adr/0007`). `attached`
        means somebody else writes there and the catalog records what it saw last time it
        looked; `managed` means bidslake owns the storage, so its rows are current by
        construction. The distinction matters most to anything deciding whether work still
        needs doing: a catalog is sound for *finding* work in either tier, and for *skipping*
        it only once an attached root's rows have been confirmed — by `bidslake verify`, or
        by checking the files.

        Pair with `bidslake.to_uri` to scope a query to one tree:

            lake.sql("SELECT ... WHERE root_uri = ?", [bidslake.to_uri(out_dir)])

        A catalog written before `tenure` existed has no such column, and this reads
        `attached` for it rather than failing. That is not leniency for its own sake: the
        write side backfills the same value (`ALTER TABLE … DEFAULT 'attached'`), but only
        `index` runs DDL, and this package opens read-only — so a reader that insisted on the
        column would simply be unable to open an older catalog at all.

        Args:
            dataset_id: One dataset's roots; `None` for every dataset's.
        """
        # Selected as a literal when absent, so the shape of the frame does not depend on how
        # old the catalog is; a caller can always read `tenure`.
        tenure = "tenure" if self._has_column("dataset_roots", "tenure") else "'attached' AS tenure"
        sql = f"SELECT dataset_id, root_uri, {tenure} FROM dataset_roots"
        if dataset_id is None:
            return self._query(f"{sql} ORDER BY dataset_id, root_uri", [])
        return self._query(f"{sql} WHERE dataset_id = ? ORDER BY root_uri", [dataset_id])

    def _has_column(self, table: str, column: str) -> bool:
        """Does `table` carry `column` in *this* catalog?

        Catalogs outlive the schema that built them, and a column added to an existing table
        only reaches an old file through `index`'s DDL. Read paths therefore cannot assume
        the current shape — asking is cheaper than the alternative, which is a `Binder Error`
        surfaced to someone whose only mistake was not re-indexing.
        """
        df = self._query(
            "SELECT 1 FROM duckdb_columns() WHERE table_name = ? AND column_name = ? LIMIT 1",
            [table, column],
        )
        return df.height > 0

    def dataset_relations(self) -> DataFrame:
        """The resolved dataset-to-dataset relations.

        Columns `(from_dataset_id, to_dataset_id, relation, via_identity)`, where `relation`
        is one of `Relation`. Resolved at query time from each dataset's declared
        `SourceDatasets` — order of ingest does not matter.
        """
        self._require_relations()
        return self._query("SELECT * FROM dataset_relations", [])

    def related_datasets(
        self, dataset_id: str, relation: Relation | str | None = None
    ) -> list[str]:
        """The dataset ids related to `dataset_id` by explicit provenance.

        A shared-source link guarantees a shared subject/entity namespace, so a caller can
        then *soundly* match files across the boundary — bidslake resolves the dataset
        relation; the caller does the entity match:

            for other in lake.related_datasets(fp_id, relation=Relation.SHARES_SOURCE):
                lake.get(dataset_id=other, sub=f.sub, ses=f.ses, task=f.task, run=f.run)

        Args:
            dataset_id: The dataset the links start from.
            relation: One kind of link to filter to, e.g. `Relation.SHARES_SOURCE`; `None`
                returns every related dataset.
        """
        self._require_relations()
        sql = "SELECT DISTINCT to_dataset_id FROM dataset_relations WHERE from_dataset_id = ?"
        params: list[Any] = [dataset_id]
        if relation is not None:
            sql += " AND relation = ?"
            params.append(str(relation))
        sql += " ORDER BY to_dataset_id"
        df = self._query(sql, params)
        return list(df["to_dataset_id"]) if df.height else []

    def _require_relations(self) -> None:
        if "dataset_relations" not in self.tables():
            raise RuntimeError(
                "this catalog predates cross-dataset links; run "
                "`bidslake link init <db>` or re-index to add them"
            )

    # -- schema augmentation -----------------------------------------------

    @property
    def overlays(self) -> list[tuple[int, str, str]]:
        """The schema overlays applied when this database was indexed.

        `(index, source, sha256)` in application order — empty if none. Augmented columns and
        tables are queryable with no extra step (`get` and the table accessors validate
        against the live database), so this is for provenance/introspection. For *static*
        typing of augmented columns, generate a project-local module with
        `python -m bidslake.stubgen`.
        """
        return self._lake.overlays()

    @property
    def term_maps(self) -> list[tuple[int, str, str]]:
        """The BEP-043 term maps applied when this database was indexed.

        `(index, source, sha256)` in application order — empty if none. An adapter
        (`--adapter freesurfer`) projects a standardized *non-BIDS* dataset onto BIDS
        concepts via a term map, declares its tables via a BIDS overlay (see `overlays`), and
        its read/catalog policy via an ingestion schema (see `ingestion`). The resulting
        tables are queryable with no extra step (`lake.table("freesurfer_aparc")`); this is
        for provenance/introspection.
        """
        return self._lake.term_maps()

    @property
    def ingestion(self) -> list[tuple[int, str, str]]:
        """The ingestion schemas applied when this database was indexed.

        `(index, source, sha256)` in application order — empty if none.
        """
        return self._lake.ingestion()

    def effective_schema(self) -> dict[str, Any] | None:
        """The full effective (base + overlays) BIDS schema stamped into the database.

        Every database embeds its schema, so this recovers exactly what the catalog was built
        from.

        Returns:
            The schema as parsed JSON, or `None` for a database that predates the stamp.
        """
        raw = self._lake.effective_schema()
        return json.loads(raw) if raw is not None else None

    # -- the headline iterator --------------------------------------------

    def get(
        self,
        *,
        table: str = ALL_FILES,
        **filters: Unpack[GetFilters],
    ) -> Iterator[BidsFile]:
        """Yield a `BidsFile` for each file that matches `filters`.

        **Every file the walk saw**, not only the imaging ones: a `*_bold.nii.gz` and the
        `*_bold.json` beside it are both files here. Narrow with `extension` when you mean
        one format, or `datatype` when you mean the files under a datatype. There is one
        registry, and which slice of it you want is yours to say:

            lake.get(task="rest", suffix="bold", extension=".nii.gz")

        Args:
            table: Only files with a row in this table, such as `events`. A filter can then name
                its columns too, and one row that matches is enough.
            **filters: One keyword per column (BIDS entity, `datatype`/`suffix`/`extension`/
                `modality`, or `dataset_id`). A scalar matches by equality, a sequence by
                `IN (...)`, and `None` by `IS NULL`, alone or in a sequence — so `ses=None`
                selects sessionless files, and `ses=["01", None]` those of session 01 as well.
                With no filters, every file of every dataset in the database.

        Yields:
            Each file once, in no particular order, carrying its BIDS concepts and a path
            already resolved through `base_dir`/`root_override`. For the values in its rows,
            ask the table:

                lake.sql("SELECT * FROM events WHERE file_id = ?", [f.file_id])

        Raises:
            KeyError: If there is no such table or column, or if the rows of the table aren't
                about files, as in `participants`.

        Note:
            The result set is materialized in full (the Arrow-IPC buffer is read into a
            Polars frame) before any row is yielded, so peak memory is the whole result set —
            the generator form is for ergonomics, not streaming. Genuine streaming awaits the
            PyCapsule bridge (see `src/lib.rs`).
        """
        registry, own = self._columns(ALL_FILES), self._columns(table)
        if "file_id" not in own:
            raise KeyError(
                f"table {table!r} has no `file_id`, so `get` can't tell which files it is about"
            )
        for key in filters:
            if key not in registry and key not in own:
                available = sorted(registry.keys() | own.keys())
                raise KeyError(f"column {key!r} not in table {table!r}; available: {available}")
        where, params = self._where(filters, "" if table == ALL_FILES else "_t.")
        if table != ALL_FILES:
            # The cast is for a table of your own that holds the ids as text.
            file_id = f"_t.file_id::{registry['file_id']}"
            # A column that both have, such as `status`, is the one of `table`.
            others = "".join(f", _f.{quote_ident(key)}" for key in filters if key not in own)
            join = f"{quote_ident(table)} _t JOIN {ALL_FILES} _f ON _f.file_id = {file_id}"
            # The filters stay outside the join, or DuckDB tries them on files without a row in the
            # table as well, and `sub=1` fails on a word such as `emptyroom`.
            ids = f"SELECT {file_id} FROM (SELECT _t.*{others} FROM {join}) _t WHERE {where}"
            where = f"file_id IN ({ids})"
        df = self._query(f"SELECT * FROM {ALL_FILES} WHERE {where}", params)
        concepts = [c for c in df.columns if c not in self._columns("file_registry")]
        keys = ("dataset_id", "root_uri", "file_path", "file_id")
        for row in df.iter_rows(named=True):
            yield BidsFile(
                **{key: row[key] for key in keys},
                uri=self._resolve(row["dataset_id"], row["root_uri"], row["file_path"]),
                entities={c: row[c] for c in concepts if row[c] is not None},
                lake=self,
            )

    # -- escape hatch ------------------------------------------------------

    def sql(
        self, query: str | Template | ClauseElement, params: Sequence[Any] | None = None
    ) -> DataFrame:
        """Run a query and return the result as Polars.

        The two non-string forms are lowered here and executed by the same Rust engine as a
        plain string, so a query built either way opens no second connection and comes back
        over the same Arrow bridge:

            lake.sql(t"SELECT * FROM all_files WHERE suffix = {suffix}")

            from sqlalchemy import select
            from bidslake.schema.models import AllFiles, Sidecars
            lake.sql(
                select(AllFiles.file_path, Sidecars.RepetitionTime)
                .join(Sidecars, Sidecars.file_id == AllFiles.file_id)
                .where(AllFiles.task == "rest", AllFiles.extension == ".nii.gz")
            )

        That the statement is *compiled* here rather than executed is the whole reason
        SQLAlchemy is a dependency: it is the query builder `get` deliberately is not —
        joins, `OR`, comparisons, subqueries — with none of its session or engine machinery.

        Dates, times and durations are Python's own `date`, `datetime`, `time` and `timedelta`,
        in a result and as a value to bind, so what one query returns can filter the next.

        An `int` that fits 32 bits is bound as an `INTEGER`, which is also the type of a number
        written in the query. Arithmetic between small ones is therefore 32-bit, and raises an
        error if the result does not fit: write `{4 * 1024**3}`, not `{4} * 1024 * 1024 * 1024`.

        A t-string's value is bound as it is, so a number stays a number and a date stays a date.
        A conversion or a format would turn it into text, so either raises an error. Where text
        is meant, write `{f"{sub:0>2}"}` and not `{sub:0>2}`.

        Args:
            query: A plain SQL string; a PEP 750 t-string, whose interpolations are lowered
                to DuckDB bind parameters — never string-concatenated — so values can't
                inject SQL; or a SQLAlchemy statement.
            params: Positional bind parameters, for the plain-string form only. The other two
                hold their own values.

        Returns:
            The whole result set as a Polars DataFrame. An `INTERVAL`, such as the difference of
            two timestamps, is a `Duration` there and a `timedelta` in Python.

        Raises:
            TypeError: If a value has a type that cannot be bound, or is a `datetime` or `time`
                with a time zone. A column holds the clock time that each file wrote, so its
                rows can be in different zones, and there is no one zone to convert the value
                to. Also if an interpolation has a conversion or a format (`{sub=}` has one: it is
                short for `sub={sub!r}`), or if `params` comes with a t-string or a statement.
            RuntimeError: If DuckDB refuses the query, or if an `INTERVAL` in the result has
                months, because a month has no fixed length. `age(a, b)` gives months, and
                `a - b` gives the exact time instead.
        """
        if params and isinstance(query, (Template, ClauseElement)):
            raise TypeError(
                "params are for a plain SQL string only. Any other query holds its own values: "
                "write {sub} in a t-string, AllFiles.sub == sub in a SQLAlchemy statement, and "
                "text(...).bindparams(sub=sub)"
            )
        if isinstance(query, ClauseElement):
            return self._query(*compile_statement(query))
        if isinstance(query, Template):
            text_parts: list[str] = []
            values: list[Any] = []
            for item in query:
                if isinstance(item, Interpolation):
                    formatting = f"!{item.conversion}" if item.conversion else ""
                    formatting += f":{item.format_spec}" if item.format_spec else ""
                    if formatting:
                        field = f"{{{item.expression}{formatting}}}"
                        raise TypeError(
                            f"unsupported SQL parameter {field}: a value is bound as it is, with "
                            f'no conversion, format or `=`. Write {{f"{field}"}} for the formatted '
                            f"text, or {{{item.expression}}} for the value"
                        )
                    text_parts.append("?")
                    values.append(item.value)
                else:
                    text_parts.append(item)
            return self._query("".join(text_parts), values)
        return self._query(query, list(params) if params else [])

    def columns(self, table: str) -> dict[str, str]:
        """The `{column_name: duckdb_type}` mapping of `table`."""
        return dict(self._columns(table))

    # -- internals ---------------------------------------------------------

    def _query(self, sql: str, params: list[Any]) -> DataFrame:
        try:
            return ipc_to_df(self._lake.query_ipc(sql, params))
        except RuntimeError as error:
            # `sibling(via=…)` reads this column. Without it, DuckDB says that a table is missing.
            if "from_root_uri" in str(error):
                error.add_note(
                    "If an older bidslake made this catalog, the next `bidslake index` into it "
                    "brings it up to date."
                )
            raise

    def _columns(self, table: str) -> dict[str, str]:
        cached = self._col_cache.get(table)
        if cached is None:
            # A synthetic relation has no columns of its own to introspect — it has
            # exactly the view's.
            cols = self._lake.columns(table)
            if not cols:
                raise KeyError(f"no table {table!r}; available: {sorted(self.tables())}")
            cached = dict(cols)
            self._col_cache[table] = cached
        return cached

    @staticmethod
    def _where(filters: Mapping[str, Any], prefix: str = "") -> tuple[str, list[Any]]:
        clauses, params = ["TRUE"], []
        for key, val in filters.items():
            ident = prefix + quote_ident(key)
            vals = val if isinstance(val, (list, tuple, set, frozenset)) else [val]
            known = [v for v in vals if v is not None]
            clause = f"{ident} IN ({', '.join('?' * len(known))})" if known else "FALSE"
            if len(known) < len(vals):  # `IN` compares, and nothing equals a NULL
                # Without `IS TRUE`, DuckDB 2.0.1 can lose the `IN` on the key of a join.
                clause = f"({clause} OR {ident} IS NULL) IS TRUE"
            clauses.append(clause)
            params.extend(known)
        return " AND ".join(clauses), params

    def _resolve(self, dataset_id: str, root_uri: str | None, file_path: str) -> str:
        root = self._effective_root(dataset_id, root_uri)
        if root is None:
            return file_path
        return _bidslake.resolve_uri(root, file_path)

    def _effective_root(self, dataset_id: str, root_uri: str | None) -> str | None:
        """The root URI to resolve a file against, honoring `root_override` and `base_dir`.

        `base_dir` rebases under a new parent, keeping the directory name.

        Args:
            dataset_id: The dataset the file belongs to.
            root_uri: The file's own root — a dataset may have several (docs/adr/0005), and
                which one a file belongs to is a property of the file, so it travels with
                the row rather than being looked up per dataset. `None` for a caller that
                has only a dataset, which then resolves only if that dataset has exactly
                one root.
        """
        if root_uri is None:
            roots = self._original_roots().get(dataset_id, [])
            if len(roots) > 1:
                raise ValueError(
                    f"dataset {dataset_id!r} was built from {len(roots)} ingest roots "
                    f"({', '.join(sorted(roots))}); resolving a file needs the root it came "
                    f"from. Pass root_uri=, or root_override={{{dataset_id!r}: <uri>}}."
                )
            root_uri = roots[0] if roots else None
        # A per-root override wins over a per-dataset one, which wins over the stored root.
        if root_uri is not None and root_uri in self._root_override:
            return self._root_override[root_uri]
        if dataset_id in self._root_override:
            return self._root_override[dataset_id]
        if self._base_dir is not None and root_uri is not None:
            name = root_uri.rstrip("/").rsplit("/", 1)[-1]
            # The URI of an S3 folder ends in a slash already, and so does that of `/`.
            return f"{self._base_dir.removesuffix('/')}/{name}"
        return root_uri

    def _original_roots(self) -> dict[str, list[str]]:
        """Every dataset's ingest roots, from `dataset_roots` (docs/adr/0005).

        Read from that table rather than `dataset_description`, which no longer carries a
        `root_uri`: a dataset can have several roots, and one column cannot hold them.
        """
        if self._root_uris is None:
            df = self._query("SELECT dataset_id, root_uri FROM dataset_roots", [])
            roots: dict[str, list[str]] = {}
            for dataset_id, root_uri in zip(df["dataset_id"], df["root_uri"], strict=True):
                roots.setdefault(dataset_id, []).append(root_uri)
            self._root_uris = roots
        return self._root_uris

    # -- BidsFile lazy lookups --------------------------------------------

    def _fields_by_sense(self) -> dict[str, str]:
        """The field each further-sense column of `sidecars` holds: `EchoTime__fmap` → `EchoTime`.

        BIDS defines some fields in two senses, which `sidecars` keeps in two columns: a field's
        own name, and that name plus a context. A file spells both the same way. Read from the
        catalog's own schema rather than split out of the column's name, because an overlay's
        field may have an underscore of its own.
        """
        if self._sense_fields is None:
            schema = self.effective_schema() or {}
            entries = schema.get("objects", {}).get("metadata", {})
            names = {key: entry.get("name", key) for key, entry in entries.items()}
            self._sense_fields = {
                key: name for key, name in names.items() if key.startswith(f"{name}_")
            }
        return self._sense_fields

    def _sidecar_metadata(self, file_id: str) -> dict[str, Any]:
        df = self._query("SELECT * FROM sidecars WHERE file_id = ?", [file_id])
        if df.height == 0:
            return {}
        row = df.row(0, named=True)
        # `other_data` holds custom (non-schema) fields in original BIDS case; the
        # typed columns hold the schema fields (also BIDS-cased). Merge both.
        # It is absent or NULL when the sidecar's ingestion policy is
        # `undeclared: catalog` (fMRIPrep's confounds sidecars, say), in which case the
        # merged metadata is the declared fields only and the file on disk holds the
        # rest — `lake.resolve()` opens it.
        meta: dict[str, Any] = {}
        other = row.get("other_data")
        if other:
            meta.update(json.loads(other))
        # `file_id` is the join key, not a metadata field (docs/adr/0006): skipping it is what
        # keeps the key itself out of the returned mapping, beside `RepetitionTime`.
        fields = self._fields_by_sense()
        types = self._columns("sidecars")
        for key, value in row.items():
            if key in ("file_id", "other_data") or value is None:
                continue
            # A `JSON` column holds any value as JSON. A text column does so with a list or an
            # object only, and can hold a text such as `[SK]`.
            nested = types.get(key) == "VARCHAR" and value.startswith(("[", "{"))
            if nested or types.get(key) == "JSON":
                with suppress(ValueError):
                    value = json.loads(value)
            # A file uses a field in one sense, so no two columns claim the same name.
            meta[fields.get(key, key)] = value
        return meta

    def _rows_for(
        self,
        file_id: str,
        association_type: str,
        table: str | None = None,
        order_by: str | None = None,
    ) -> DataFrame:
        """Rows of the file that *describes* `file_id`, reached through `file_associations`.

        The one shape every such relation takes (docs/adr/0003): the rows are stored once,
        keyed by the describing file, and the edge says which data files they are about. An
        inherited describing file — ds114's root `task-*_events.tsv` over 20 BOLD runs, or
        its `dwi.bval` over 20 images — is one stored copy and N edges, so this is a lookup
        rather than a scan over duplicated rows.

        Args:
            file_id: The described file, whose edges are followed.
            association_type: The edge kind, which names the table by default: a
                schema-declared edge is named for the table it feeds (`events`), and an
                overlay-declared one is namespaced to it (`fmriprep_confounds`), so the map
                is the identity in both cases.
            table: The table to read the rows from, when it is not the one
                `association_type` names.
            order_by: A column of that table to order the rows by.
        """
        tbl = table or association_type
        if tbl not in self.tables():
            # An adapter's table is absent from a catalog built without that adapter, which
            # is a legitimate "no rows" rather than an error.
            return DataFrame()
        sql = (
            f"SELECT t.* FROM file_associations fa "
            f"JOIN {quote_ident(tbl)} t ON t.file_id = fa.target_file_id "
            f"WHERE fa.source_file_id = ? AND fa.association_type = ?"
        )
        if order_by is not None:
            sql += f" ORDER BY t.{quote_ident(order_by)}"
        return self._query(sql, [file_id, association_type])

    def _events_for(self, file_id: str) -> DataFrame:
        # Ordered by `onset`, which is what addresses an event. `events` is declared
        # order-insensitive so its files are read concurrently and it has no `row_idx`;
        # `onset` is the canonical order, and BIDS asks for events.tsv to be written in it.
        return self._rows_for(file_id, "events", order_by="onset")

    def _associated_for(
        self, dataset_id: str, root_uri: str, file_id: str, association_type: str | None
    ) -> list[BidsFile]:
        # `target_file_id` is NULL for a reference to a file this dataset does not ship —
        # a dangling `IntendedFor`, kept deliberately. Those still come back, as a path
        # with no id, because "the sidecar points at something missing" is the answer.
        sql = (
            "SELECT target_file_id, target_file_path, association_type "
            "FROM file_associations WHERE source_file_id = ?"
        )
        params: list[Any] = [file_id]
        if association_type is not None:
            sql += " AND association_type = ?"
            params.append(association_type)
        df = self._query(sql, params)
        out: list[BidsFile] = []
        for row in df.iter_rows(named=True):
            target = row["target_file_path"]
            # The target shares this file's root: an association is resolved within one
            # ingest root, so the source's root is the target's.
            out.append(
                BidsFile(
                    dataset_id=dataset_id,
                    root_uri=root_uri,
                    file_path=target,
                    file_id=row["target_file_id"],
                    uri=self._resolve(dataset_id, root_uri, target),
                    # Entities aren't re-parsed here (the target may not be a data file,
                    # e.g. an events.tsv); callers get the path + association kind.
                    entities={"association_type": row["association_type"]},
                    lake=self,
                )
            )
        return out

    def _files_sql(self) -> str:
        """Build the wide `files` SELECT, namespacing joined columns with `<table>__`."""

        def namespaced(table: str, alias: str, prefix: str, exclude: set[str]) -> str:
            cols = [c for c in self._columns(table) if c not in exclude]
            return ", ".join(f"{alias}.{quote_ident(c)} AS {quote_ident(prefix + c)}" for c in cols)

        # `file_id` is excluded from every joined table: it is the join key, so repeating it
        # under four names would say the same thing four times.
        sidecar_sel = namespaced("sidecars", "sc", "sidecar__", {"file_id"})
        scan_sel = namespaced("scans", "sn", "scan__", {"file_id"})
        participant_sel = namespaced("participants", "p", "participant__", {"dataset_id"})
        dataset_sel = namespaced("dataset_description", "dd", "dataset__", {"dataset_id"})
        parts = ["s.*", scan_sel, sidecar_sel, participant_sel, dataset_sel]
        select = ", ".join(p for p in parts if p)
        return (
            f"SELECT {select} FROM (SELECT * FROM {ALL_FILES}) s "
            "LEFT JOIN scans sn ON sn.file_id = s.file_id "
            "LEFT JOIN sidecars sc ON sc.file_id = s.file_id "
            "LEFT JOIN dataset_description dd ON dd.dataset_id = s.dataset_id "
            "LEFT JOIN participants p ON p.dataset_id = s.dataset_id "
            "AND ('sub-' || s.sub = p.participant_id OR s.file_path LIKE p.participant_id || '/%')"
        )

    def _warn_on_version_mismatch(self) -> None:
        meta = self._lake.meta()
        if meta is None:
            return
        schema_version, _bids_version, _bidslake_version = meta
        if schema_version != SCHEMA_VERSION:
            # Overlays add columns/tables beyond the base types this build ships; the
            # runtime introspection covers them, but static typing wants a regen.
            augmented = (
                " (augmented; run `python -m bidslake.stubgen` for static types)"
                if self._lake.overlays()
                else ""
            )
            warnings.warn(
                f"database indexed with BIDS schema {schema_version}; bidslake is "
                f"typed against {SCHEMA_VERSION}. Column names/types are validated "
                f"at runtime{augmented}.",
                stacklevel=3,
            )

    def __repr__(self) -> str:
        """The database it was opened from, as `BidsLake('study.duckdb')`."""
        return f"BidsLake({self._path!r})"
