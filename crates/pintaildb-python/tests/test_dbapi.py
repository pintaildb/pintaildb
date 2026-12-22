"""The DB API 2.0 (PEP 249) surface."""

import threading

import pytest

import pintaildb


def test_module_globals():
    assert pintaildb.apilevel == "2.0"
    assert pintaildb.threadsafety == 1
    assert pintaildb.paramstyle == "qmark"
    assert isinstance(pintaildb.__version__, str)


def test_exception_hierarchy():
    assert issubclass(pintaildb.Error, Exception)
    assert issubclass(pintaildb.Warning, Exception)
    for name in ["InterfaceError", "DatabaseError"]:
        assert issubclass(getattr(pintaildb, name), pintaildb.Error)
    for name in ["DataError", "OperationalError", "IntegrityError", "InternalError", "ProgrammingError",
                 "NotSupportedError"]:
        assert issubclass(getattr(pintaildb, name), pintaildb.DatabaseError)
    assert issubclass(pintaildb.CatalogException, pintaildb.ProgrammingError)
    assert issubclass(pintaildb.ConstraintException, pintaildb.IntegrityError)


def test_execute_returns_connection(con):
    assert con.execute("SELECT 1") is con


def test_fetchone_fetchmany_fetchall(con):
    con.execute("SELECT * FROM range(10) t(i)")
    assert con.fetchone() == (0,)
    assert con.fetchmany(3) == [(1,), (2,), (3,)]
    con.arraysize = 2
    assert con.fetchmany() == [(4,), (5,)]
    assert con.fetchall() == [(6,), (7,), (8,), (9,)]
    assert con.fetchone() is None
    assert con.fetchall() == []


def test_fetch_across_batches(con):
    rows = con.execute("SELECT i, i::VARCHAR FROM range(5000) t(i)").fetchall()
    assert len(rows) == 5000
    assert rows[2048] == (2048, "2048")
    assert rows[-1] == (4999, "4999")


def test_fetchmany_across_batches(con):
    con.execute("SELECT i FROM range(3000) t(i)")
    first = con.fetchmany(2047)
    second = con.fetchmany(10)
    assert first[-1] == (2046,)
    assert second == [(i,) for i in range(2047, 2057)]


def test_iteration(con):
    assert [row for row in con.execute("SELECT * FROM range(3)")] == [(0,), (1,), (2,)]


def test_description(con):
    assert con.description is None
    con.execute("SELECT 1 AS a, 'x' AS b")
    assert con.description == [
        ("a", "INTEGER", None, None, None, None, None),
        ("b", "VARCHAR", None, None, None, None, None),
    ]
    assert con.rowcount == -1


def test_fetch_without_result(con):
    with pytest.raises(pintaildb.ProgrammingError):
        con.fetchall()


def test_multiple_statements(con):
    assert con.execute("CREATE TABLE t (i INT); INSERT INTO t VALUES (1), (2); SELECT sum(i) FROM t").fetchall() == [
        (3,)
    ]


def test_qmark_parameters(con):
    assert con.execute("SELECT ? + ?, ?", [1, 2, "x"]).fetchall() == [(3, "x")]
    assert con.execute("SELECT $1 * 2", (21,)).fetchone() == (42,)


def test_named_parameters(con):
    assert con.execute("SELECT $a || $B", {"a": "x", "b": "y"}).fetchone() == ("xy",)


def test_string_is_not_a_parameter_list(con):
    with pytest.raises(pintaildb.ProgrammingError):
        con.execute("SELECT ?", "x")


def test_executemany(con):
    con.execute("CREATE TABLE t (i INT, s VARCHAR)")
    con.executemany("INSERT INTO t VALUES (?, ?)", [(1, "a"), (2, "b"), (3, None)])
    assert con.execute("SELECT * FROM t ORDER BY i").fetchall() == [(1, "a"), (2, "b"), (3, None)]


