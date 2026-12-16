"""SQL types to Python objects, and Python parameters to SQL values."""

import datetime
import decimal
import uuid

import pytest

UTC = datetime.timezone.utc


@pytest.mark.parametrize(
    "sql, expected",
    [
        ("NULL", None),
        ("true", True),
        ("-7::TINYINT", -7),
        ("-300::SMALLINT", -300),
        ("70000::INTEGER", 70000),
        ("(-9223372036854775808)::BIGINT", -(2**63)),
        ("255::UTINYINT", 255),
        ("65535::USMALLINT", 65535),
        ("4294967295::UINTEGER", 2**32 - 1),
        ("18446744073709551615::UBIGINT", 2**64 - 1),
        ("(-170141183460469231731687303715884105728)::HUGEINT", -(2**127)),
        ("340282366920938463463374607431768211455::UHUGEINT", 2**128 - 1),
        ("1.5::FLOAT", 1.5),
        ("0.1::DOUBLE", 0.1),
        ("123.45::DECIMAL(5,2)", decimal.Decimal("123.45")),
        ("-0.001::DECIMAL(10,3)", decimal.Decimal("-0.001")),
        ("12345678901234567890.123456789::DECIMAL(38,9)", decimal.Decimal("12345678901234567890.123456789")),
        ("'héllo'", "héllo"),
        ("'\\x00\\xFF'::BLOB", b"\x00\xff"),
        ("DATE '2024-02-29'", datetime.date(2024, 2, 29)),
        ("DATE '1969-12-31'", datetime.date(1969, 12, 31)),
        ("DATE '0001-01-01'", datetime.date(1, 1, 1)),
        ("'infinity'::DATE", datetime.date.max),
        ("'-infinity'::DATE", datetime.date.min),
        ("TIME '13:45:30.123456'", datetime.time(13, 45, 30, 123456)),
        ("TIMESTAMP '2024-01-02 03:04:05.678901'", datetime.datetime(2024, 1, 2, 3, 4, 5, 678901)),
        ("TIMESTAMP '1900-01-01 00:00:00'", datetime.datetime(1900, 1, 1)),
        ("TIMESTAMP_S '2024-01-02 03:04:05'", datetime.datetime(2024, 1, 2, 3, 4, 5)),
        ("TIMESTAMP_MS '2024-01-02 03:04:05.123'", datetime.datetime(2024, 1, 2, 3, 4, 5, 123000)),
        ("TIMESTAMP_NS '2024-01-02 03:04:05.123456789'", datetime.datetime(2024, 1, 2, 3, 4, 5, 123456)),
        ("TIMESTAMPTZ '2024-01-02 03:04:05+00'", datetime.datetime(2024, 1, 2, 3, 4, 5, tzinfo=UTC)),
        ("INTERVAL '1 month 2 days 3 seconds'", datetime.timedelta(days=32, seconds=3)),
        ("'12345678-1234-5678-1234-567812345678'::UUID", uuid.UUID("12345678-1234-5678-1234-567812345678")),
        ("[1, NULL, 3]", [1, None, 3]),
        ("[[1], [], NULL]", [[1], [], None]),
        ("['a', 'b']::VARCHAR[2]", ["a", "b"]),
        ("{'a': 1, 'b': 'x'}", {"a": 1, "b": "x"}),
        ("{'a': [1, 2], 'b': {'c': DATE '2020-01-01'}}", {"a": [1, 2], "b": {"c": datetime.date(2020, 1, 1)}}),
        ("MAP {'k1': 1, 'k2': 2}", {"k1": 1, "k2": 2}),
        ("'b'::ENUM('a', 'b')", "b"),
        ("union_value(num := 2)::UNION(num INTEGER, str VARCHAR)", 2),
    ],
)
def test_result_types(con, sql, expected):
    value = con.execute(f"SELECT {sql}").fetchone()[0]
    assert value == expected
    assert type(value) is type(expected)


def test_nulls_in_every_column_type(con):
    row = con.execute(
        "SELECT NULL::INT, NULL::VARCHAR, NULL::DECIMAL(5,2), NULL::DATE, NULL::TIMESTAMP, NULL::INT[], "
        "NULL::STRUCT(a INT), NULL::UUID, NULL::BOOLEAN, NULL::BLOB"
    ).fetchone()
    assert row == (None,) * 10


def test_column_of_mixed_nulls(con):
    rows = con.execute("SELECT CASE WHEN i % 2 = 0 THEN i END FROM range(4) t(i)").fetchall()
    assert rows == [(0,), (None,), (2,), (None,)]


@pytest.mark.parametrize(
    "value, sql_type",
    [
        (None, '"NULL"'),
        (True, "BOOLEAN"),
        (42, "BIGINT"),
        (2**70, "HUGEINT"),
        (2**127 + 1, "UHUGEINT"),
        (1.25, "DOUBLE"),
        ("text", "VARCHAR"),
        (b"\x01\x02", "BLOB"),
        (bytearray(b"\x03"), "BLOB"),
        (decimal.Decimal("123.450"), "DECIMAL(6,3)"),
        (decimal.Decimal("-1E+3"), "DECIMAL(4,0)"),
        (datetime.date(2024, 2, 29), "DATE"),
        (datetime.time(1, 2, 3, 4), "TIME"),
        (datetime.datetime(2024, 1, 2, 3, 4, 5, 6), "TIMESTAMP"),
        (datetime.datetime(2024, 1, 2, 3, 4, 5, tzinfo=UTC), "TIMESTAMP WITH TIME ZONE"),
        (datetime.timedelta(days=1, seconds=2, microseconds=3), "INTERVAL"),
        (uuid.UUID("12345678-1234-5678-1234-567812345678"), "UUID"),
        ([1, 2, None], "BIGINT[]"),
        ((1.5, 2), "DOUBLE[]"),
        ({"a": 1, "b": "x"}, "STRUCT(a BIGINT, b VARCHAR)"),
    ],
)
def test_parameter_types(con, value, sql_type):
    result, type_name = con.execute("SELECT ?, typeof(?)", [value, value]).fetchone()
    assert type_name == sql_type
    if isinstance(value, bytearray):
        value = bytes(value)
    if isinstance(value, tuple):
        value = [float(v) for v in value]
    assert result == value


def test_aware_datetime_is_its_instant(con):
    plus_two = datetime.timezone(datetime.timedelta(hours=2))
    value = datetime.datetime(2024, 1, 2, 5, 0, tzinfo=plus_two)
    assert con.execute("SELECT ?", [value]).fetchone()[0] == datetime.datetime(2024, 1, 2, 3, 0, tzinfo=UTC)


def test_decimal_too_wide_is_double(con):
    value = decimal.Decimal("1" * 40)
    assert con.execute("SELECT typeof(?)", [value]).fetchone() == ("DOUBLE",)


def test_parameters_in_table(con):
    con.execute("CREATE TABLE t (d DATE, ts TIMESTAMP, n DECIMAL(10,2), u UUID)")
    row = (
        datetime.date(2001, 2, 3),
        datetime.datetime(2001, 2, 3, 4, 5, 6),
        decimal.Decimal("12.34"),
        uuid.UUID(int=1),
    )
    con.execute("INSERT INTO t VALUES (?, ?, ?, ?)", row)
    assert con.execute("SELECT * FROM t").fetchone() == row
