"""con.sql(query, params=...): a relation whose reads bind the values given at the call; and pintaildb.query_df."""

import pytest

import pintaildb


@pytest.fixture
def con():
    con = pintaildb.connect()
    con.execute("CREATE TABLE t AS SELECT range AS i FROM range(6)")
    yield con
    con.close()


def test_positional_and_named(con):
    assert con.sql("SELECT i FROM t WHERE i > ? ORDER BY i", params=[3]).fetchall() == [(4,), (5,)]
    assert con.sql("SELECT i FROM t WHERE i < $n ORDER BY i", params={"n": 2}).fetchall() == [(0,), (1,)]
    assert con.query("SELECT ? + 1", params=[1]).fetchall() == [(2,)]
    assert con.from_query("SELECT $x", params={"x": "a"}).fetchall() == [("a",)]


def test_the_types_come_from_the_values(con):
    rel = con.sql("SELECT ? AS a, ? AS b", params=[1, "x"])
    assert rel.columns == ["a", "b"]
    assert rel.types == ["BIGINT", "VARCHAR"]


def test_every_read_binds_again_and_sees_new_rows(con):
    rel = con.sql("SELECT count(*) FROM t WHERE i >= ?", params=[3])
    assert rel.fetchall() == [(3,)]
    con.execute("INSERT INTO t VALUES (10)")
    assert rel.fetchall() == [(4,)]


def test_the_values_are_those_of_the_call(con):
    values = [1, [1, 2]]
    rel = con.sql("SELECT ? AS p, ? AS l", params=values)
    values[0] = 9
    values[1].append(3)
    assert rel.fetchall() == [(1, [1, 2])]


def test_an_error_in_the_values_raises_at_the_read(con):
    rel = con.sql("SELECT i, error(?) AS e FROM t", params=["boom"])
    assert rel.columns == ["i", "e"]
    with pytest.raises(pintaildb.InvalidInputException, match="boom"):
        rel.fetchall()


def test_steps_over_it_keep_the_values(con):
    rel = con.sql("SELECT i FROM t WHERE i > ?", params=[1]).filter("i < 4").order("i").limit(1)
    assert rel.fetchall() == [(2,)]
    assert con.sql("SELECT i FROM t WHERE i > ?", params=[3]).aggregate("sum(i)").fetchall() == [(9,)]
    assert len(con.sql("SELECT i FROM t WHERE i > ?", params=[3])) == 2


def test_two_relations_combine(con):
    left = con.sql("SELECT ? AS a", params=[1])
    right = con.sql("SELECT ? AS b, ? AS c", params=[2, 3])
    assert left.cross(right).fetchall() == [(1, 2, 3)]
    assert sorted(left.union(con.sql("SELECT ? AS a", params=[2])).fetchall()) == [(1,), (2,)]
    named = con.sql("SELECT $x AS a", params={"x": 1})
    assert named.cross(con.sql("SELECT $y AS b", params={"y": 2})).fetchall() == [(1, 2)]
    assert named.union(named).fetchall() == [(1,), (1,)]


def test_combinations_that_cannot_be_bound_are_refused(con):
    with pytest.raises(pintaildb.InvalidInputException):
        con.sql("SELECT $x AS a", params={"x": 1}).cross(con.sql("SELECT $x AS b", params={"x": 2}))
    with pytest.raises(pintaildb.InvalidInputException, match="numbered"):
        con.sql("SELECT $1 AS a", params=[1]).cross(con.sql("SELECT ? AS b", params=[2]))
    with pytest.raises(pintaildb.InvalidInputException, match="by position"):
        con.sql("SELECT ? AS a", params=[1]).cross(con.sql("SELECT $x AS b", params={"x": 2}))


def test_two_spellings_of_one_name_are_refused(con):
    with pytest.raises(pintaildb.InvalidInputException, match="differ only in case"):
        con.sql("SELECT $P, $p", params={"P": 1, "p": 2})
    assert con.sql("SELECT $P AS a, $p AS b", params={"p": 1}).fetchall() == [(1, 1)]


def test_wrong_values_are_refused_at_the_call(con):
    with pytest.raises(pintaildb.Error):
        con.sql("SELECT ?, ?", params=[1])
    with pytest.raises(pintaildb.InvalidInputException, match="single statement"):
        con.sql("SELECT 1; SELECT ?", params=[1])


def test_a_statement_without_rows_runs_with_the_values(con):
    assert con.sql("INSERT INTO t VALUES (?)", params=[42]) is None
    assert con.sql("SELECT max(i) FROM t").fetchall() == [(42,)]


def test_writes_and_views(con, tmp_path):
    rel = con.sql("SELECT i FROM t WHERE i < ?", params=[2])
    rel.create("small")
    assert con.sql("SELECT count(*) FROM small").fetchall() == [(2,)]
    rel.write_csv(str(tmp_path / "small.csv"))
    assert (tmp_path / "small.csv").read_text().splitlines() == ["i", "0", "1"]
    with pytest.raises(pintaildb.InvalidInputException, match="view"):
        rel.create_view("v")


def test_a_relation_with_values_named_in_a_query_is_refused(con):
    rel = con.sql("SELECT ? AS a", params=[1])
    with pytest.raises(pintaildb.InvalidInputException, match="params="):
        con.sql("SELECT * FROM rel").fetchall()


def test_numbered_markers_are_found_outside_strings(con):
    assert con.sql("SELECT '$1' AS a, ? AS b", params=[1]).cross(con.sql("SELECT ? AS c", params=[2])).fetchall() == [
        ("$1", 1, 2)
    ]


def test_module_sql_and_query_df():
    pd = pytest.importorskip("pandas")
    assert pintaildb.sql("SELECT ? * 2", params=[21]).fetchall() == [(42,)]
    frame = pd.DataFrame({"a": [1, 2, 3]})
    rel = pintaildb.query_df(frame, "data", "SELECT sum(a) FROM data")
    assert rel is not None
    assert rel.fetchall() == [(6,)]
    con = pintaildb.connect()
    assert pintaildb.query_df(frame, "d", "SELECT count(*) FROM d", connection=con).fetchall() == [(3,)]
