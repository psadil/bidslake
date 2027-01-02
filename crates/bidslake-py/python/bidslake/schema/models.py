"""SQLAlchemy models for the catalog's tables and views.

For building queries, not for persistence. A statement is compiled to a string and executed on the
lake's own connection, so no `Engine` or `Session` is involved:

    from sqlalchemy import select
    from bidslake.schema.models import AllFiles

    lake.sql(select(AllFiles.file_path).where(AllFiles.task == "rest"))

Declarative classes rather than Core `Table`s because only these are statically
checkable: a type checker rejects `AllFiles.tsk`, while `table.c.tsk` on a Core table
is resolved at runtime and passes silently. Column *values* are checked by neither —
SQLAlchemy types its comparison operators `Any` — which is why `BidsLake.get` and its
`GetFilters` remain the typed path for filtering by value.

A column whose name can't be a Python name (`reaction-time`, fMRIPrep's `from`) gets one that can
(`reaction_time`, `from_`), with the real column name passed to `mapped_column`.

Every model needs a primary key because a declarative mapper requires one. Where the
table declares none — every view here — one is synthesized purely to satisfy that, and
carries no meaning.

These are the tables of the schema *this build ships*. For a catalog an overlay
augmented, use the models `bidslake.stubgen` emits from that database instead; they are
the same classes built from its own stored schema.
"""

from ._generated import *  # noqa: F403
