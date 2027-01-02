"""The types that the package ships, and how `bidslake.stubgen` writes them.

The shipped ones are those of a catalog without adapters and overlays. So a test can compare them
with what the generator writes for a catalog that this build makes, and no CI job of its own has to.
"""

from __future__ import annotations

import difflib
import importlib
from datetime import datetime
from pathlib import Path

import polars as pl
import pytest
from bidslake import schema, stubgen
from bidslake.schema import C, _generated
from hypothesis import example, given
from hypothesis import strategies as st
from sqlalchemy import select


def test_the_shipped_types_are_up_to_date(lake_db):
    """They are made from an empty catalog. This one has data, which must not add a column."""
    shipped = Path(schema.__file__).with_name("_generated.py").read_text().splitlines()

    changes = [*difflib.unified_diff(shipped, stubgen.generate(lake_db).splitlines(), n=0)]

    assert changes == [], "see CONTRIBUTING.md"


def test_get_has_a_keyword_for_each_concept_of_a_file(lake):
    """Rust makes the columns from the schema, and Python the keywords."""
    registry = {*lake.columns("file_registry")}

    keywords = {*schema.GetFilters.__annotations__} - registry

    assert keywords == {*lake.columns("all_files")} - registry


def test_the_module_exports_all_that_it_defines():
    """The names that a catalog doesn't change are in a list that is made by hand."""
    exec(stubgen._HEADER, imports := {})

    defined = {name for name in vars(_generated) if not name.startswith("__")} - {*imports}

    assert defined == {*_generated.__all__}


def test_a_star_import_keeps_a_datetime_of_ones_own():
    exec("from datetime import datetime; from bidslake.schema import *", names := {})

    assert names["datetime"] is datetime


@pytest.mark.parametrize(
    ("accessor", "column"),
    [(C.all_files.task, "task"), (C.sidecars.RepetitionTime, "RepetitionTime")],
)
def test_c_namespace_is_typed_pl_col(accessor, column):
    """Per-table accessors resolve to the matching pl.col expression."""
    assert str(accessor) == str(pl.col(column))


@pytest.mark.parametrize(
    ("alias", "values"),
    [
        (schema.Hemisphere, {"L", "R"}),  # BIDS gives the values as an `enum` here,
        (schema.TypeOptodes, {"detector", "source"}),
        (schema.Sex, {"F", "M", "O"}),  # and with `Levels` here
    ],
)
def test_a_column_with_a_fixed_set_of_values_has_a_type(alias, values):
    assert values <= set(alias.__value__.__args__)


@pytest.mark.parametrize(
    "column",
    [
        {"enum": [1.5, "n/a"]},  # Python's `Literal` can't hold a 1.5.
        {"definition": {"Format": "integer", "Levels": {"1": "patient", "2": "control"}}},
        {"definition": {"Levels": "see the codebook"}},
        {"definition": {"Levels": None}},
    ],
    ids=["number", "numbers", "text", "nothing"],
)
def test_values_that_are_not_a_set_of_texts_have_no_type(column):
    module = stubgen.render({"objects": {"columns": {"grade": column}}}, {})

    assert "Grade" not in module


# -- names that Python can't use ---------------------------------------------

#: What an overlay can call a column, and the attribute that `C` and the model have for it.
ODD_NAMES = {
    "reaction-time": "reaction_time",
    "3dmean": "_3dmean",
    "a b": "a_b",
    "from": "from_",
    "metadata": "metadata_",  # SQLAlchemy needs these names in every model
    "registry": "registry_",
    "Modality": "Modality",  # a field of dcm2niix; that a type is called so too does no harm
    "%": "x",
    "\U0001d461": "t",  # an italic t, which JSON would write as two halves of a character
}


@pytest.fixture(scope="module")
def odd_types(tmp_path_factory):
    """The module for a catalog whose table `odd-tests` has the columns of `ODD_NAMES`.

    Two more tables are called `base` and `float`, and a set of values `base`. The module has a
    `Base` of its own, and needs SQLAlchemy's `Float`.
    """
    folder = tmp_path_factory.mktemp("odd")
    values = {"base": {"enum": ["low", "high"]}}
    file = {"file_id": "UUID"}
    tables = {"odd-tests": file | dict.fromkeys(ODD_NAMES, "DOUBLE"), "base": file, "float": file}
    module = stubgen.render({"objects": {"columns": values}}, tables)
    (folder / "_odd_types.py").write_text(module)
    with pytest.MonkeyPatch.context() as patch:
        patch.syspath_prepend(folder)
        yield importlib.import_module("_odd_types")


@pytest.mark.parametrize(("column", "name"), ODD_NAMES.items())
def test_c_reaches_a_column_with_an_odd_name(odd_types, column, name):
    assert str(getattr(odd_types.C.odd_tests, name)) == str(pl.col(column))


@pytest.mark.parametrize(("column", "name"), ODD_NAMES.items())
def test_a_model_reaches_a_column_with_an_odd_name(odd_types, column, name):
    selected = select(getattr(odd_types.Odd_tests, name)).selected_columns

    assert [c.name for c in selected] == [column]


@pytest.mark.parametrize(("table", "model"), [("base", "Base_"), ("float", "Float_")])
def test_a_table_can_have_a_name_that_the_module_needs(odd_types, table, model):
    assert getattr(odd_types, model).__tablename__ == table


def test_a_set_of_values_can_have_a_name_that_the_module_needs(odd_types):
    assert odd_types.Base__.__value__.__args__ == ("high", "low")


def test_nothing_can_have_the_name_of_an_import_or_of_a_column_type():
    """A column `Float` would hide the type from the columns after it. The list is made by hand."""
    exec(stubgen._HEADER, module := {})
    imports = {name for name in module if not name.startswith("__")} - {"annotations"}
    types = {t.partition(".")[0] for pair in stubgen._SA_TYPES.values() for t in pair}

    assert imports | types | {"str"} <= {*stubgen._TAKEN}


def test_a_name_that_python_accepts_stays():
    assert stubgen._names({"a b": "a b", "a_b": "a_b"}, []) == {"a b": "a_b_", "a_b": "a_b"}


@given(columns=st.sets(st.text(min_size=1), max_size=6))
@example(columns={"a b", "a-b", "a_b"})
@example(columns={"__x", "class", "ﬁt", "fit"})
@example(columns={"৴", "1", "·"})
def test_each_column_of_a_class_has_a_name_of_its_own(columns):
    """Python mangles some names in the body of a class, and reads others in another spelling."""
    names = stubgen._names({c: c for c in columns}, [])
    body = "\n".join(f"    {name} = {column!r}" for column, name in names.items())

    exec(f"class Table:\n    pass\n{body}", module := {})

    assert {c: getattr(module["Table"], names[c]) for c in columns} == {c: c for c in columns}
