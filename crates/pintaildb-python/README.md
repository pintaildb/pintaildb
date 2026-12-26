# pintaildb for Python

An analytical SQL database that runs inside your Python program. There is no server to start: install the package, and
query tables, dataframes and files with SQL.

## Install

```bash
pip install pintaildb
```

It works with Python 3.9 or later. pandas, Polars and pyarrow are optional. Reading pandas dataframes and calling
Python functions from SQL also need `pyarrow`.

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

Use the variable's name as the table name. `.df()` returns a pandas dataframe, `.pl()` a Polars one and `.arrow()` an
Arrow table:

```python
import pandas as pd

df = pd.DataFrame({"city": ["Pune", "Delhi", "Pune"], "amount": [10, 20, 30]})
con.execute("SELECT city, max(amount) AS largest FROM df GROUP BY city ORDER BY city").df()
```

### Query a file

```python
con.execute("COPY sales TO 'sales.parquet'")
con.execute("SELECT city, amount FROM 'sales.parquet' WHERE amount > 15 ORDER BY amount").fetchall()
# [('Delhi', 20), ('Pune', 30)]
```

### Build a query step by step

```python
totals = con.table("sales").aggregate("city, sum(amount) AS total", "city").order("total DESC")
totals.fetchall()
# [('Pune', 40), ('Delhi', 20)]
```

### Call a Python function from SQL

```python
def shout(s: str) -> str:
    return s.upper() + "!"

con.create_function("shout", shout)
con.execute("SELECT shout('hello')").fetchone()
# ('HELLO!',)
```

### Open the notebook

```python
nb = con.notebook()     # SQL cells, tables and charts in your browser
nb.stop()
```

## Build it from source

With Rust 1.95 or later, in a virtual environment:

```bash
cd crates/pintaildb-python
pip install maturin pytest
maturin develop --release
pytest
```

The notebook's page is included only if you built it first: see [`pintaildb-notebook`](../pintaildb-notebook/).

## Learn more

- [The Python guide](https://pintaildb.github.io/pintaildb/interfaces/python/)
- [`DESIGN.md`](DESIGN.md): how the package works, where to add things, and what each file does