def test_transactions(con):
    con.execute("CREATE TABLE t (i INT)")
    con.begin()
    con.execute("INSERT INTO t VALUES (1)")
    con.rollback()
    assert con.execute("SELECT count(*) FROM t").fetchone() == (0,)
    con.begin()
    con.execute("INSERT INTO t VALUES (1)")
    con.commit()
    assert con.execute("SELECT count(*) FROM t").fetchone() == (1,)
    # no transaction open: commit and rollback do nothing
    con.commit()
    con.rollback()


def test_cursor_shares_database(con):
    con.execute("CREATE TABLE t AS SELECT 7 AS v")
    cur = con.cursor()
    assert cur is not con
    assert cur.execute("SELECT v FROM t").fetchall() == [(7,)]
    # results are per cursor
    con.execute("SELECT 1")
    cur.execute("SELECT 2")
    assert con.fetchall() == [(1,)]
    cur.close()


def test_close(con):
    con.close()
    con.close()
    with pytest.raises(pintaildb.ProgrammingError):
        con.execute("SELECT 1")
    with pytest.raises(pintaildb.ProgrammingError):
        con.fetchall()


def test_context_manager():
    with pintaildb.connect() as con:
        assert con.execute("SELECT 1").fetchone() == (1,)
    with pytest.raises(pintaildb.ProgrammingError):
        con.execute("SELECT 1")


def test_file_database(tmp_path):
    path = str(tmp_path / "test.db")
    with pintaildb.connect(path) as con:
        con.execute("CREATE TABLE t AS SELECT 'kept' AS v")
    with pintaildb.connect(path, read_only=True) as con:
        assert con.execute("SELECT v FROM t").fetchall() == [("kept",)]
        with pytest.raises(pintaildb.Error):
            con.execute("INSERT INTO t VALUES ('x')")


def test_two_connects_share_the_database(tmp_path):
    # two connect() calls on one file are one database, as cursors are: each sees the other's commits, and neither
    # undoes them when it closes
    path = str(tmp_path / "shared.db")
    a = pintaildb.connect(path)
    a.execute("CREATE TABLE t (x INT); INSERT INTO t VALUES (1)")
    b = pintaildb.connect(tmp_path / "." / "shared.db")
    a.execute("INSERT INTO t VALUES (2)")
    b.execute("INSERT INTO t VALUES (3)")
    assert a.execute("SELECT x FROM t ORDER BY x").fetchall() == [(1,), (2,), (3,)]
    assert b.execute("SELECT x FROM t ORDER BY x").fetchall() == [(1,), (2,), (3,)]
    a.close()
    assert b.execute("SELECT count(*) FROM t").fetchone() == (3,)
    b.close()
    with pintaildb.connect(path) as c:
        assert c.execute("SELECT x FROM t ORDER BY x").fetchall() == [(1,), (2,), (3,)]


def test_two_connects_one_transaction_each(tmp_path):
    path = str(tmp_path / "tx.db")
    with pintaildb.connect(path) as a, pintaildb.connect(path) as b:
        a.execute("CREATE TABLE t (x INT)")
        a.begin()
        a.execute("INSERT INTO t VALUES (1)")
        assert b.execute("SELECT count(*) FROM t").fetchone() == (0,)
        a.commit()
        assert b.execute("SELECT count(*) FROM t").fetchone() == (1,)


def test_connect_other_read_only_while_open(tmp_path):
    path = str(tmp_path / "ro.db")
    con = pintaildb.connect(path)
    con.execute("CREATE TABLE t AS SELECT 1 AS x")
    with pytest.raises(pintaildb.ConnectionException, match="different configuration"):
        pintaildb.connect(path, read_only=True)
    # closing lets the database go, though the object is still there: then the file opens read-only
    con.close()
    with pintaildb.connect(path, read_only=True) as ro:
        assert ro.execute("FROM t").fetchall() == [(1,)]
        # read-only connections share it too
        with pintaildb.connect(path, read_only=True) as ro2:
            assert ro2.execute("FROM t").fetchall() == [(1,)]
    assert con is not None


