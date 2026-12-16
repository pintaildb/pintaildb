"""The module's default connection, and the module-level functions that run on it or on `connection=`."""

import pathlib
import threading

import pyarrow as pa
import pytest

import pintaildb


@pytest.fixture(autouse=True)
def fresh_default():
    """Each test starts with a default connection of its own."""
    pintaildb.set_default_connection(pintaildb.connect())
    yield
    pintaildb.default_connection().close()


def test_module_functions_share_the_default_connection():
    pintaildb.execute("CREATE TABLE t AS SELECT range AS i FROM range(5)")
    assert pintaildb.sql("SELECT sum(i) FROM t").fetchall() == [(10,)]
    assert pintaildb.execute("SELECT count(*) FROM t").fetchone() == (5,)
    assert pintaildb.table("t").aggregate("max(i)").fetchall() == [(4,)]
    assert pintaildb.default_connection().execute("SELECT count(*) FROM t").fetchall() == [(5,)]


def test_default_connection_is_one_connection():
    assert pintaildb.default_connection() is pintaildb.default_connection()
    assert pintaildb.connect(":default:") is pintaildb.default_connection()
    assert pintaildb.connect(":DEFAULT:") is pintaildb.default_connection()


def test_default_connection_takes_no_options():
    with pytest.raises(pintaildb.InvalidInputException, match="without additional options"):
        pintaildb.connect(":default:", read_only=True)
    with pytest.raises(pintaildb.InvalidInputException, match="without additional options"):
        pintaildb.connect(":default:", config={"threads": 1})


def test_fetch_functions_read_the_default_result():
    pintaildb.execute("SELECT * FROM range(4)")
    assert pintaildb.description()[0][0] == "range"
    assert pintaildb.rowcount() == -1
    assert pintaildb.fetchone() == (0,)
    assert pintaildb.fetchmany(2) == [(1,), (2,)]
    assert pintaildb.fetchall() == [(3,)]
    pintaildb.execute("SELECT 1 AS a")
    assert pintaildb.fetchdf()["a"].tolist() == [1]
    pintaildb.execute("SELECT 2 AS b")
    assert pintaildb.to_arrow_table().column("b").to_pylist() == [2]


def test_connection_keyword_picks_the_connection():
    con = pintaildb.connect()
    con.execute("CREATE TABLE only_here (x INTEGER)")
    assert pintaildb.sql("SELECT count(*) FROM only_here", connection=con).fetchall() == [(0,)]
    with pytest.raises(pintaildb.CatalogException):
        pintaildb.sql("SELECT count(*) FROM only_here")
    pintaildb.execute("INSERT INTO only_here VALUES (1), (2)", connection=con)
    assert pintaildb.execute("SELECT sum(x) FROM only_here", connection=con).fetchone() == (3,)
    con.close()


def test_set_default_connection():
    other = pintaildb.connect()
    other.execute("CREATE TABLE marker (x INTEGER)")
    pintaildb.set_default_connection(other)
    assert pintaildb.default_connection() is other
    assert pintaildb.sql("SELECT count(*) FROM marker").fetchall() == [(0,)]
    with pytest.raises(TypeError):
        pintaildb.set_default_connection("not a connection")


def test_a_closed_default_connection_is_replaced():
    pintaildb.execute("CREATE TABLE gone (x INTEGER)")
    first = pintaildb.default_connection()
    pintaildb.close()
    second = pintaildb.default_connection()
    assert second is not first
    # a new database in memory: what the closed one held is gone
    with pytest.raises(pintaildb.CatalogException):
        pintaildb.sql("SELECT * FROM gone")


def test_abort_drops_the_result_and_keeps_the_connection():
    con = pintaildb.default_connection()
    con.execute("SELECT * FROM range(10000000)")
    assert con.fetchone() == (0,)
    pintaildb.abort()
    with pytest.raises(pintaildb.Error, match="No open result set"):
        con.fetchall()
    assert pintaildb.execute("SELECT 42").fetchone() == (42,)


