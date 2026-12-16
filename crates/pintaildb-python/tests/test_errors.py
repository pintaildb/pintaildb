"""Engine errors raise the exception of their kind."""

import pytest

import pintaildb


@pytest.mark.parametrize(
    "sql, exception",
    [
        ("SELECT * FROM no_such_table", pintaildb.CatalogException),
        ("SELECT no_such_column", pintaildb.BinderException),
        ("SELEC 1", pintaildb.ParserException),
        ("SELECT 'abc'::INTEGER", pintaildb.ConversionException),
        ("SELECT 300::TINYINT", pintaildb.ConversionException),
    ],
)
def test_error_kinds(con, sql, exception):
    with pytest.raises(exception):
        con.execute(sql)


def test_constraint(con):
    con.execute("CREATE TABLE t (i INT PRIMARY KEY)")
    con.execute("INSERT INTO t VALUES (1)")
    with pytest.raises(pintaildb.ConstraintException) as info:
        con.execute("INSERT INTO t VALUES (1)")
    assert isinstance(info.value, pintaildb.IntegrityError)


def test_message_points_at_query(con):
    with pytest.raises(pintaildb.CatalogException) as info:
        con.execute("SELECT * FROM no_such_table")
    message = str(info.value)
    assert "no_such_table" in message
    assert "LINE 1" in message


def test_error_clears_result(con):
    con.execute("SELECT 1")
    with pytest.raises(pintaildb.Error):
        con.execute("SELECT * FROM no_such_table")
    with pytest.raises(pintaildb.ProgrammingError):
        con.fetchall()


def test_unsupported_parameter(con):
    with pytest.raises(pintaildb.NotSupportedError):
        con.execute("SELECT ?", [object()])


def test_connection_usable_after_error(con):
    with pytest.raises(pintaildb.Error):
        con.execute("SELECT * FROM no_such_table")
    assert con.execute("SELECT 1").fetchone() == (1,)


def test_exceptions_exported():
    import pintaildb.exceptions

    for name in pintaildb.exceptions.__all__:
        assert name in pintaildb.__all__
        assert getattr(pintaildb, name) is getattr(pintaildb.exceptions, name)
    classes = {n for n, v in vars(pintaildb.exceptions).items() if isinstance(v, type) and issubclass(v, Exception)}
    assert classes == set(pintaildb.exceptions.__all__)
