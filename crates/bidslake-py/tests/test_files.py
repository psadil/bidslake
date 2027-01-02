"""`lake.files`, one row per file with everything that belongs to it."""

from __future__ import annotations

import datetime
import json

import bidslake
import polars as pl
import pytest

#: Each file of the dataset with its participant. BIDS doesn't allow an id like `01_A`, but it
#: occurs, and then the `sub` of the file is only `01`.
PARTICIPANTS = {
    "dataset_description.json": None,
    "participants.tsv": None,
    "sub-01/sub-01_scans.tsv": "sub-01",
    "sub-01/anat/sub-01_T1w.nii.gz": "sub-01",
    "sub-01_A/anat/sub-01_A_T1w.nii.gz": "sub-01_A",
    "sub-01_A/anat/sub-01_A_T1w.json": "sub-01_A",
    "derivatives/masks/sub-01/anat/sub-01_desc-brain_mask.nii.gz": "sub-01",
}


@pytest.fixture(scope="module")
def odd_ids(bidslake_cli, tmp_path_factory):
    root = tmp_path_factory.mktemp("odd_ids")
    for path in PARTICIPANTS:
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).touch()
    description = {"Name": "odd ids", "BIDSVersion": "1.10.0"}
    (root / "dataset_description.json").write_text(json.dumps(description))
    (root / "participants.tsv").write_text("participant_id\tage\nsub-01\t30\nsub-01_A\t40\n")
    (root / "sub-01_A/anat/sub-01_A_T1w.json").write_text('{"RepetitionTime": 2.5}')
    (root / "sub-01/sub-01_scans.tsv").write_text(
        "filename\tacq_time\nanat/sub-01_T1w.nii.gz\t2020-01-02T03:04:05\n"
    )
    db = root.with_suffix(".duckdb")
    bidslake_cli("index", "--input", root, "--output", db)
    with bidslake.open(db) as lake:
        yield lake


def test_a_file_has_one_row_with_its_own_participant(odd_ids):
    files = odd_ids.files.pl().select("file_path", "participant__participant_id")

    assert sorted(files.rows()) == sorted(PARTICIPANTS.items())


def test_a_file_has_the_values_of_its_own_rows(odd_ids):
    """With a wrong key in a join, the columns are still there, but empty."""
    images = (pl.col("suffix") == "T1w") & (pl.col("extension") == ".nii.gz")
    columns = ["file_path", "scan__acq_time", "sidecar__RepetitionTime", "dataset__Name"]

    files = odd_ids.files.pl().filter(images).select(columns)

    assert sorted(files.rows()) == [
        ("sub-01/anat/sub-01_T1w.nii.gz", datetime.datetime(2020, 1, 2, 3, 4, 5), None, "odd ids"),
        ("sub-01_A/anat/sub-01_A_T1w.nii.gz", None, 2.5, "odd ids"),
    ]
