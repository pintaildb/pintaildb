"""Relation.write_csv / to_csv and write_parquet / to_parquet: a relation written to a file with COPY."""

import csv
import pathlib

import pyarrow.parquet as pq
import pytest

import pintaildb


@pytest.fixture
def rel(con):
    return con.sql("SELECT range AS i, 'v' || range AS s FROM range(3)")


def test_write_csv(con, rel, tmp_path: pathlib.Path):
    path = tmp_path / "out.csv"
    rel.write_csv(str(path))
    assert path.read_text().splitlines() == ["i,s", "0,v0", "1,v1", "2,v2"]
    assert con.read_csv(str(path)).fetchall() == [(0, "v0"), (1, "v1"), (2, "v2")]


def test_to_csv_options(rel, tmp_path: pathlib.Path):
    path = tmp_path / "out.csv"
    rel.to_csv(path, sep=";", header=False, quoting="ALL")
    assert path.read_text().splitlines() == ['"0";"v0"', '"1";"v1"', '"2";"v2"']
    rel.to_csv(path, quoting=csv.QUOTE_ALL, na_rep="-", overwrite=True)
    assert path.read_text().splitlines()[0] == '"i","s"'


def test_csv_null_and_escape(con, tmp_path: pathlib.Path):
    path = tmp_path / "nulls.csv"
    con.sql("SELECT NULL AS a, 'x' AS b").write_csv(str(path), na_rep="NA")
    assert path.read_text().splitlines() == ["a,b", "NA,x"]


def test_csv_compression(con, rel, tmp_path: pathlib.Path):
    path = tmp_path / "out.csv.gz"
    rel.write_csv(str(path), compression="gzip")
    assert path.read_bytes()[:2] == b"\x1f\x8b"
    assert con.read_csv(str(path)).fetchall() == [(0, "v0"), (1, "v1"), (2, "v2")]


def test_write_parquet(con, rel, tmp_path: pathlib.Path):
    path = tmp_path / "out.parquet"
    rel.write_parquet(str(path), compression="zstd", row_group_size=2)
    table = pq.read_table(path)
    assert table.column("i").to_pylist() == [0, 1, 2]
    assert pq.ParquetFile(path).metadata.row_group(0).column(0).compression == "ZSTD"
    assert con.read_parquet(str(path)).aggregate("sum(i)").fetchall() == [(3,)]


def test_to_parquet_field_ids(rel, tmp_path: pathlib.Path):
    path = tmp_path / "ids.parquet"
    rel.to_parquet(str(path), field_ids={"i": 7, "s": 9})
    schema = pq.read_schema(path)
    assert schema.field("i").metadata[b"PARQUET:field_id"] == b"7"


def test_partitioned(con, tmp_path: pathlib.Path):
    rel = con.sql("SELECT range % 2 AS part, range AS v FROM range(6)")
    rel.write_parquet(str(tmp_path / "parts"), partition_by=["part"])
    assert sorted(p.name for p in (tmp_path / "parts").iterdir()) == ["part=0", "part=1"]
    rel.write_csv(str(tmp_path / "csvparts"), partition_by=["part"], write_partition_columns=True)
    assert len(list((tmp_path / "csvparts").iterdir())) == 2


def test_overwrite_false_refuses_an_existing_file(rel, tmp_path: pathlib.Path):
    path = tmp_path / "out.csv"
    rel.write_csv(str(path))
    with pytest.raises(pintaildb.IOException, match="it exists! Pass overwrite=True"):
        rel.write_csv(str(path), overwrite=False)
    rel.write_csv(str(path), overwrite=True)


def test_wrong_option_types(rel, tmp_path: pathlib.Path):
    path = str(tmp_path / "out.csv")
    with pytest.raises(pintaildb.InvalidInputException, match="to_csv only accepts 'sep' as a string"):
        rel.write_csv(path, sep=1)
    with pytest.raises(pintaildb.InvalidInputException, match="to_csv only accepts 'header' as a boolean"):
        rel.write_csv(path, header="yes")
    with pytest.raises(pintaildb.InvalidInputException, match="supported options are ALL or FORCE"):
        rel.write_csv(path, quoting="minimal")
    with pytest.raises(pintaildb.InvalidInputException, match="Only csv.QUOTE_ALL"):
        rel.write_csv(path, quoting=csv.QUOTE_MINIMAL)
    with pytest.raises(pintaildb.InvalidInputException, match="only supported encoding option is 'UTF8"):
        rel.write_csv(path, encoding="latin-1")
    with pytest.raises(pintaildb.InvalidInputException, match="'partition_by' as a list of strings"):
        rel.write_csv(path, partition_by="i")
    with pytest.raises(pintaildb.InvalidInputException, match="'row_group_size' as an integer"):
        rel.write_parquet(path, row_group_size="big")
    with pytest.raises(pintaildb.InvalidInputException, match="'field_ids' as a dictionary or 'auto'"):
        rel.write_parquet(path, field_ids=3)
    with pytest.raises(TypeError, match="unexpected keyword argument 'nope'"):
        rel.write_csv(path, nope=True)


def test_module_write_csv(tmp_path: pathlib.Path):
    pd = pytest.importorskip("pandas")
    path = tmp_path / "frame.csv"
    pintaildb.write_csv(pd.DataFrame({"a": [1, 2]}), str(path))
    assert path.read_text().splitlines() == ["a", "1", "2"]


def test_closed_connection_raises_connection_exception():
    con = pintaildb.connect()
    con.close()
    with pytest.raises(pintaildb.ConnectionException, match="Connection already closed"):
        con.execute("SELECT 1")
    # PEP 249's class for it still catches it
    with pytest.raises(pintaildb.ProgrammingError):
        con.execute("SELECT 1")
    assert issubclass(pintaildb.ConnectionException, pintaildb.OperationalError)
