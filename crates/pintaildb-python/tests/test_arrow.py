"""Arrow out (pyarrow, pandas, Polars, the PyCapsule stream) and Python dataframes in, by name."""

import datetime
import decimal

import pytest

import pintaildb

pa = pytest.importorskip("pyarrow")


# --- results out ---


def test_arrow_table(con):
    table = con.execute("SELECT i, i::VARCHAR AS s FROM range(5) t(i)").arrow()
    assert isinstance(table, pa.Table)
    assert table.schema.names == ["i", "s"]
    assert table.schema.field("i").type == pa.int64()
    assert table.column("s").to_pylist() == ["0", "1", "2", "3", "4"]
    assert con.execute("SELECT 1").fetch_arrow_table().num_rows == 1


def test_arrow_types(con):
    table = con.execute(
        "SELECT 1.5::DECIMAL(4,2) AS d, DATE '2020-01-02' AS dt, TIMESTAMP '2020-01-02 03:04:05' AS ts, "
        "[1, 2] AS l, {'a': 1} AS st, NULL::INTEGER AS n"
    ).arrow()
    assert table.schema.field("d").type == pa.decimal128(4, 2)
    assert table.to_pylist() == [
        {
            "d": decimal.Decimal("1.50"),
            "dt": datetime.date(2020, 1, 2),
            "ts": datetime.datetime(2020, 1, 2, 3, 4, 5),
            "l": [1, 2],
            "st": {"a": 1},
            "n": None,
        }
    ]


def test_empty_result_keeps_schema(con):
    table = con.execute("SELECT 1 AS a, 'x' AS b WHERE false").arrow()
    assert table.num_rows == 0
    assert table.schema.names == ["a", "b"]


def test_arrow_takes_the_rest(con):
    con.execute("SELECT * FROM range(10) t(i)")
    assert con.fetchmany(3) == [(0,), (1,), (2,)]
    assert con.arrow().column("i").to_pylist() == list(range(3, 10))
    assert con.fetchall() == []


def test_large_result_in_few_batches(con):
    table = con.execute("SELECT i FROM range(100000) t(i)").arrow()
    assert table.num_rows == 100000
    assert len(table.column("i").chunks) == 1


def test_fetch_record_batch(con):
    reader = con.execute("SELECT i FROM range(5000) t(i)").fetch_record_batch(2000)
    assert isinstance(reader, pa.RecordBatchReader)
    sizes = [batch.num_rows for batch in reader]
    assert sizes == [2000, 2000, 1000]


def test_no_result(con):
    with pytest.raises(pintaildb.ProgrammingError):
        con.arrow()


def test_pandas(con):
    pd = pytest.importorskip("pandas")
    frame = con.execute("SELECT i, i * 1.5 AS f, 'x' || i AS s FROM range(3) t(i)").df()
    assert isinstance(frame, pd.DataFrame)
    assert list(frame.columns) == ["i", "f", "s"]
    assert frame["f"].tolist() == [0.0, 1.5, 3.0]
    assert con.execute("SELECT 1 AS a").fetchdf()["a"].tolist() == [1]


def frames(con, query):
    """The pandas frame of `query` from a connection and from a relation."""
    return [con.execute(query).df(), con.execute(query).fetchdf(), con.sql(query).df(), con.sql(query).fetchdf()]


def test_pandas_sum_is_float64(con):
    pytest.importorskip("pandas")
    con.execute("CREATE TABLE sales AS SELECT i % 2 AS k, i AS amount FROM range(10) t(i)")
    for frame in frames(con, "SELECT k, sum(amount) AS total FROM sales GROUP BY k ORDER BY k"):
        assert frame["k"].dtype == "int64"
        assert frame["total"].dtype == "float64"
        assert frame["total"].tolist() == [20.0, 25.0]


