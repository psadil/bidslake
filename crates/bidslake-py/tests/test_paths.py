"""Path resolution and root rebasing (base_dir / root_override)."""

from __future__ import annotations

from pathlib import Path

import bidslake
import polars as pl
import pytest
from upath import UPath


def test_default_resolves_to_existing_file(lake):
    f = next(lake.get(task="rest", suffix="bold", dataset_id="ds210"))

    assert f.local_path.exists()


def test_root_override_redirects_one_dataset(lake_db):
    lake = bidslake.open(str(lake_db), root_override={"ds210": "/relocated/ds210"})

    f = next(lake.get(suffix="bold", dataset_id="ds210"))

    assert f.uri == f"file:///relocated/ds210/{f.file_path}"


@pytest.mark.parametrize(
    ("base_dir", "parent"),
    [
        ("/mnt/data", "file:///mnt/data"),
        ("/", "file://"),
        ("s3://bucket/data", "s3://bucket/data"),
        (UPath("s3://bucket/data"), "s3://bucket/data"),
    ],
)
def test_base_dir_rebases_keeping_dataset_name(lake_db, base_dir, parent):
    lake = bidslake.open(str(lake_db), base_dir=base_dir)

    f = next(lake.get(suffix="bold", dataset_id="ds210"))

    assert f.uri == f"{parent}/ds210/{f.file_path}"


def test_root_override_wins_over_base_dir(lake_db):
    lake = bidslake.open(
        str(lake_db), base_dir="/mnt/data", root_override={"ds210": "s3://bucket/ds210"}
    )

    f = next(lake.get(suffix="bold", dataset_id="ds210"))

    assert f.uri == f"s3://bucket/ds210/{f.file_path}"


# -- the spelling of a root ---------------------------------------------------


@pytest.mark.parametrize(
    ("location", "root_uri"),
    [
        ("s3://bucket/study", "s3://bucket/study/"),
        ("s3://bucket/study/", "s3://bucket/study/"),
        ("s3://bucket", "s3://bucket/"),
        # An S3 key can have empty parts, so this is not the folder `study/`.
        ("s3://bucket/study//", "s3://bucket/study//"),
        (UPath("s3://bucket/study"), "s3://bucket/study/"),
    ],
)
def test_to_uri_spells_an_s3_root_as_the_catalog_does(location, root_uri):
    """The spellings are those of `S3FileSystem::new`, which needs a network to run."""
    assert bidslake.to_uri(location) == root_uri


def test_to_uri_resolves_the_symlinks_of_a_local_upath(tmp_path):
    """A local `UPath` is a path, even if its text is a `file://` URI."""
    (tmp_path / "link").symlink_to(tmp_path)

    root_uri = bidslake.to_uri(UPath(f"file://{tmp_path}/link"))

    assert root_uri == f"file://{tmp_path.resolve()}"


def test_to_uri_takes_a_relative_path_for_a_local_folder():
    """Even one whose name begins like the URI of a bucket."""
    assert bidslake.to_uri("s3-data/study/") == f"file://{Path.cwd()}/s3-data/study"


def test_to_uri_refuses_an_s3_uri_that_went_through_a_path():
    """One slash is left after `s3:`, which would make it a local folder of that name."""
    with pytest.raises(ValueError, match="'s3:/bucket/study' is not an S3 URI"):
        bidslake.to_uri(Path("s3://bucket/study"))


@pytest.mark.parametrize(
    ("key", "root_uri"),
    [
        ("s3://bucket/study", "s3://bucket/study/"),
        ("s3://bucket/study/", "s3://bucket/study/"),
        ("s3://bucket/study", "s3://bucket/study"),
        ("file:///data/study/", "file:///data/study"),
        # The dataset's id. It is free text, so its slash stays, even after a URI.
        ("From https://example.org/", "file:///data/study"),
    ],
)
def test_root_override_finds_a_root_or_a_dataset(lake_db, key, root_uri):
    lake = bidslake.open(lake_db, root_override={key: "/relocated/study"})

    path = lake.resolve("From https://example.org/", "README", root_uri)

    assert str(path) == "file:///relocated/study/README"


def test_root_override_prefers_the_root_to_the_dataset(lake_db):
    lake = bidslake.open(
        lake_db, root_override={"study": "/by-id", "s3://bucket/study": "/by-root"}
    )

    path = lake.resolve("study", "README", "s3://bucket/study/")

    assert str(path) == "file:///by-root/README"


def test_root_override_refuses_a_path_as_a_key(lake_db):
    """A `Path` says that it is a root, and looked up as it is, it would match none."""
    with pytest.raises(TypeError, match="to_uri"):
        bidslake.open(lake_db, root_override={Path("/data/study"): "/relocated/study"})


def test_root_override_does_not_take_an_id_for_a_folder(lake_db):
    """The working directory may hold another dataset in a folder of that name."""
    lake = bidslake.open(lake_db, root_override={"study": "/relocated/study"})
    root_uri = f"file://{Path.cwd()}/study"

    path = lake.resolve("fmriprep", "README", root_uri)

    assert str(path) == f"{root_uri}/README"


# -- resolving a row that is not a data file ---------------------------------
#
# `resolve` is the route to columns a catalog deliberately did not store: they stay in the
# file, which the registry indexes but does not read. Sorted rather than taken in catalog
# order so the two tests below are about the same file on every run.


@pytest.fixture(scope="module")
def resolved_tabular_path(lake):
    """The location of one ingested tabular file, resolved through the catalog."""
    rows = lake.all_files.pl().filter(
        (pl.col("extension").is_in([".tsv", ".tsv.gz"])) & (pl.col("status") == "ingested")
    )
    assert rows.height > 0, "fixture assumption: the catalog holds ingested tabular files"
    row = rows.sort("dataset_id", "file_path").row(0, named=True)
    return lake.resolve(row["dataset_id"], row["file_path"], row["root_uri"])


def test_resolve_reaches_a_real_file(resolved_tabular_path):
    assert resolved_tabular_path.exists(), f"{resolved_tabular_path} should be readable"


def test_a_resolved_path_opens_for_reading(resolved_tabular_path):
    """The point of resolving at all: the file can be read, not merely located.

    `.open()`, not `str(path)`: a UPath stringifies back to a URI.
    """
    df = pl.read_csv(resolved_tabular_path.open("rb"), separator="\t", null_values="n/a")

    assert df.height > 0


def test_resolve_honors_root_override(lake_db):
    lake = bidslake.open(str(lake_db), root_override={"ds210": "/relocated/ds210"})

    path = lake.resolve("ds210", "sub-01/anat/x.nii.gz")

    assert str(path).endswith("/relocated/ds210/sub-01/anat/x.nii.gz")
