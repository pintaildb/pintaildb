#!/usr/bin/env python3
"""Makes the SQLite databases that tests/sqlite.rs reads, in this folder, with Python's SQLite."""

import os
import shutil
import sqlite3

os.chdir(os.path.dirname(os.path.abspath(__file__)))
for name in os.listdir("."):
    if ".db" in name:
        os.remove(name)


def create(name, script, **more):
    con = sqlite3.connect(name, isolation_level=None)
    con.executescript(script)
    for sql, rows in more.get("rows", []):
        con.execute("BEGIN")
        con.executemany(sql, rows)
        con.execute("COMMIT")
    return con


widths = [sign * (1 << bits) + extra for bits in (7, 15, 23, 31, 47) for sign in (1, -1) for extra in (-1, 0, 1)]
create(
    "types.db",
    """
    CREATE TABLE kinds(id INTEGER PRIMARY KEY, i INT, r REAL, t TEXT, b BLOB, n NUMERIC(10, 2), yes BOOLEAN,
                       d DATE, ts DATETIME, bare);
    INSERT INTO kinds VALUES
      (-5, -9223372036854775808, 1.5, 'héllo', x'00ff', 12.25, 1, '2024-02-29', '2024-02-29 13:14:15.5', 7),
      (1, 0, 3, '', x'', 3, 0, '1969-12-31', '1969-12-31', 'text'),
      (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
      (300, 9223372036854775807, -1e100, 'it''s', x'41', -1, TRUE, '0001-01-01', '2024-01-01T00:00:00', 1.5);
    CREATE TABLE widths(v INTEGER, expected TEXT);
    CREATE TABLE grown(a INTEGER PRIMARY KEY);
    INSERT INTO grown VALUES (1);
    ALTER TABLE grown ADD COLUMN i INTEGER DEFAULT '5';
    ALTER TABLE grown ADD COLUMN t TEXT NOT NULL DEFAULT 'x y';
    ALTER TABLE grown ADD COLUMN n INT;
    ALTER TABLE grown ADD COLUMN r REAL DEFAULT 2;
    INSERT INTO grown VALUES (2, 6, 'new', 1, 0.5);
    CREATE TABLE generated(a INT, twice INT AS (a * 2), three INT AS (a * 3) STORED, z TEXT);
    INSERT INTO generated VALUES (2, 'end');
    CREATE TABLE "odd ""name""'s"(a INT);
    INSERT INTO "odd ""name""'s" VALUES (1);
    CREATE TABLE loose(i INTEGER, d DATE, t TEXT, ts TIMESTAMP);
    INSERT INTO loose VALUES (1, 1700000000, x'ff00', 'not a time'), ('abc', '2024-01-01', 'x', '2024-01-01');
    CREATE VIEW a_view AS SELECT 1;
    CREATE INDEX an_index ON kinds(t);
    """,
    rows=[("INSERT INTO widths VALUES (?, ?)", [(v, str(v)) for v in widths])],
).close()

create(
    "large.db",
    """
    CREATE TABLE numbers(i INTEGER PRIMARY KEY, k INT, t TEXT);
    CREATE TABLE long_values(id INTEGER PRIMARY KEY, long TEXT, after TEXT);
    CREATE TABLE keyed(v INT, name TEXT, k INT, PRIMARY KEY (name, k)) WITHOUT ROWID;
    """,
    rows=[
        ("INSERT INTO numbers VALUES (?, ?, ?)", [(i, i * 7 % 1000, f"row {i}") for i in range(1, 20001)]),
        ("INSERT INTO long_values VALUES (?, ?, ?)", [(i, chr(96 + i) * (i * 5000), f"after {i}") for i in (1, 2, 3)]),
        ("INSERT INTO keyed VALUES (?, ?, ?)", [(k * 2, f"key {k}", k) for k in range(5000)]),
    ],
).close()

for encoding in ("le", "be"):
    create(
        f"utf16{encoding}.db",
        f"""
        PRAGMA encoding = 'UTF-16{encoding}';
        CREATE TABLE täble(a INT, t TEXT);
        INSERT INTO täble VALUES (1, 'grüße 🦆');
        ALTER TABLE täble ADD COLUMN d TEXT DEFAULT 'dflt';
        """,
    ).close()

# copied while the connection is open, as closing it would empty the log
con = create(
    "wal-made.db",
    """
    PRAGMA journal_mode = WAL;
    PRAGMA wal_autocheckpoint = 0;
    CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);
    INSERT INTO t VALUES (1, 'old'), (2, 'old');
    PRAGMA wal_checkpoint(TRUNCATE);
    INSERT INTO t VALUES (3, 'in the log');
    UPDATE t SET b = 'changed' WHERE a = 1;
    CREATE TABLE later(x TEXT);
    """,
    rows=[("INSERT INTO later VALUES (?)", [("x" * 50,)] * 1000)],
)
# a small cache writes the pages of a transaction into the log before its commit
con.execute("PRAGMA cache_size = 1")
con.execute("BEGIN")
con.execute("DELETE FROM t")
con.executemany("INSERT INTO later VALUES (?)", [("y" * 50,)] * 2000)
shutil.copy("wal-made.db", "wal.db")
shutil.copy("wal-made.db-wal", "wal.db-wal")
con.close()
for name in os.listdir("."):
    if name.startswith("wal-made"):
        os.remove(name)