@pytest.mark.parametrize(
    "sql_type, values",
    [
        ("HUGEINT", [0, -1, 2**53 + 1, 2**64, -(2**70), 10**38, 2**127 - 1, -(2**127)]),
        ("UHUGEINT", [0, 1, 2**53 + 1, 2**64, 10**38, 2**127, 2**128 - 1]),
    ],
)
def test_pandas_huge_values(con, sql_type, values):
    pytest.importorskip("pandas")
    rows = ", ".join(f"({i}, '{value}'::{sql_type})" for i, value in enumerate(values))
    for frame in frames(con, f"SELECT v FROM (VALUES {rows}) t(i, v) ORDER BY i"):
        assert frame["v"].dtype == "float64"
        # the nearest double, which beyond 2^53 may not be the integer itself
        assert frame["v"].tolist() == [float(value) for value in values]


@pytest.mark.parametrize("sql_type", ["HUGEINT", "UHUGEINT"])
def test_pandas_huge_nulls_and_no_rows(con, sql_type):
    pytest.importorskip("pandas")
    query = f"SELECT * FROM (VALUES (1, 7::{sql_type}), (2, NULL), (3, 9)) t(i, v)"
    for frame in frames(con, f"{query} ORDER BY i"):
        assert frame["v"].dtype == "float64"
        assert frame["v"].isna().tolist() == [False, True, False]
        assert frame["v"].dropna().tolist() == [7.0, 9.0]
    for frame in frames(con, f"SELECT NULL::{sql_type} AS v"):
        assert frame["v"].dtype == "float64"
        assert frame["v"].isna().tolist() == [True]
    for frame in frames(con, f"{query} WHERE i > 3"):
        assert len(frame) == 0
        assert frame["v"].dtype == "float64"


def test_pandas_huge_many_rows_and_partly_fetched(con):
    pytest.importorskip("pandas")
    con.execute("SELECT i::HUGEINT AS v, i AS v FROM range(10000) t(i)")
    assert con.fetchmany(3) == [(0, 0), (1, 1), (2, 2)]
    frame = con.df()
    # by position: the two columns have the same name
    assert [str(dtype) for dtype in frame.dtypes] == ["float64", "int64"]
    assert frame.iloc[:, 0].tolist() == list(range(3, 10000))


def test_pandas_decimals_are_doubles(con):
    # as the C++ baseline gives them: a column of `decimal.Decimal` objects takes far longer to make than the query
    pytest.importorskip("pandas")
    query = (
        "SELECT * FROM (VALUES (1, 1.50::DECIMAL(4,2), -7::DECIMAL(38,0), 12345678.123::DECIMAL(18,3)), "
        "(2, NULL, 10::DECIMAL(38,0), -0.001::DECIMAL(18,3))) t(i, d, w, m) ORDER BY i"
    )
    for frame in frames(con, query):
        assert [str(dtype) for dtype in frame.dtypes[1:]] == ["float64"] * 3
        assert frame["d"].isna().tolist() == [False, True]
        assert frame["d"][0] == 1.5
        assert frame["w"].tolist() == [-7.0, 10.0]
        assert frame["m"].tolist() == [12345678.123, -0.001]
    for frame in frames(con, f"{query} LIMIT 0"):
        assert [str(dtype) for dtype in frame.dtypes[1:]] == ["float64"] * 3


def test_pandas_dates_are_datetimes(con):
    pd = pytest.importorskip("pandas")
    query = (
        "SELECT * FROM (VALUES (1, DATE '1969-12-31'), (2, NULL), (3, DATE '0001-01-01'), (4, DATE '9999-12-31')) "
        "t(i, d) ORDER BY i"
    )
    for frame in frames(con, query):
        assert str(frame["d"].dtype) == "datetime64[us]"
        assert frame["d"].isna().tolist() == [False, True, False, False]
        assert frame["d"][0] == pd.Timestamp("1969-12-31")
        assert frame["d"][3] == pd.Timestamp("9999-12-31")


