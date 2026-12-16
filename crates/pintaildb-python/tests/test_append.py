"""Connection.append and executemany, which prepares its statement once."""

import datetime

import pytest

import pintaildb


@pytest.fixture
def table(con):
    con.execute("CREATE TABLE t (i INTEGER, s VARCHAR, d DATE)")
    return con


def rows(con):
    return con.execute("SELECT * FROM t ORDER BY i").fetchall()


def test_append_rows(table):
    table.append("t", [(1, "a", datetime.date(2020, 1, 1)), (2, None, None)])
    assert rows(table) == [(1, "a", datetime.date(2020, 1, 1)), (2, None, None)]


def test_append_casts_values(table):
    table.append("t", [("3", 4, "2021-02-03")])
    assert rows(table) == [(3, "4", datetime.date(2021, 2, 3))]


def test_append_wrong_row_length(table):
    with pytest.raises(pintaildb.Error):
        table.append("t", [(1, "a")])
    assert rows(table) == []


def test_append_returns_connection(table):
    assert table.append("t", []) is table


def test_append_arrow(table):
    pa = pytest.importorskip("pyarrow")
    table.append("t", pa.table({"i": [1, 2], "s": ["x", "y"], "d": [None, datetime.date(2022, 1, 1)]}))
    assert rows(table) == [(1, "x", None), (2, "y", datetime.date(2022, 1, 1))]


def test_append_by_name(table):
    pl = pytest.importorskip("polars")
    table.append("t", pl.DataFrame({"s": ["late"], "i": [9]}), by_name=True)
    assert rows(table) == [(9, "late", None)]


def test_append_pandas(table):
    pd = pytest.importorskip("pandas")
    frame = pd.DataFrame({"i": [5], "s": ["p"], "d": [datetime.date(2023, 3, 4)]})
    table.append("t", frame)
    assert rows(table) == [(5, "p", datetime.date(2023, 3, 4))]


def test_append_to_missing_table(con):
    with pytest.raises(pintaildb.CatalogException):
        con.append("nope", [(1,)])


def test_executemany_many_rows(table):
    table.executemany("INSERT INTO t (i, s) VALUES (?, ?)", [(i, str(i)) for i in range(500)])
    assert table.execute("SELECT count(*), sum(i) FROM t").fetchone() == (500, sum(range(500)))


def test_executemany_stops_at_error(table):
    with pytest.raises(pintaildb.ConversionException):
        table.executemany("INSERT INTO t (i) VALUES (?)", [(1,), ("x",), (3,)])
    assert table.execute("SELECT i FROM t").fetchall() == [(1,)]
