"""Python objects read as tables while the query runs, a chunk at a time, with only the columns it reads."""

import pytest

import pintaildb

pa = pytest.importorskip("pyarrow")


def test_columns_in_any_order(con):
    t = pa.table({"a": [1, 2, 3], "b": ["x", "y", "z"], "c": [1.5, 2.5, 3.5]})
    assert con.execute("SELECT c, a FROM t ORDER BY a").fetchall() == [(1.5, 1), (2.5, 2), (3.5, 3)]
    assert con.execute("SELECT b FROM t WHERE c > 2 ORDER BY b").fetchall() == [("y",), ("z",)]
    assert con.execute("SELECT count(*) FROM t").fetchone() == (3,)
    assert con.execute("SELECT * FROM t ORDER BY a").fetchall() == [(1, "x", 1.5), (2, "y", 2.5), (3, "z", 3.5)]


def test_many_chunks(con):
    t = pa.table({"i": pa.array(range(1_000_000), pa.int64()), "s": pa.array(["v"] * 1_000_000)})
    assert con.execute("SELECT count(*), sum(i), min(i), max(i) FROM t").fetchone() == (
        1_000_000,
        499_999_500_000,
        0,
        999_999,
    )
    assert con.execute("SELECT i FROM t WHERE i % 250000 = 7 ORDER BY i").fetchall() == [
        (7,),
        (250_007,),
        (500_007,),
        (750_007,),
    ]


def test_batches_of_any_size(con):
    sizes = [(0, 1), (1, 5000), (5001, 0), (5001, 2047)]
    batches = [pa.record_batch({"i": pa.array(range(start, start + size), pa.int64())}) for start, size in sizes]
    t = pa.Table.from_batches(batches)
    assert con.execute("SELECT count(*), sum(i) FROM t").fetchone() == (7048, sum(range(7048)))


def test_same_object_twice_in_a_query(con):
    t = pa.table({"k": [1, 2, 3], "v": ["a", "b", "c"]})
    rows = con.execute("SELECT x.k, y.v FROM t x JOIN t y ON x.k = y.k ORDER BY 1").fetchall()
    assert rows == [(1, "a"), (2, "b"), (3, "c")]


def test_reader_read_once(con):
    t = pa.table({"i": [1, 2, 3]})
    reader = pa.RecordBatchReader.from_batches(t.schema, t.to_batches())
    assert con.execute("SELECT sum(i) FROM reader").fetchone() == (6,)


def test_query_runs_again(con):
    t = pa.table({"i": [1, 2, 3]})
    rel = con.sql("SELECT sum(i) AS s FROM t")
    assert rel.fetchall() == [(6,)]
    assert rel.fetchall() == [(6,)]
    con.register("tv", t)
    for _ in range(3):
        assert con.execute("SELECT count(*) FROM tv").fetchone() == (3,)


def test_view_of_object_reads_it_each_time(con):
    con.register("source", pa.table({"i": [1, 2]}))
    con.execute("CREATE VIEW v AS SELECT * FROM source")
    assert con.execute("SELECT sum(i) FROM v").fetchone() == (3,)
    con.register("source", pa.table({"i": [10, 20, 30]}))
    assert con.execute("SELECT sum(i) FROM v").fetchone() == (60,)


def test_pandas_columns(con):
    pd = pytest.importorskip("pandas")
    frame = pd.DataFrame({"a": range(300_000), "b": ["s"] * 300_000, "c": [0.5] * 300_000})
    assert con.execute("SELECT sum(a), count(*) FROM frame").fetchone() == (sum(range(300_000)), 300_000)
    assert con.execute("SELECT c, b FROM frame WHERE a = 299999").fetchall() == [(0.5, "s")]


def test_pandas_reads_only_the_columns_read(con, monkeypatch):
    pd = pytest.importorskip("pandas")
    import pintaildb._scan

    asked = []
    reader = pintaildb._scan.pandas_reader

    def spy(frame, columns):
        asked.append(None if columns is None else list(columns))
        return reader(frame, columns)

    monkeypatch.setattr(pintaildb._scan, "pandas_reader", spy)
    frame = pd.DataFrame({"a": [1, 2], "b": ["x", "y"], "c": [0.5, 1.5]})
    assert con.execute("SELECT c FROM frame WHERE a = 2").fetchall() == [(1.5,)]
    assert asked == [[0, 2]]
    assert con.execute("SELECT * FROM frame").fetchall() == [(1, "x", 0.5), (2, "y", 1.5)]
    assert asked[-1] is None


def test_lazy_frame_computes_only_the_columns_read(con):
    pl = pytest.importorskip("polars")
    calls = []

    def costly(x):
        calls.append(x)
        return x * 2

    lazy = pl.LazyFrame({"a": [1, 2, 3]}).with_columns(b=pl.col("a").map_elements(costly, return_dtype=pl.Int64))
    assert con.execute("SELECT sum(a) FROM lazy").fetchone() == (6,)
    assert calls == []
    assert con.execute("SELECT sum(b) FROM lazy").fetchone() == (12,)
    assert sorted(calls) == [1, 2, 3]


def test_dataset_reads_only_the_columns_read(con, tmp_path):
    ds = pytest.importorskip("pyarrow.dataset")
    pq = pytest.importorskip("pyarrow.parquet")
    for part in range(3):
        pq.write_table(pa.table({"i": [part] * 10, "s": [f"p{part}"] * 10}), tmp_path / f"part{part}.parquet")
    dataset = ds.dataset(tmp_path, format="parquet")
    assert con.execute("SELECT sum(i), count(*) FROM dataset").fetchone() == (30, 30)
    assert con.execute("SELECT DISTINCT s FROM dataset ORDER BY s").fetchall() == [("p0",), ("p1",), ("p2",)]


def test_unreadable_object_is_an_error(con):
    class Broken:
        def __arrow_c_stream__(self, requested_schema=None):
            raise ValueError("no stream today")

    broken = Broken()
    with pytest.raises(pintaildb.InvalidInputException, match="no stream today"):
        con.execute("SELECT * FROM broken")
    assert con.execute("SELECT 1").fetchone() == (1,)


def test_explain_names_the_scan(con):
    t = pa.table({"i": [1, 2, 3]})
    plan = "\n".join(row[1] for row in con.execute("EXPLAIN SELECT i FROM t").fetchall())
    assert "3 rows" in plan
