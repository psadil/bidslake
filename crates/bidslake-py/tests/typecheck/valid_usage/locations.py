"""Any kind of path is a valid location (asserted by test_typing).

Only `ty` can tell. At runtime, a `Path` opens a catalog whatever the annotation says.
"""

from __future__ import annotations

import os

import bidslake
from bidslake import stubgen
from upath import UPath


def use(location: str | os.PathLike[str] | UPath) -> None:
    bidslake.open(location, base_dir=location, root_override={"study": location})
    bidslake.BidsLake(location, base_dir=location, root_override={"study": location})
    bidslake.to_uri(location)
    stubgen.generate(location)