def test_transactions():
    pintaildb.execute("CREATE TABLE t (x INTEGER)")
    assert pintaildb.begin() is pintaildb.default_connection()
    pintaildb.execute("INSERT INTO t VALUES (1)")
    pintaildb.rollback()
    pintaildb.begin()
    pintaildb.execute("INSERT INTO t VALUES (2)")
    pintaildb.commit()
    pintaildb.checkpoint()
    assert pintaildb.sql("SELECT * FROM t").fetchall() == [(2,)]


def test_python_objects():
    frame = pa.table({"k": [1, 2, 2, 3], "v": ["a", "b", "c", "d"]})
    pintaildb.register("frame_view", frame)
    assert pintaildb.sql("SELECT count(*) FROM frame_view").fetchall() == [(4,)]
    pintaildb.unregister("frame_view")
    assert pintaildb.from_arrow(frame).aggregate("count(*)").fetchall() == [(4,)]
    assert pintaildb.arrow(frame).filter("k = 2").fetchall() == [(2, "b"), (2, "c")]
    pintaildb.execute("CREATE TABLE target (k BIGINT, v VARCHAR)")
    pintaildb.append("target", frame.to_pandas())
    assert pintaildb.sql("SELECT count(*) FROM target").fetchall() == [(4,)]


def test_relations_over_data_frames():
    pd = pytest.importorskip("pandas")
    frame = pd.DataFrame({"k": [1, 2, 2, 3], "v": [10, 20, 30, 40]})
    assert pintaildb.from_df(frame).fetchall() == [(1, 10), (2, 20), (2, 30), (3, 40)]
    assert pintaildb.df(frame).limit(1).fetchall() == [(1, 10)]
    assert pintaildb.filter(frame, "k = 2").fetchall() == [(2, 20), (2, 30)]
    assert pintaildb.filter(df=frame, filter_expr="k = 3").fetchall() == [(3, 40)]
    assert pintaildb.project(frame, "v * 2").order("1").fetchall() == [(20,), (40,), (60,), (80,)]
    assert pintaildb.aggregate(frame, "sum(v)").fetchall() == [(100,)]
    assert pintaildb.aggregate(frame, "k, sum(v)", "k").order("k").fetchall() == [(1, 10), (2, 50), (3, 40)]
    assert pintaildb.limit(frame, 2, 1).fetchall() == [(2, 20), (2, 30)]
    assert pintaildb.order(frame, "v DESC").limit(1).fetchall() == [(3, 40)]
    assert pintaildb.distinct(pd.DataFrame({"k": [1, 1, 2]})).order("k").fetchall() == [(1,), (2,)]
    assert pintaildb.alias(frame, "named").alias == "named"
    # with no DataFrame, df() is the result of the default connection
    pintaildb.execute("SELECT 7 AS seven")
    assert pintaildb.df()["seven"].tolist() == [7]


def test_files(tmp_path: pathlib.Path):
    path = tmp_path / "data.csv"
    path.write_text("a,b\n1,x\n2,y\n")
    assert pintaildb.read_csv(str(path)).fetchall() == [(1, "x"), (2, "y")]
    assert pintaildb.from_csv_auto(str(path)).fetchall() == [(1, "x"), (2, "y")]


def test_create_function():
    pintaildb.create_function("plus_one", lambda x: x + 1, [int], int)
    assert pintaildb.sql("SELECT plus_one(41)").fetchall() == [(42,)]


def test_connect_takes_a_path(tmp_path: pathlib.Path):
    con = pintaildb.connect(tmp_path / "file.db")
    con.execute("CREATE TABLE t AS SELECT 1 AS x")
    con.close()
    con = pintaildb.connect(str(tmp_path / "file.db"), read_only=True)
    assert con.execute("SELECT x FROM t").fetchall() == [(1,)]
    con.close()


def test_threads_get_one_default_connection():
    seen = []

    def take():
        seen.append(pintaildb.default_connection())

    pintaildb.default_connection().close()
    threads = [threading.Thread(target=take) for _ in range(8)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert all(con is seen[0] for con in seen)
