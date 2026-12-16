"""Results stream while their query runs: rows come as they are fetched, never all in memory."""

import _thread
import threading

import pytest

import pintaildb

BIG = "SELECT i, i * 2 AS j FROM range(5000000) t(i)"


def test_fetch_a_little_of_a_big_result(con):
    con.execute(BIG)
    assert con.description[0][0] == "i"
    rows = con.fetchmany(3)
    assert len(rows) == 3 and all(j == 2 * i for i, j in rows)
    assert len(con.fetchmany(5000)) == 5000


def test_read_to_the_end(con):
    con.execute(BIG)
    total = 0
    count = 0
    while True:
        rows = con.fetchmany(100_000)
        if not rows:
            break
        count += len(rows)
        total += sum(i for i, _ in rows)
    assert count == 5_000_000
    assert total == sum(range(5_000_000))


def test_another_statement_closes_the_open_result(con):
    con.execute(BIG)
    con.fetchmany(10)
    assert con.execute("SELECT 42").fetchone() == (42,)
    assert con.execute("SELECT count(*) FROM range(10)").fetchone() == (10,)


def test_relation_on_the_connection_keeps_the_open_result(con):
    con.execute(BIG)
    first = con.fetchone()
    assert con.sql("SELECT 7 AS x").fetchall() == [(7,)]
    rest = con.fetchall()
    assert first == (0, 0) and len(rest) == 4_999_999 and rest[-1] == (4_999_999, 9_999_998)


def test_error_after_a_result_was_read_in(con):
    con.execute("SELECT CASE WHEN i = 4000000 THEN error('late boom') ELSE i END FROM range(5000000) t(i)")
    con.fetchone()
    con.sql("SELECT 1").fetchall()
    with pytest.raises(pintaildb.InvalidInputException, match="late boom"):
        con.fetchall()


def test_record_batch_reader_streams(con):
    reader = con.execute(BIG).fetch_record_batch(1_000_000)
    sizes = [batch.num_rows for batch in reader]
    assert sum(sizes) == 5_000_000
    assert max(sizes) <= 1_000_000


def test_reader_left_unread_then_closed_by_another_statement(con):
    pytest.importorskip("pyarrow")
    reader = con.execute(BIG).fetch_record_batch(1000)
    assert reader.read_next_batch().num_rows == 1000
    assert con.execute("SELECT 1").fetchone() == (1,)
    with pytest.raises(Exception, match="closed"):
        reader.read_all()


def test_reader_dropped_unread(con):
    reader = con.execute(BIG).fetch_record_batch(1000)
    del reader
    assert con.execute("SELECT 2").fetchone() == (2,)


def test_fetchone_after_the_reader_took_the_rest(con):
    con.execute("SELECT * FROM range(5) t(i)").fetch_record_batch()
    assert con.fetchone() is None


def test_error_while_streaming(con):
    sql = "SELECT CASE WHEN i = 4000000 THEN error('boom at four million') ELSE i END FROM range(5000000) t(i)"
    with pytest.raises(pintaildb.InvalidInputException, match="boom at four million"):
        con.execute(sql)
        con.fetchall()
    assert con.execute("SELECT 3").fetchone() == (3,)


def test_short_query_errors_in_execute(con):
    with pytest.raises(pintaildb.ConversionException):
        con.execute("SELECT 'abc'::INTEGER")


def test_ctrl_c_while_fetching(con):
    con.execute("SELECT count(*) FROM range(1)")  # the connection works
    con.execute("SELECT i FROM range(1000000000) t(i)")
    timer = threading.Timer(0.3, _thread.interrupt_main)
    timer.start()
    with pytest.raises(KeyboardInterrupt):
        while con.fetchmany(100_000):
            pass
    timer.join()
    assert con.execute("SELECT 5").fetchone() == (5,)


def test_python_function_in_a_streamed_query(con):
    con.create_function("twice", lambda x: x * 2, [int], int)
    reader = con.execute("SELECT twice(i) AS t FROM range(20000) t(i)").fetch_record_batch(5000)
    assert sum(sum(batch.column(0).to_pylist()) for batch in reader) == 2 * sum(range(20000))
    con.execute("SELECT twice(i) FROM range(20000) t(i)")
    assert len(con.fetchall()) == 20000


def test_polars_of_a_streamed_query_with_a_python_function(con):
    pytest.importorskip("polars")
    con.create_function("plus_one", lambda x: x + 1, [int], int)
    frame = con.execute("SELECT plus_one(i) AS p FROM range(10000) t(i)").pl()
    assert frame["p"].sum() == sum(range(1, 10001))


def test_transaction_with_an_open_result(con):
    con.execute("CREATE TABLE t (i INTEGER)")
    con.begin()
    con.execute("INSERT INTO t SELECT * FROM range(100000)")
    con.execute("SELECT * FROM t")
    con.fetchmany(10)
    con.commit()
    assert con.execute("SELECT count(*) FROM t").fetchone() == (100000,)


def test_close_while_streaming():
    con = pintaildb.connect()
    con.execute(BIG)
    con.fetchone()
    con.close()
    with pytest.raises(pintaildb.Error):
        con.execute("SELECT 1")


def test_dropped_while_streaming():
    con = pintaildb.connect()
    con.execute(BIG)
    con.fetchone()
    del con
    assert pintaildb.connect().execute("SELECT 1").fetchone() == (1,)


def test_cursors_stream_at_once(con):
    other = con.cursor()
    con.execute(BIG)
    other.execute(BIG)
    assert con.fetchmany(2) == other.fetchmany(2)
