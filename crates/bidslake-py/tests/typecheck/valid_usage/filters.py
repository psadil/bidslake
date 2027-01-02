"""Filters with a `None`, which selects the files without a value (asserted by test_typing)."""

from __future__ import annotations

import bidslake


def use(lake: bidslake.BidsLake) -> None:
    lake.get(
        ses=None,
        sub=["01", None],
        datatype=["func", None],
        suffix=["bold", None],
        extension=[".nii.gz", None],
        modality=["mri", None],
    )
