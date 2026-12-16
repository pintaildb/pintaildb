"""Python functions as SQL scalar functions (create_function)."""

import datetime
import decimal

import pytest

import pintaildb

pa = pytest.importorskip("pyarrow")
pc = pytest.importorskip("pyarrow.compute")


def test_native_function(con):
    con.create_function("plus_one", lambda x: x + 1, [int], int)
    assert con.execute("SELECT plus_one(i) FROM range(3) t(i)").fetchall() == [(1,), (2,), (3,)]


def test_returns_connection(con):
    assert con.create_function("f", lambda x: x, ["INTEGER"], "INTEGER") is con


def test_types_from_annotations(con):
    def greet(name: str, times: int) -> str:
        return " ".join(["hi " + name] * times)

    con.create_function("greet", greet)
    assert con.execute("SELECT greet('ann', 2)").fetchone() == ("hi ann hi ann",)


def test_missing_annotation(con):
    with pytest.raises(TypeError):
        con.create_function("f", lambda x: x)


def test_sql_type_strings(con):
    con.create_function("half", lambda d: d / 2, ["DECIMAL(10,2)"], "DECIMAL(10,3)")
    assert con.execute("SELECT half(3.50)").fetchone() == (decimal.Decimal("1.750"),)
    with pytest.raises(pintaildb.Error):
        con.create_function("bad", lambda x: x, ["NOT_A_TYPE"], "INTEGER")


@pytest.mark.parametrize(
    "sql_type, value",
    [
        ("BOOLEAN", True),
        ("DOUBLE", 1.5),
        ("VARCHAR", "x"),
        ("BLOB", b"\x00\x01"),
        ("DATE", datetime.date(2020, 2, 29)),
        ("TIMESTAMP", datetime.datetime(2020, 1, 2, 3, 4, 5)),
        ("TIME", datetime.time(1, 2, 3)),
        ("INTEGER[]", [1, 2]),
        ("UUID", __import__("uuid").UUID(int=5)),
        ("HUGEINT", 2**100),
    ],
)
def test_identity_round_trip(con, sql_type, value):
    con.create_function("ident", lambda v: v, [sql_type], sql_type)
    assert con.execute("SELECT ident(?::" + sql_type + ")", [value]).fetchone() == (value,)


def test_python_type_specs(con):
    con.create_function("lengths", lambda items: [len(s) for s in items], [list[str]], list[int])
    assert con.execute("SELECT lengths(['a', 'bcd'])").fetchone() == ([1, 3],)


def test_null_handling(con):
    calls = []

    def note(x):
        calls.append(x)
        return 0 if x is None else x

    con.create_function("default_nulls", note, [int], int)
    assert con.execute("SELECT default_nulls(x) FROM (VALUES (1), (NULL)) t(x)").fetchall() == [(1,), (None,)]
    assert calls == [1]
    con.create_function("special_nulls", note, [int], int, null_handling="special")
    assert con.execute("SELECT special_nulls(x) FROM (VALUES (1), (NULL)) t(x)").fetchall() == [(1,), (0,)]


def test_exception_fails_query(con):
    con.create_function("boom", lambda x: 1 / 0, [int], int)
    with pytest.raises(pintaildb.InvalidInputException) as info:
        con.execute("SELECT boom(1)")
    assert "ZeroDivisionError" in str(info.value)
    assert "boom" in str(info.value)
    assert con.execute("SELECT 1").fetchone() == (1,)


def test_exception_return_null(con):
    con.create_function("safe_inverse", lambda x: 1 / x, [int], float, exception_handling="return_null")
    assert con.execute("SELECT safe_inverse(x) FROM (VALUES (2), (0)) t(x)").fetchall() == [(0.5,), (None,)]


def test_wrong_return_type(con):
    con.create_function("not_an_int", lambda x: "text", [int], int)
    with pytest.raises(pintaildb.Error):
        con.execute("SELECT not_an_int(1)")


def test_arrow_function(con):
    con.create_function("upper", lambda s: pc.utf8_upper(s), ["VARCHAR"], "VARCHAR", type="arrow")
    assert con.execute("SELECT upper(x) FROM (VALUES ('ab'), (NULL)) t(x)").fetchall() == [("AB",), (None,)]


def test_arrow_function_two_arguments(con):
    con.create_function("add", lambda a, b: pc.add(a, b), [int, int], int, type="arrow")
    rows = con.execute("SELECT add(i, i * 10) FROM range(5000) t(i)").fetchall()
    assert rows[:3] == [(0,), (11,), (22,)]
    assert len(rows) == 5000


def test_arrow_function_wrong_length(con):
    con.create_function("short", lambda a: pa.array([1]), [int], int, type="arrow")
    with pytest.raises(pintaildb.InvalidInputException):
        con.execute("SELECT short(i) FROM range(3) t(i)")


def test_arrow_function_casts_result(con):
    con.create_function("as_int32", lambda a: pc.cast(a, pa.int32()), [int], "BIGINT", type="arrow")
    assert con.execute("SELECT as_int32(7)").fetchone() == (7,)


def test_many_rows_in_parallel(con):
    con.create_function("double_it", lambda x: x * 2, [int], int)
    assert con.execute("SELECT sum(double_it(i)) FROM range(200000) t(i)").fetchone() == (2 * sum(range(200000)),)


def test_in_where_and_group_by(con):
    con.create_function("parity", lambda x: "even" if x % 2 == 0 else "odd", [int], str)
    rows = con.execute(
        "SELECT parity(i) AS p, count(*) FROM range(10) t(i) WHERE parity(i) <> 'none' GROUP BY p ORDER BY p"
    ).fetchall()
    assert rows == [("even", 5), ("odd", 5)]


def test_side_effects(con):
    counter = iter(range(1000))
    con.create_function("next_number", lambda x: next(counter), [int], int, side_effects=True)
    rows = con.execute("SELECT next_number(1) FROM range(3)").fetchall()
    assert sorted(r[0] for r in rows) == [0, 1, 2]


def test_bad_options(con):
    with pytest.raises(pintaildb.InvalidInputException):
        con.create_function("f", lambda x: x, [int], int, type="vectorized")
    with pytest.raises(pintaildb.InvalidInputException):
        con.create_function("f", lambda x: x, [int], int, null_handling="sometimes")
    with pytest.raises(TypeError):
        con.create_function("f", 42, [int], int)


def test_visible_to_cursors(con):
    con.create_function("shared", lambda x: x * 3, [int], int)
    cursor = con.cursor()
    assert cursor.execute("SELECT shared(2)").fetchone() == (6,)
    cursor.close()
