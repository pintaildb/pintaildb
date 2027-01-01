"""A SQLite database that sqlite3 and pintaildb read in one process."""

import sqlite3
import subprocess
import sys

import pintaildb
import pytest

OTHER = """
import sqlite3, sys
con = sqlite3.connect(sys.argv[1], timeout=0, isolation_level=None)
try:
    con.execute("BEGIN IMMEDIATE")
    print("got the lock")
except sqlite3.OperationalError as error:
    print(error)
"""


@pytest.mark.skipif(sys.platform == "win32", reason="Windows keeps locks when a file is closed")
def test_transaction_of_sqlite_keeps_its_lock(tmp_path):
    path = str(tmp_path / "app.db")
    writer = sqlite3.connect(path, isolation_level=None)
    writer.execute("CREATE TABLE t(a INTEGER)")
    writer.execute("INSERT INTO t VALUES (1)")
    writer.execute("BEGIN IMMEDIATE")
    writer.execute("INSERT INTO t VALUES (2)")

    def other():
        run = subprocess.run([sys.executable, "-c", OTHER, path], capture_output=True, text=True, check=True)
        return run.stdout.strip()

    assert other() == "database is locked"
    with pintaildb.connect() as con:
        assert con.execute(f"SELECT count(*) FROM sqlite_scan('{path}', 't')").fetchall() == [(1,)]
        con.execute(f"ATTACH '{path}' AS app")
        assert con.execute("SELECT count(*) FROM app.t").fetchall() == [(1,)]
        con.execute("DETACH app")
    pintaildb.connect(path).close()
    assert other() == "database is locked"
    writer.execute("COMMIT")
    assert other() == "got the lock"
    writer.close()
