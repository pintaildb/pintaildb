"""A write-ahead log with a part that can't be read: a RuntimeWarning, once."""

import pathlib
import warnings

import pytest

import pintaildb

FIXTURES = pathlib.Path(__file__).parents[2] / "pintaildb/tests/fixtures/damaged_log"


@pytest.fixture
def damaged(tmp_path):
    """A database with 10 rows in its log, each of a commit, of which that of the fourth can't be read."""
    log = bytearray((FIXTURES / "v033.db.wal").read_bytes())
    end = -1
    for _ in range(4):
        end = log.index((5).to_bytes(8, "little"), end + 1)
    log[end : end + 8] = b"\xff" * 8
    path = tmp_path / "shop.db"
    path.write_bytes((FIXTURES / "v033.db").read_bytes())
    (tmp_path / "shop.db.wal").write_bytes(log)
    return path


def count(con, table):
    return con.execute(f"SELECT count(*) FROM {table}").fetchone()[0]


def test_connect_warns(damaged):
    with pytest.warns(RuntimeWarning, match="Part of the write-ahead log .* could not be read") as found:
        con = pintaildb.connect(str(damaged))
    assert len(found) == 1
    assert (damaged.parent / "shop.db.wal.damaged").exists()
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        assert count(con, "t") == 3
        con.close()
        with pintaildb.connect(str(damaged)) as again:
            assert count(again, "t") == 3


@pytest.mark.parametrize("run", ["execute", "sql"])
def test_attach_warns(con, damaged, run):
    with pytest.warns(RuntimeWarning, match="could not be read"):
        getattr(con, run)(f"ATTACH '{damaged}' AS s")
    assert count(con, "s.t") == 3