def test_pandas_leaves_nested_decimals_and_dates(con):
    pytest.importorskip("pandas")
    for frame in frames(con, "SELECT [1.5::DECIMAL(4,1)] AS l, {'d': DATE '2020-01-02'} AS s"):
        assert frame["l"][0].tolist() == [decimal.Decimal("1.5")]
        assert frame["s"][0] == {"d": datetime.date(2020, 1, 2)}


def test_decimals_and_dates_stay_exact_outside_pandas(con):
    query = "SELECT 1.50::DECIMAL(4,2) AS d, DATE '2020-02-29' AS t"
    for table in (con.execute(query).arrow(), con.sql(query).arrow()):
        assert table.column("d").to_pylist() == [decimal.Decimal("1.50")]
        assert table.column("t").to_pylist() == [datetime.date(2020, 2, 29)]


def test_huge_stays_exact_outside_pandas(con):
    query = f"SELECT {2**70 + 1}::HUGEINT AS h"
    for table in (con.execute(query).arrow(), con.sql(query).arrow()):
        assert table.schema.field("h").type == pa.decimal128(38, 0)
        assert table.column("h").to_pylist() == [decimal.Decimal(2**70 + 1)]
    pl = pytest.importorskip("polars")
    for frame in (con.execute(query).pl(), con.sql(query).pl()):
        assert frame.schema["h"] == pl.Decimal(38, 0)
        assert frame["h"].to_list() == [decimal.Decimal(2**70 + 1)]


def test_polars(con):
    pl = pytest.importorskip("polars")
    frame = con.execute("SELECT i, 'x' || i AS s FROM range(3) t(i)").pl()
    assert isinstance(frame, pl.DataFrame)
    assert frame.to_dict(as_series=False) == {"i": [0, 1, 2], "s": ["x0", "x1", "x2"]}


def test_capsule_stream(con):
    pl = pytest.importorskip("polars")
    frame = pl.DataFrame(con.execute("SELECT 42 AS a"))
    assert frame.to_dict(as_series=False) == {"a": [42]}
    table = pa.table(con.execute("SELECT 'x' AS s"))
    assert table.to_pylist() == [{"s": "x"}]


def test_tpch_query_to_polars(con):
    pl = pytest.importorskip("polars")
    con.execute("CALL dbgen(sf=0.01)")
    frame = con.execute(
        """
        SELECT l_returnflag, l_linestatus, sum(l_quantity) AS sum_qty, count(*) AS count_order
        FROM lineitem
        WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL 90 DAY
        GROUP BY l_returnflag, l_linestatus
        ORDER BY l_returnflag, l_linestatus
        """
    ).pl()
    assert frame.height == 4
    assert frame["count_order"].sum() == con.execute(
        "SELECT count(*) FROM lineitem WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL 90 DAY"
    ).fetchone()[0]


# --- dataframes in ---


def test_scan_pyarrow_table(con):
    arrow_table = pa.table({"k": [1, 2, 3], "v": ["a", "b", "c"]})
    assert con.execute("SELECT v FROM arrow_table WHERE k >= 2 ORDER BY k").fetchall() == [("b",), ("c",)]


def test_scan_pyarrow_batch_and_reader(con):
    batch = pa.record_batch({"k": [1, 2]})
    assert con.execute("SELECT sum(k) FROM batch").fetchone() == (3,)
    reader = pa.RecordBatchReader.from_batches(batch.schema, [batch, batch])
    assert con.execute("SELECT count(*) FROM reader").fetchone() == (4,)


def test_scan_pandas(con):
    pd = pytest.importorskip("pandas")
    frame = pd.DataFrame({"x": [1.0, 2.5], "s": ["a", None]})
    assert con.execute("SELECT sum(x), count(s) FROM frame").fetchone() == (3.5, 1)


def test_scan_polars(con):
    pl = pytest.importorskip("polars")
    frame = pl.DataFrame({"id": [1, 2, 3], "name": ["a", "b", "c"]})
    lazy = frame.lazy().filter(pl.col("id") > 1)
    assert con.execute("SELECT name FROM frame WHERE id = 2").fetchall() == [("b",)]
    assert con.execute("SELECT count(*) FROM lazy").fetchone() == (2,)