def test_connect_again_with_other_settings(tmp_path):
    path = str(tmp_path / "settings.db")
    with pintaildb.connect(path) as a, pintaildb.connect(path, config={"default_order": "desc"}) as b:
        a.execute("CREATE TABLE t AS SELECT * FROM range(3) r(x)")
        assert b.execute("FROM t ORDER BY x").fetchall() == [(2,), (1,), (0,)]


def test_attach_a_file_that_is_open(tmp_path):
    path = str(tmp_path / "open.db")
    with pintaildb.connect(path) as a, pintaildb.connect() as b:
        a.execute("CREATE TABLE t AS SELECT 1 AS x")
        for con in (a, b):
            with pytest.raises(pintaildb.Error, match="already attached by database \"open\""):
                con.execute(f"ATTACH '{path}' AS again")
        a.close()
        b.execute(f"ATTACH '{path}' AS again")
        assert b.execute("FROM again.t").fetchall() == [(1,)]
        # and the other way round
        with pytest.raises(pintaildb.Error, match="Make another connection"):
            pintaildb.connect(path)
        b.execute("DETACH again")
        with pintaildb.connect(path) as c:
            assert c.execute("FROM t").fetchall() == [(1,)]


def test_connect_again_while_a_result_is_alive(tmp_path):
    # the database stays open for whoever still reads from it, and connect() gives that one
    path = str(tmp_path / "alive.db")
    con = pintaildb.connect(path)
    con.execute("CREATE TABLE t AS SELECT * FROM range(100000) r(x)")
    cursor = con.cursor()
    cursor.execute("FROM t")
    assert cursor.fetchone() == (0,)
    relation = con.table("t")
    con.close()
    with pintaildb.connect(path) as again:
        again.execute("INSERT INTO t VALUES (-1)")
        assert again.execute("SELECT count(*) FROM t").fetchone() == (100001,)
    assert cursor.fetchone() == (1,)
    cursor.close()
    with pintaildb.connect(path) as again:
        assert again.execute("SELECT count(*) FROM t").fetchone() == (100001,)
    assert relation is not None


def test_closed_connection_cursor_and_relation(tmp_path):
    path = str(tmp_path / "closed.db")
    con = pintaildb.connect(path)
    rel = con.sql("SELECT 1 AS x")
    con.close()
    with pytest.raises(pintaildb.ConnectionException):
        con.cursor()
    with pintaildb.connect(path) as other:
        with pytest.raises(pintaildb.InvalidInputException, match="closed"):
            other.execute("SELECT * FROM rel")


def test_relation_of_a_shared_database(tmp_path):
    # a relation from one connect() can be named on another of the same file: it is the same database
    path = str(tmp_path / "rel.db")
    with pintaildb.connect(path) as a, pintaildb.connect(path) as b:
        a.execute("CREATE TABLE t AS SELECT * FROM range(3) r(x)")
        rel = a.table("t")
        assert b.execute("SELECT sum(x) FROM rel").fetchone() == (3,)


def test_config(con):
    with pintaildb.connect(config={"threads": 2, "default_order": "desc"}) as c:
        assert c.description is None
        assert c.execute("SELECT current_setting('threads')").fetchone() == (2,)
        assert c.execute("SELECT * FROM range(3) ORDER BY 1").fetchall() == [(2,), (1,), (0,)]


def test_threads_with_own_cursors(con):
    con.execute("CREATE TABLE t AS SELECT * FROM range(1000) t(i)")
    results = []

    def work():
        cur = con.cursor()
        results.append(cur.execute("SELECT sum(i) FROM t").fetchone()[0])
        cur.close()

    threads = [threading.Thread(target=work) for _ in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert results == [499500] * 4
