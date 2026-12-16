"""The Relation API: queries built a step at a time, and the connection methods that make relations."""

import pytest

import pintaildb


@pytest.fixture
def people(con):
    con.execute(
        "CREATE TABLE people AS SELECT * FROM (VALUES (1, 'ann', 30, 'a'), (2, 'bob', 25, 'b'), "
        "(3, 'cy', 35, 'a'), (4, 'dee', NULL, 'c')) t(id, name, age, team)"
    )
    return con.table("people")


def test_table(people):
    assert people.alias == "people"
    assert people.columns == ["id", "name", "age", "team"]
    assert people.types == ["INTEGER", "VARCHAR", "INTEGER", "VARCHAR"]
    assert people.dtypes == people.types
    assert len(people.fetchall()) == 4
    assert len(people) == 4


def test_table_in_schema(con):
    con.execute("CREATE SCHEMA s; CREATE TABLE s.t AS SELECT 1 AS x")
    rel = con.table("s.t")
    assert rel.alias == "t"
    assert rel.fetchall() == [(1,)]


def test_missing_table_fails_when_made(con):
    with pytest.raises(pintaildb.CatalogException):
        con.table("nope")


def test_filter_project_order_limit(people):
    rel = people.filter("age > 26").project("name", "age + 1 AS next_age").order("name DESC").limit(5)
    assert rel.columns == ["name", "next_age"]
    assert rel.fetchall() == [("cy", 36), ("ann", 31)]


def test_select_and_sort(people):
    assert people.select("id").sort("id DESC").limit(2).fetchall() == [(4,), (3,)]


def test_limit_offset(people):
    assert people.order("id").limit(2, offset=1).project("id").fetchall() == [(2,), (3,)]


def test_aggregate(people):
    rel = people.aggregate("team, count(*) AS n, max(age) AS oldest", "team").order("team")
    assert rel.fetchall() == [("a", 2, 35), ("b", 1, 25), ("c", 1, None)]
    assert people.aggregate("count(*)").fetchall() == [(4,)]
    assert people.aggregate(["team", "count(*)"], ["team"]).order("team").fetchall() == [
        ("a", 2),
        ("b", 1),
        ("c", 1),
    ]


def test_distinct(people):
    assert people.project("team").distinct().order("team").fetchall() == [("a",), ("b",), ("c",)]


def test_relations_are_immutable(people):
    filtered = people.filter("id = 1")
    assert len(people.fetchall()) == 4
    assert filtered.fetchall() == [(1, "ann", 30, "a")]


def test_column_attribute(people):
    assert people.name.order("name").limit(1).fetchall() == [("ann",)]
    with pytest.raises(AttributeError):
        people.no_such_column  # noqa: B018


def test_join_using(con, people):
    teams = con.sql("SELECT * FROM (VALUES ('a', 'red'), ('b', 'blue')) t(team, color)")
    rel = people.join(teams, "team").project("name", "color").order("name")
    assert rel.fetchall() == [("ann", "red"), ("bob", "blue"), ("cy", "red")]


def test_join_kinds(con, people):
    teams = con.sql("SELECT * FROM (VALUES ('a', 'red'), ('z', 'none')) t(team, color)")
    assert len(people.join(teams, "team", how="left").fetchall()) == 4
    assert len(people.join(teams, "team", how="outer").fetchall()) == 5
    assert people.join(teams, "team", how="anti").project("name").order("name").fetchall() == [("bob",), ("dee",)]
    assert len(people.join(teams, "team", how="semi").fetchall()) == 2
    with pytest.raises(pintaildb.InvalidInputException):
        people.join(teams, "team", how="sideways")


def test_join_on_aliases(con, people):
    a = people.set_alias("a")
    b = people.set_alias("b")
    pairs = (
        a.join(b, "a.team = b.team AND a.id < b.id")
        .filter("a.age IS NOT NULL")
        .project("a.name AS first", "b.name AS second")
    )
    assert pairs.fetchall() == [("ann", "cy")]
    counts = a.join(b, "a.team = b.team").aggregate("a.team, count(*)", "a.team").order("1")
    assert counts.fetchall() == [("a", 4), ("b", 1), ("c", 1)]


def test_join_needs_distinct_aliases(people):
    with pytest.raises(pintaildb.InvalidInputException):
        people.join(people, "id")


