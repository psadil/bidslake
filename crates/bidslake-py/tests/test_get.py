"""The headline typed iterator: get() by BIDS concept."""

from __future__ import annotations

import bidslake
import pytest
from bidslake import BidsFile
from bidslake.schema import Entity


@pytest.fixture(scope="module")
def rest_bold(lake):
    """Every task-rest BOLD image across the fixture catalog.

    Pinned to the extension because `get()` yields sidecars too, and the first task-rest
    bold is ds210's inherited `task-rest_echo-3_bold.json`, which has no `sub` and is not
    an image.
    """
    files = list(lake.get(task="rest", suffix="bold", extension=".nii.gz"))
    assert files, "fixture assumption: the fixture datasets ship task-rest BOLD"
    return files


def test_get_yields_bids_files(rest_bold):
    assert all(isinstance(f, BidsFile) for f in rest_bold)


def test_every_hit_matches_the_task_filter(rest_bold):
    assert {f.task for f in rest_bold} == {"rest"}


def test_every_hit_matches_the_suffix_filter(rest_bold):
    assert {f.suffix for f in rest_bold} == {"bold"}


def test_every_hit_resolves_to_a_file_on_disk(rest_bold):
    missing = [f.file_path for f in rest_bold if not f.local_path.exists()]

    assert missing == []


def test_iterator_spans_datasets(lake):
    # ds210 + eyetracking_fmri have task-rest bold; ds001 does not.
    datasets = {f.dataset_id for f in lake.get(task="rest", suffix="bold")}

    assert datasets == {"ds210", "eyetracking_fmri"}


def test_ses_none_selects_sessionless(lake):
    # ds210 has no sessions; eyetracking_fmri does — ses IS NULL isolates ds210.
    files = list(lake.get(task="rest", suffix="bold", ses=None))

    assert {f.dataset_id for f in files} == {"ds210"}


def test_sequence_filter_in_clause(lake):
    """Every named subject comes back, and nothing else.

    A subset would also pass a containment check while meaning the `IN` had dropped one.
    """
    files = list(lake.get(suffix="bold", sub=["01", "02"]))

    assert {f.sub for f in files} == {"01", "02"}


@pytest.mark.parametrize("sub", [("01", None, "02"), {None}])
def test_none_in_a_sequence_selects_the_files_without_a_value(lake, sub):
    """Only among the `bold` files: without parentheses, the `OR` would undo the other filter."""
    files = list(lake.get(suffix="bold", sub=sub))

    assert {(f.suffix, f.sub) for f in files} == {("bold", value) for value in sub}


def test_false_is_a_value(lake):
    """Only `None` stands for the files without one."""
    files = lake.get(suffix="bold", pseudofile=False)

    assert {f.entities["pseudofile"] for f in files} == {False}


def test_empty_sequence_matches_nothing(lake):
    assert list(lake.get(suffix=[])) == []


def test_unknown_column_raises(lake):
    with pytest.raises(KeyError):
        list(lake.get(nonsense="x"))


# -- the files of a table ----------------------------------------------------


def test_a_file_with_several_rows_in_the_table_comes_once(lake):
    """The filter is about the rows, and about 70 of them match in each of these files."""
    files = lake.get(table="events", trial_type="pumps_demean")

    matching = lake.sql("SELECT DISTINCT file_id FROM events WHERE trial_type = 'pumps_demean'")
    assert sorted(f.file_id for f in files) == sorted(matching["file_id"])


def test_an_unknown_column_is_answered_with_those_of_the_table_and_of_the_registry(lake):
    with pytest.raises(KeyError, match=r"'onset'.*'sub'"):
        next(lake.get(table="events", nonsense="x"))


@pytest.fixture(scope="module")
def checked_lake(lake_db):
    """A catalog with two temporary tables.

    `my checks` has two rows for each of two images, and one of the four is `bad`. It has the ids
    as text, as a table made from a query's result does, and it calls that column `status`, as the
    registry and the BIDS tables of channels call one of theirs.

    `ratings` has a row for every file, and a number only for those of one dataset.
    """
    with bidslake.open(lake_db) as lake:
        lake.sql("""
            CREATE TEMP TABLE "my checks" AS
            SELECT file_id::VARCHAR AS file_id, name,
              if(sub = '01' AND name = 'contrast', 'bad', 'good') AS status
            FROM all_files, (VALUES ('contrast'), ('noise')) t(name)
            WHERE dataset_id = 'ds001' AND sub IN ('01', '02')
              AND suffix = 'T1w' AND extension = '.nii.gz'
        """)
        lake.sql("CREATE TEMP TABLE ratings (file_id UUID PRIMARY KEY, rating VARCHAR)")
        lake.sql("""
            INSERT INTO ratings
            SELECT file_id, if(dataset_id = 'ds001', '1', 'not yet') FROM all_files
        """)
        yield lake


