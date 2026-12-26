"""One HCP subject, from the `hcp` layout to the answers that Python gives about it.

The subject is written to the paths that the layout renders, indexed with the `hcp` adapter, and
opened. No file in it has a BIDS name, so everything below depends on what the adapter says: which
concepts a file has, and which images its motion and its events are about.
"""

from __future__ import annotations

import math
from collections.abc import Callable
from pathlib import Path

import bidslake
import pytest

SUBJECT = "000001"

#: The placeholders of the roles below, for one run and one contrast.
BINDINGS = {
    "id": SUBJECT,
    "hemi": "L",
    "run": "tfMRI_WM_LR",
    "highpass": "hp2000",
    "condition": "0bk_body",
    "task": "WM",
    "smoothing": "s2",
    "contrast": "1",
    "stat": "cope",
}

#: What each file holds. Only those that a table is read from need anything.
CONTENTS = {
    "t1w": "",
    "midthickness": "",
    "bold": "",
    "bold_cifti_clean": "",
    "motion": "0 0 0 0 0 0 0 0 0 0 0 0\n0.1 0 0 1.8 0 0 0.1 0 0 1.8 0 0\n",
    "motion_relative_rms": "0\n0.05\n",
    "events": "48\t27.5\t1\n8\t27.5\t1\n",
    "contrasts": "BODY\n",
    "contrast_map": "",
}


@pytest.fixture(scope="module")
def subject(tmp_path_factory: pytest.TempPathFactory) -> bidslake.LayoutAt:
    """The files of one subject, where the layout puts them."""
    root = tmp_path_factory.mktemp("hcp")
    at = bidslake.layout("hcp").under(root / SUBJECT, **BINDINGS)
    for role, content in CONTENTS.items():
        at.mkdir(role).write_text(content)
    return at


@pytest.fixture(scope="module")
def hcp_lake(
    subject: bidslake.LayoutAt,
    tmp_path_factory: pytest.TempPathFactory,
    bidslake_cli: Callable[..., None],
):
    db = tmp_path_factory.mktemp("db") / "hcp.duckdb"
    root = Path(subject.root).parent
    adapters = ("--adapter", "hcp", "--adapter", "freesurfer")
    bidslake_cli("index", "-i", root, "-o", db, "--dataset-id", "hcp", *adapters)
    with bidslake.open(str(db)) as lake:
        yield lake


@pytest.mark.parametrize(
    ("role", "concepts"),
    [
        ("t1w", {"datatype": "anat", "suffix": "T1w", "desc": "preproc"}),
        # The name has dots before its extension, and BIDS would start it at the first one.
        ("midthickness", {"suffix": "midthickness", "hemi": "L", "extension": ".surf.gii"}),
        ("bold", {"suffix": "bold", "task": "WM", "dir": "LR", "desc": "preproc", "res": "2"}),
        ("bold_cifti_clean", {"desc": "MSMAllhp2000clean", "extension": ".dtseries.nii"}),
        ("contrast_map", {"suffix": "statmap", "contrast": "1", "stat": "cope"}),
    ],
)
def test_a_rendered_path_has_its_concepts(
    hcp_lake: bidslake.BidsLake,
    subject: bidslake.LayoutAt,
    role: str,
    concepts: dict[str, str],
) -> None:
    (file,) = (f for f in hcp_lake.get(sub=SUBJECT) if f.local_path == subject[role].resolve())

    found = {name: file.entities.get(name) for name in concepts}

    assert found == concepts


@pytest.fixture(scope="module")
def run(hcp_lake: bidslake.BidsLake) -> bidslake.BidsFile:
    """The preprocessed run, found as one of fMRIPrep's would be."""
    (file,) = hcp_lake.get(suffix="bold", task="WM", space="MNI152NLin6Asym", desc="preproc")
    return file


def test_a_run_finds_its_events(run: bidslake.BidsFile) -> None:
    events = run.get_events()

    assert events.select("onset", "duration", "trial_type").rows() == [
        (8.0, 27.5, "0bk_body"),
        (48.0, 27.5, "0bk_body"),
    ]


def test_a_run_finds_its_motion(run: bidslake.BidsFile) -> None:
    motion = run.get_described_by("hcp_confounds")

    assert motion["rmsd"].to_list() == [0.0, 0.05]


def test_rotations_are_in_radians(hcp_lake: bidslake.BidsLake, run: bidslake.BidsFile) -> None:
    """HCP writes degrees, and the `timeseries` view has the unit of fMRIPrep's confounds."""
    volumes = hcp_lake.table("timeseries").pl().filter(file_id=run.file_id)

    assert volumes["rot_x"].to_list() == [0.0, pytest.approx(math.pi / 100)]


def test_labels_are_explained(hcp_lake: bidslake.BidsLake) -> None:
    meanings = hcp_lake.table("descriptions").pl().filter(dataset_id="hcp")

    assert "desc-MSMAllhp2000clean" in meanings["desc_id"].to_list()