def test_set_operations(con):
    a = con.sql("SELECT * FROM range(5) t(i)")
    b = con.sql("SELECT * FROM range(3, 8) t(i)")
    assert sorted(a.union(b).fetchall()) == sorted([(i,) for i in list(range(5)) + list(range(3, 8))])
    assert sorted(a.except_(b).fetchall()) == [(0,), (1,), (2,)]
    assert sorted(a.intersect(b).fetchall()) == [(3,), (4,)]
    assert len(a.cross(b.set_alias("other")).fetchall()) == 25


def test_sql_runs_other_statements_now(con):
    assert con.sql("CREATE TABLE t (i INT)") is None
    assert con.sql("INSERT INTO t VALUES (1), (2)") is None
    assert con.sql("SELECT sum(i) FROM t").fetchone() == (3,)
    rel = con.sql("INSERT INTO t VALUES (3); SELECT count(*) FROM t")
    assert rel.fetchall() == [(3,)]
    assert con.query("SELECT 1").fetchall() == [(1,)]
    assert con.from_query("SELECT 2").fetchall() == [(2,)]


def test_sql_error_when_made(con):
    with pytest.raises(pintaildb.BinderException):
        con.sql("SELECT no_such_column")


def test_relation_runs_again(con):
    con.execute("CREATE TABLE t AS SELECT 1 AS i")
    rel = con.table("t")
    assert rel.fetchall() == [(1,)]
    con.execute("INSERT INTO t VALUES (2)")
    assert sorted(rel.fetchall()) == [(1,), (2,)]


def test_fetchone_and_fetchmany(con):
    rel = con.sql("SELECT * FROM range(5) t(i)")
    assert rel.fetchone() == (0,)
    assert rel.fetchmany(2) == [(1,), (2,)]
    assert rel.fetchall() == [(3,), (4,)]
    # the result was used up: the next fetch runs the query again
    assert rel.fetchone() == (0,)


def test_fetchmany_short_last_chunk_then_empty(con):
    rel = con.sql("SELECT * FROM range(5) t(i)")
    assert rel.fetchmany(2) == [(0,), (1,)]
    assert rel.fetchmany(2) == [(2,), (3,)]
    assert rel.fetchmany(2) == [(4,)]
    # the rows ran out: `[]` once, then the query runs again
    assert rel.fetchmany(2) == []
    assert rel.fetchmany(2) == [(0,), (1,)]


@pytest.mark.parametrize(("rows", "size"), [(5, 2), (6, 2), (0, 3), (7, 10)])
def test_fetchmany_loop_ends(con, rows, size):
    rel = con.sql(f"SELECT * FROM range({rows}) t(i)")
    seen = []
    for _ in range(rows + 2):
        chunk = rel.fetchmany(size)
        if not chunk:
            break
        seen.extend(chunk)
    else:
        pytest.fail("fetchmany never returned []")
    assert seen == [(i,) for i in range(rows)]


def test_fetchone_loop_ends(con):
    rel = con.sql("SELECT * FROM range(3) t(i)")
    seen = []
    while (row := rel.fetchone()) is not None:
        seen.append(row)
        assert len(seen) <= 3
    assert seen == [(0,), (1,), (2,)]
    assert rel.fetchone() == (0,)


def test_fetchmany_zero_keeps_position(con):
    rel = con.sql("SELECT * FROM range(3) t(i)")
    assert rel.fetchone() == (0,)
    assert rel.fetchmany(0) == []
    assert rel.fetchall() == [(1,), (2,)]


def test_relation_leaves_connection_result(con):
    con.execute("SELECT 'connection'")
    con.sql("SELECT 'relation'").fetchall()
    assert con.fetchall() == [("connection",)]


def test_create_insert_view(con, people):
    people.filter("team = 'a'").create("team_a")
    assert con.table("team_a").project("name").order("name").fetchall() == [("ann",), ("cy",)]
    people.filter("team = 'b'").insert_into("team_a")
    assert len(con.table("team_a").fetchall()) == 3
    people.filter("age IS NULL").create_view("no_age")
    assert con.sql("SELECT name FROM no_age").fetchall() == [("dee",)]
    people.filter("id = 1").to_view("no_age")
    assert con.sql("SELECT name FROM no_age").fetchall() == [("ann",)]


def test_explain_and_sql_query(people):
    rel = people.filter("id = 1")
    assert "people" in rel.sql_query()
    assert "Scan" in rel.explain()


