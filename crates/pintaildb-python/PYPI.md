# PintailDB for Python

**[Website](https://pintaildb.github.io/pintaildb/)** |
**[GitHub](https://github.com/pintaildb/pintaildb)** |
**[crates.io](https://crates.io/crates/pintaildb)** |
**[PyPI](https://pypi.org/project/pintaildb/)** |
**[Docker Hub](https://hub.docker.com/r/pintaildb/pintaildb-server)** |
**[Python docs](https://pintaildb.github.io/pintaildb/interfaces/python/)** |
**[Rust API docs](https://docs.rs/pintaildb)** |
**[Release notes](https://pintaildb.github.io/pintaildb/more/release-notes.html)**

PintailDB is a fast analytical SQL database written in Rust. It runs inside your Python program, so there is no
server to start: install the package and query your dataframes and files with SQL. Work fully in memory, or save
your data to a single file.

## Features

- **Dataframes as tables:** query pandas, Polars and Arrow data by its variable name.
- **Files in place:** read and write Parquet, CSV, JSON and Excel files without loading them into a database first.
- **Remote files:** read over HTTPS and from S3, Google Cloud Storage and Azure Blob Storage.
- **Results your way:** Python values, pandas or Polars dataframes, or Arrow tables.
- **A notebook in the browser:** write SQL in cells and see each result as a table or a chart.
- **In memory or on disk:** `connect()` keeps everything in memory, and `connect("shop.db")` saves it to one file,
  with transactions.
- **Built for analytics:** columnar storage, queries on all CPU cores, and spilling to disk when data outgrows
  memory.

## Install

```bash
pip install pintaildb
```

The package needs nothing else. pandas, Polars and pyarrow are optional. Using pandas dataframes or calling Python
functions from SQL also needs pyarrow:

```bash
pip install pintaildb pandas pyarrow
```

## Quick start

```python
import pintaildb

con = pintaildb.connect("shop.db")      # or pintaildb.connect() for a database in memory
con.execute("CREATE OR REPLACE TABLE sales (city VARCHAR, amount INTEGER)")
con.execute("INSERT INTO sales VALUES ('Pune', 10), ('Delhi', 20), ('Pune', 30)")

con.execute("SELECT sum(amount) FROM sales WHERE city = ?", ["Pune"]).fetchone()
# (40,)
```

The connection follows the Python DB API 2.0 (PEP 249).

## Examples

### Query a dataframe

Use the variable's name as the table name:

```python
import pandas as pd

df = pd.DataFrame({"city": ["Pune", "Delhi", "Pune"], "amount": [10, 20, 30]})

con.execute("""
    SELECT city, max(amount) AS largest
    FROM df
    GROUP BY city
    ORDER BY city
""").df()
#     city  largest
# 0  Delhi       20
# 1   Pune       30
```

`.df()` returns a pandas dataframe, `.pl()` a Polars one and `.arrow()` an Arrow table.

### Query a file

```python
con.execute("COPY sales TO 'sales.parquet'")

con.execute("""
    SELECT city, amount
    FROM 'sales.parquet'
    WHERE amount > 15
    ORDER BY amount
""").fetchall()
# [('Delhi', 20), ('Pune', 30)]
```

CSV and JSON files work the same way, and so do patterns such as `'data/*.parquet'`.

### Build a query step by step

```python
totals = (
    con.table("sales")
    .filter("amount > 5")
    .aggregate("city, sum(amount) AS total", "city")
    .order("total DESC")
)
totals.fetchall()
# [('Pune', 40), ('Delhi', 20)]
```

The query runs only when you ask for its rows.

### Call a Python function from SQL

```python
def shout(s: str) -> str:
    return s.upper() + "!"

con.create_function("shout", shout)
con.execute("SELECT shout('hello')").fetchone()
# ('HELLO!',)
```

### Open a notebook

```python
nb = con.notebook()     # SQL cells, tables and charts in your browser, on this connection's database
nb.stop()
```

From a terminal, `python -m pintaildb notebook shop.db` opens a database file.

## Supported platforms

Python 3.9 or later (CPython), with ready-built wheels for:

| System | Processors |
|---|---|
| macOS | Apple silicon, Intel |
| Linux (glibc 2.28 or later) | x86-64, ARM64 |
| Windows | x64 |

On other platforms, pip builds the package from source, which needs a Rust toolchain.

## Project status

PintailDB is in beta, and its 0.x versions may still change. The manual lists
[what the Python package doesn't have yet](https://pintaildb.github.io/pintaildb/interfaces/python/#not-there-yet).

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Python guide](https://pintaildb.github.io/pintaildb/interfaces/python/)
- [PintailDB manual](https://pintaildb.github.io/pintaildb/)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)
- [Changelog](https://github.com/pintaildb/pintaildb/blob/main/CHANGELOG.md)

PintailDB is released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
