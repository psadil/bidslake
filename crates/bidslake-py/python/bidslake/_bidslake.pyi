"""Type stub for the compiled PyO3 extension module `bidslake._bidslake`.

Type checkers cannot see into a native `.so`, so this thin stub describes its
surface. It is the *only* hand-maintained stub in the package (Phase 3 can
generate it). Keep it in sync with `crates/bidslake-py/src/lib.rs`.
"""

from __future__ import annotations

def resolve_uri(root_uri: str, file_path: str) -> str: ...
def file_id(dataset_id: str, root_uri: str, file_path: str) -> str: ...

class PyLayout:
    """A compiled, validated layout (see `bidslake.layouts`).

    Constructing it runs the round-trip check against the layout's term map, so an
    invalid or drifted layout raises here.
    """

    def __init__(self, name: str) -> None: ...
    def roles(self) -> list[str]: ...
    def term_map(self) -> str: ...
    def description(self, role: str) -> str | None: ...
    def render(self, role: str, bindings: dict[str, str]) -> str | None: ...
    def present(
        self, root: str, bindings: dict[str, str]
    ) -> list[tuple[str, bool, int | None, int | None]]: ...