def test_a_column_that_the_registry_has_too_is_the_one_of_the_table(checked_lake):
    files = checked_lake.get(table="my checks", status="bad", suffix="T1w")

    assert [f.sub for f in files] == ["01"]


def test_two_filters_are_about_the_same_row(checked_lake):
    """The image of `sub-01` has both values, but in different rows."""
    files = checked_lake.get(table="my checks", name="noise", status="bad")

    assert list(files) == []


def test_a_number_finds_a_text_beside_the_words_of_another_dataset(checked_lake):
    """DuckDB reads the texts as numbers then, and fails on a word."""
    files = checked_lake.get(table="ratings", dataset_id="ds001", rating=1)

    assert {f.dataset_id for f in files} == {"ds001"}


@pytest.fixture
def meg_lake(bidslake_cli, tmp_path):
    """A dataset with a recording of the empty room, whose subject is a word."""
    root, db = tmp_path / "meg", tmp_path / "meg.duckdb"
    for path in ("sub-01/meg/sub-01_task-a_events.tsv", "sub-emptyroom/meg/sub-emptyroom_meg.fif"):
        (root / path).parent.mkdir(parents=True)
        (root / path).write_text("onset\tduration\n1\t1\n")
    (root / "dataset_description.json").write_text('{"Name": "meg", "BIDSVersion": "1.11.1"}')
    bidslake_cli("index", "--input", root, "--output", db)
    with bidslake.open(db) as lake:
        yield lake


def test_a_number_finds_a_label_beside_the_words_of_files_without_rows(meg_lake):
    files = meg_lake.get(table="events", sub=1)

    assert [f.sub for f in files] == ["01"]


def test_none_beside_a_file_id_adds_no_file(checked_lake):
    """DuckDB can lose a list with a NULL on the key of a join, and then finds the whole subject."""
    one = next(checked_lake.get(sub="03")).file_id

    files = checked_lake.get(table="ratings", sub="03", file_id=[one, None])

    assert [f.file_id for f in files] == [one]


@pytest.mark.parametrize("gone, filters", [("file_id", {}), ("status", {"status": "ingested"})])
def test_a_column_that_is_gone_is_an_error(lake_db, gone, filters):
    """`get` remembers the columns of a table, and the registry has both of these as well."""
    with bidslake.open(lake_db) as lake:
        lake.sql("CREATE TEMP TABLE mine AS SELECT file_id, status FROM all_files")
        next(lake.get(table="mine", **filters))
        lake.sql(f"ALTER TABLE mine RENAME {gone} TO other")

        with pytest.raises(RuntimeError, match=gone):
            next(lake.get(table="mine", **filters))


def test_a_table_without_files_raises(lake):
    with pytest.raises(KeyError, match="'participants' has no `file_id`"):
        next(lake.get(table="participants"))


# -- the entities mapping on a single hit ------------------------------------


@pytest.mark.parametrize("table", ["all_files", "sidecars", "events"])
def test_entities_are_bids_concepts(lake, table):
    """Not the other columns of the registry, such as `size_bytes`, nor those of the table."""
    concepts = {"datatype", "suffix", "extension", "modality", "pseudofile"}

    found = {name for f in lake.get(table=table) for name in f.entities}

    assert found <= {*Entity.__value__.__args__, *concepts}


@pytest.fixture(scope="module")
def one_rest_bold(rest_bold):
    return rest_bold[0]


def test_entities_carry_the_queried_concepts(one_rest_bold):
    queried = {k: one_rest_bold.entities.get(k) for k in ("task", "suffix")}

    assert queried == {"task": "rest", "suffix": "bold"}


def test_an_entity_that_the_file_lacks_is_left_out(one_rest_bold):
    assert None not in one_rest_bold.entities.values()


def test_entities_carry_the_subject(one_rest_bold):
    assert one_rest_bold.sub is not None


def test_the_hit_is_the_image_not_its_sidecar(one_rest_bold):
    assert one_rest_bold.local_path.name.endswith("_bold.nii.gz")
