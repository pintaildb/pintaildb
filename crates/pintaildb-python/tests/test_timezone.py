"""ICU is loaded with every connection: the TimeZone setting, and TIMESTAMP WITH TIME ZONE values given in it."""

import datetime
import zoneinfo

import pintaildb

UTC = datetime.timezone.utc
INSTANT = datetime.datetime(2024, 1, 2, 3, 4, 5, tzinfo=UTC)


def test_time_zone_setting(con):
    con.execute("SET TimeZone = 'Asia/Kolkata'")
    assert con.execute("SELECT current_setting('TimeZone')").fetchone() == ("Asia/Kolkata",)
    con.execute("SET timezone = 'UTC'")
    assert con.execute("SELECT current_setting('timezone')").fetchone() == ("UTC",)
    assert con.execute("SELECT current_setting('Calendar')").fetchone() == ("gregorian",)


def test_values_come_in_the_session_zone(con):
    con.execute("SET TimeZone = 'Asia/Kolkata'")
    (value,) = con.execute("SELECT TIMESTAMPTZ '2024-01-02 03:04:05+00'").fetchone()
    assert value == INSTANT
    assert value.tzinfo == zoneinfo.ZoneInfo("Asia/Kolkata")
    assert (value.hour, value.minute) == (8, 34)
    # text without an offset is read in the session's zone
    (value,) = con.execute("SELECT TIMESTAMPTZ '2024-01-02 08:34:05'").fetchone()
    assert value == INSTANT


def test_the_zone_is_the_one_the_statement_ran_in(con):
    con.execute("SET TimeZone = 'America/New_York'")
    con.execute("SELECT TIMESTAMPTZ '2024-01-02 03:04:05+00' FROM range(3)")
    first = con.fetchone()[0]
    assert first.tzinfo == zoneinfo.ZoneInfo("America/New_York") and first.hour == 22
    rel = con.sql("SELECT TIMESTAMPTZ '2024-07-02 03:04:05+00' AS t")
    con.execute("SET TimeZone = 'Europe/Paris'")
    # a relation runs when its rows are asked for: now, in Paris
    assert rel.fetchone()[0].hour == 5


def test_default_zone_is_a_zone_python_knows(con):
    (name,) = con.execute("SELECT current_setting('TimeZone')").fetchone()
    (value,) = con.execute("SELECT TIMESTAMPTZ '2024-01-02 03:04:05+00'").fetchone()
    assert value == INSTANT and value.tzinfo == zoneinfo.ZoneInfo(name)


def test_each_cursor_has_its_own_zone(con):
    con.execute("SET TimeZone = 'Asia/Tokyo'")
    cursor = con.cursor()
    cursor.execute("SET TimeZone = 'UTC'")
    assert con.execute("SELECT current_setting('TimeZone')").fetchone() == ("Asia/Tokyo",)
    assert cursor.execute("SELECT current_setting('TimeZone')").fetchone() == ("UTC",)


def test_timestamps_without_zone_are_naive(con):
    con.execute("SET TimeZone = 'Asia/Tokyo'")
    assert con.execute("SELECT TIMESTAMP '2024-01-02 03:04:05'").fetchone() == (datetime.datetime(2024, 1, 2, 3, 4, 5),)


def test_config_sets_the_zone():
    con = pintaildb.connect(config={"TimeZone": "Asia/Kolkata"})
    assert con.execute("SELECT current_setting('TimeZone')").fetchone() == ("Asia/Kolkata",)
