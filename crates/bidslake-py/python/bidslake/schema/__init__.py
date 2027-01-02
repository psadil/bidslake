"""Types for a catalog without adapters and overlays, from the BIDS schema this build ships.

`C` has a `pl.col` for each column of each table, `GetFilters` the keywords of `BidsLake.get`, and
`Entity`, `Datatype`, `Suffix` and their neighbours the values that the schema allows. There is a
SQLAlchemy model for each table. `SCHEMA_VERSION` names the version of the schema.

All of it is in `_generated.py`, which `bidslake.stubgen` writes and nobody edits. A test fails when
it doesn't match the catalog that this build makes.
"""

from ._generated import *  # noqa: F403