def test_explain_with_params(con):
    con.execute("CREATE TABLE t AS SELECT range AS i FROM range(100)")
    by_position = con.sql("SELECT * FROM t WHERE i > ?", params=[90])
    assert "Scan" in by_position.explain()
    by_name = con.sql("SELECT * FROM t WHERE i > $low", params={"low": 90})
    assert "Scan" in by_name.explain()
    # the values carry over to relations built from it
    assert "Scan" in by_position.union(con.sql("SELECT * FROM t WHERE i < ?", params=[5])).explain()


def test_explain_statement_through_prepare(con):
    con.execute("CREATE TABLE t AS SELECT range AS i FROM range(100)")
    rows = con.execute("EXPLAIN SELECT * FROM t WHERE i > ?", [90]).fetchall()
    assert rows[0][0] == "physical_plan"
    rel = con.sql("EXPLAIN SELECT * FROM t")
    assert rel.columns == ["explain_key", "explain_value"]
    assert "Scan" in rel.fetchall()[0][1]


def test_show_and_repr(people, capsys):
    text = repr(people.project("id", "name").order("id").limit(2))
    assert "│ id      │" not in text  # names are centred
    assert "integer" in text and "varchar" in text
    assert "ann" in text and "bob" in text
    assert text.rstrip().endswith("(2 rows)")
    people.show(max_rows=1)
    printed = capsys.readouterr().out
    assert "more than 1 rows" in printed


def test_relation_over_relation_objects(con):
    pa = pytest.importorskip("pyarrow")

    def make():
        local_rows = pa.table({"k": [1, 2, 3]})
        return con.sql("SELECT k FROM local_rows")

    rel = make()
    # local_rows is out of scope here: the relation kept it when it was made
    assert rel.filter("k > 1").fetchall() == [(2,), (3,)]


def test_from_arrow_and_df(con):
    pa = pytest.importorskip("pyarrow")
    rel = con.from_arrow(pa.table({"a": [1, 2]}))
    assert rel.aggregate("sum(a)").fetchall() == [(3,)]
    pd = pytest.importorskip("pandas")
    assert con.from_df(pd.DataFrame({"b": ["x"]})).fetchall() == [("x",)]
    with pytest.raises(pintaildb.NotSupportedError):
        con.from_arrow([1, 2])


def test_relation_outputs(con):
    pa = pytest.importorskip("pyarrow")
    rel = con.sql("SELECT i, 'x' || i AS s FROM range(3) t(i)")
    assert rel.arrow().num_rows == 3
    assert rel.fetch_arrow_table().column("s").to_pylist() == ["x0", "x1", "x2"]
    assert [b.num_rows for b in rel.fetch_record_batch(2)] == [2, 1]
    assert pa.table(rel).num_rows == 3
    pl = pytest.importorskip("polars")
    assert rel.pl().height == 3
    assert pl.DataFrame(rel).height == 3


def test_read_csv(con, tmp_path):
    path = tmp_path / "people.csv"
    path.write_text("id|name\n1|ann\n2|bob\n")
    rel = con.read_csv(str(path), delim="|", header=True)
    assert rel.columns == ["id", "name"]
    assert rel.fetchall() == [(1, "ann"), (2, "bob")]
    typed = con.read_csv(path, delim="|", header=True, columns={"id": "VARCHAR", "name": "VARCHAR"})
    assert typed.types == ["VARCHAR", "VARCHAR"]
    both = con.read_csv([str(path), str(path)], delim="|", header=True)
    assert len(both.fetchall()) == 4


def test_read_parquet(con, tmp_path):
    path = str(tmp_path / "t.parquet")
    con.execute(f"COPY (SELECT i, i * 2 AS j FROM range(4) t(i)) TO '{path}' (FORMAT parquet)")
    rel = con.read_parquet(path)
    assert rel.columns == ["i", "j"]
    assert rel.aggregate("sum(j)").fetchall() == [(12,)]


def test_read_json(con, tmp_path):
    path = tmp_path / "t.json"
    path.write_text('[{"a": 1, "b": "x"}, {"a": 2, "b": "y"}]')
    assert con.read_json(str(path)).order("a").fetchall() == [(1, "x"), (2, "y")]


def test_relation_after_close(con):
    rel = con.sql("SELECT 1")
    con.close()
    with pytest.raises(pintaildb.ProgrammingError):
        rel.fetchall()