def test_scan_nested_types(con):
    nested = pa.table(
        {
            "l": pa.array([[1, 2], None, []], pa.list_(pa.int32())),
            "s": pa.array([{"a": 1, "b": "x"}, {"a": 2, "b": None}, None]),
        }
    )
    rows = con.execute("SELECT l, s FROM nested").fetchall()
    assert rows == [([1, 2], {"a": 1, "b": "x"}), (None, {"a": 2, "b": None}), ([], None)]


def test_scan_round_trip(con):
    original = con.execute(
        "SELECT i, i::VARCHAR AS s, DATE '2020-01-01' + i::INTEGER AS d FROM range(3000) t(i)"
    ).arrow()
    back = con.execute("SELECT * FROM original").arrow()
    assert back.equals(original)


def test_scan_join_with_table(con):
    con.execute("CREATE TABLE people AS SELECT * FROM (VALUES (1, 'ann'), (2, 'bob')) t(id, name)")
    scores = pa.table({"id": [1, 2, 2], "score": [10, 20, 30]})
    assert con.execute(
        "SELECT name, sum(score) FROM people JOIN scores USING (id) GROUP BY name ORDER BY name"
    ).fetchall() == [("ann", 10), ("bob", 50)]


def test_scan_global():
    with pintaildb.connect() as con:
        assert con.execute("SELECT * FROM GLOBAL_TABLE").fetchall() == [(7,)]


GLOBAL_TABLE = pa.table({"g": [7]})


def test_local_shadows_global(con):
    GLOBAL_TABLE = pa.table({"g": [8]})  # noqa: N806
    assert con.execute("SELECT * FROM GLOBAL_TABLE").fetchall() == [(8,)]
    del GLOBAL_TABLE


def test_catalog_table_wins(con):
    con.execute("CREATE TABLE shadowed AS SELECT 'table' AS v")
    shadowed = pa.table({"v": ["dataframe"]})
    assert con.execute("SELECT v FROM shadowed").fetchall() == [("table",)]
    del shadowed


def test_other_objects_are_not_tables(con):
    not_a_table = [1, 2, 3]
    with pytest.raises(pintaildb.CatalogException):
        con.execute("SELECT * FROM not_a_table")
    del not_a_table


def test_register(con):
    con.register("Registered", pa.table({"a": [1, 2]}))
    assert con.execute("SELECT sum(a) FROM registered").fetchone() == (3,)
    assert con.execute("SELECT sum(a) FROM REGISTERED").fetchone() == (3,)
    con.unregister("registered")
    with pytest.raises(pintaildb.CatalogException):
        con.execute("SELECT * FROM registered")


def test_registered_per_connection(con):
    con.register("mine", pa.table({"a": [1]}))
    other = con.cursor()
    with pytest.raises(pintaildb.CatalogException):
        other.execute("SELECT * FROM mine")
    other.close()


def test_unreadable_type(con):
    bad = pa.table({"d": pa.array([1], pa.decimal256(60, 0))})
    with pytest.raises(pintaildb.Error):
        con.execute("SELECT * FROM bad")
    del bad


def test_newer_arrow_names(con):
    pa = pytest.importorskip("pyarrow")
    table = con.execute("SELECT * FROM range(5) t(i)").to_arrow_table()
    assert isinstance(table, pa.Table) and table.num_rows == 5
    reader = con.execute("SELECT * FROM range(5) t(i)").to_arrow_reader(2)
    assert [batch.num_rows for batch in reader] == [2, 2, 1]
    rel = con.sql("SELECT * FROM range(3) t(i)")
    assert rel.to_arrow_table().num_rows == 3
    assert [batch.num_rows for batch in rel.to_arrow_reader(batch_size=2)] == [2, 1]


def test_sql_alias(con):
    rel = con.sql("SELECT 1 AS x", alias="one")
    assert rel.alias == "one"
    assert con.query("SELECT 2 AS x", alias="two").alias == "two"
