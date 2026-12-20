# Python

The `pintaildb` package runs PintailDB inside your Python process: there is no server to start, and the database is
a file (or lives in memory). You import it as `pintaildb`. It follows the DB API 2.0 (PEP 249). Results come out as
Python tuples, pyarrow tables, or pandas or Polars dataframes, and you can query the dataframes in your program by
their variable names.

## Install

```bash
pip install pintaildb
```

There are wheels for Linux (x86_64 and aarch64, glibc 2.28 or later), macOS (Apple silicon and Intel) and Windows
(x64). Each works with every CPython from 3.9 on. The package needs nothing else. pyarrow, pandas and Polars are
optional: install the ones you use. Python functions in SQL need pyarrow.

On other platforms, pip builds the package from source. That needs a Rust toolchain (1.95 or later).

See also [Install](../getting-started/install.md).

## Connect and query

```python
import pintaildb

con = pintaildb.connect()                  # a database in memory, gone when the process ends
con = pintaildb.connect("sales.db")        # a database file, created if it isn't there
con = pintaildb.connect("sales.db", read_only=True)
con = pintaildb.connect(config={"threads": 4, "memory_limit": "2GB"})
```

A connection is also a cursor: `execute` returns the connection, so calls chain.

```python
con.execute("CREATE TABLE trips AS SELECT * FROM 'trips.parquet'")
con.execute("SELECT count(*) FROM trips").fetchone()          # (1048576,)
con.execute("SELECT * FROM trips LIMIT 3").fetchall()         # a list of tuples
con.execute("SELECT * FROM trips").fetchmany(100)
for row in con.execute("SELECT city, fare FROM trips"):
    ...
con.description                                               # names and types of the last result's columns
```

Parameters are `?` (with a sequence) or `$name` (with a mapping). They are sent as values, never pasted into the SQL:

```python
con.execute("SELECT * FROM trips WHERE city = ? AND fare > ?", ["Pune", 20.0])
con.execute("SELECT * FROM trips WHERE city = $city", {"city": "Pune"})
# prepared once, run for each row
con.executemany("INSERT INTO cities VALUES (?, ?)", [("Pune", 7), ("Delhi", 32)])
```

`con.close()` closes the connection. Use `with pintaildb.connect(...) as con:` to close it at the end of a block.

### The default connection

The module has functions with the same names as the connection's methods: `pintaildb.sql`, `pintaildb.execute`,
`pintaildb.fetchall`, `pintaildb.register`, `pintaildb.from_df`, `pintaildb.read_parquet`, `pintaildb.begin`, and so on. They
run on the connection you pass as `connection=`, or else on the module's default connection, a database in memory
opened the first time it is needed:

```python
pintaildb.execute("CREATE TABLE t AS SELECT * FROM range(10)")
pintaildb.sql("SELECT sum(range) FROM t").fetchall()                # [(45,)]
pintaildb.sql("SELECT 1", connection=con)                            # on `con` instead
pintaildb.filter(frame, "fare > 20")                                 # a relation over a DataFrame
pintaildb.default_connection()                                       # the same as pintaildb.connect(":default:")
pintaildb.set_default_connection(con)
```

Closing the default connection (`pintaildb.close()`) loses what its database held; the next call opens a new one.

### Big results

A result streams while its query runs. `execute` returns once the first rows are ready, and `fetchone`, `fetchmany`,
iteration and `fetch_record_batch` read the rest as the query produces them, so you can read through a result larger
than memory. The query waits when the reader falls behind, holding only a few chunks. An error the query hits later
is raised by the fetch that reaches it.

```python
con.execute("SELECT * FROM 'events/*.parquet'")
while rows := con.fetchmany(100_000):
    ...
```

A connection has one open result. Running another statement with `execute` drops the rows of the open result not
fetched yet and stops its query (a record batch reader over it then raises an error). Other uses of the connection,
such as `con.sql(...)` or a transaction call, read in the open result first, so you can still fetch it afterwards. To
read two results at once, use a cursor for each: `con.cursor()`.

`arrow()`, `df()`, `pl()` and `__arrow_c_stream__` build the whole result. So does a query with `$name` parameters.

### Types

| SQL | Python |
|---|---|
| BOOLEAN | `bool` |
| TINYINT … BIGINT, UTINYINT … UBIGINT, HUGEINT, UHUGEINT | `int` |
| FLOAT, DOUBLE | `float` |
| DECIMAL | `decimal.Decimal` |
| VARCHAR, ENUM | `str` |
| BLOB | `bytes` |
| DATE | `datetime.date` (`infinity` is `date.max`, `-infinity` is `date.min`) |
| TIME | `datetime.time` |
| TIMESTAMP (and `_S`, `_MS`, `_NS`) | `datetime.datetime`, naive; nanoseconds are cut to microseconds |
| TIMESTAMP WITH TIME ZONE | `datetime.datetime` in the session's `TimeZone` (`zoneinfo.ZoneInfo`) |
| INTERVAL | `datetime.timedelta` (a month is 30 days) |
| UUID | `uuid.UUID` |
| LIST, ARRAY | `list` |
| STRUCT, MAP | `dict` |
| UNION | the value of its member |
| NULL | `None` |

Every connection has time zone support loaded. `SET TimeZone = 'Asia/Kolkata'` sets the zone a connection reads and
shows times in (by default the machine's own zone; each cursor has its own setting), and `Calendar` sets the
calendar. A TIMESTAMP WITH TIME ZONE value comes to Python in the zone the statement ran in. Arrow, pandas and Polars
results still label those columns `UTC`: the instants are the same, shown in UTC.

The table is for `fetchone`, `fetchmany`, `fetchall` and iteration. In a pandas frame from `df()`, HUGEINT and
UHUGEINT columns are `float64`, with NaN for NULL, because NumPy has no 128-bit integer. This includes `sum()` of an
integer column, which is HUGEINT. A `float64` holds integers exactly up to 2^53 (about 9 × 10^15) and rounds larger
ones. For exact integers, cast in the query (`sum(amount)::BIGINT` gives `int64` if there are no NULLs), or use
`fetchall()`. DECIMAL columns are `float64` too, which doesn't hold every decimal exactly: for exact decimals use
`arrow()`, `pl()` or `fetchall()`. DATE columns are `datetime64[us]`. 128-bit integers and decimals inside a LIST or
STRUCT stay exact, as `decimal.Decimal` values.

`arrow()` and `pl()` give HUGEINT and UHUGEINT as a decimal with 38 digits and no fraction (`decimal128(38, 0)` and
`Decimal(38, 0)`). A UHUGEINT of 2^127 or more doesn't fit in it and comes out negative; read those with `fetchall()`.

Parameters go the other way. An `int` becomes BIGINT, or HUGEINT or UHUGEINT if it is too large. A `list` or `tuple`
becomes a LIST, and a `dict` becomes a STRUCT. An aware `datetime` becomes TIMESTAMP WITH TIME ZONE.

## Arrow, pandas and Polars

Any result can come out as Arrow or as a dataframe. It goes through Arrow, so the columns are not copied one value at
a time:

```python
con.execute("SELECT * FROM trips").arrow()          # pyarrow.Table
con.execute("SELECT * FROM trips").df()             # pandas.DataFrame
con.execute("SELECT * FROM trips").pl()             # polars.DataFrame
reader = con.execute("SELECT * FROM trips").fetch_record_batch(100_000)   # pyarrow.RecordBatchReader
```

`to_arrow_table(batch_size)` and `to_arrow_reader(batch_size)` are other names for `arrow()` and
`fetch_record_batch()`.

A connection or relation also has `__arrow_c_stream__`, the Arrow PyCapsule interface. Libraries that take Arrow
streams read it directly, for example `pyarrow.table(con.execute(...))` or `polars.DataFrame(rel)`.

Dataframes go in the other way, by name. When a query names a table the database doesn't have, PintailDB looks for a
Python variable of that name: a pandas or Polars DataFrame (or LazyFrame), a pyarrow Table, RecordBatch or
RecordBatchReader, or anything else with `__arrow_c_stream__` or `__arrow_c_array__`.

```python
import polars as pl

targets = pl.DataFrame({"city": ["Pune", "Delhi"], "target": [100, 300]})
con.execute("""
    SELECT city, count(*) AS trips, any_value(target) AS target
    FROM trips JOIN targets USING (city)
    GROUP BY city
""").pl()
```

To give an object a name that lasts, register it: `con.register("targets", targets)`. `con.unregister("targets")`
removes the name. Reading pandas needs pyarrow. A pyarrow dataset (`pyarrow.dataset.dataset(...)`) can be named
too.

An object is read when the query runs, a chunk at a time, and only the columns the query uses. The rows are not
copied into the database first, so a frame is never in memory twice. A pandas frame converts only those columns, a
Polars LazyFrame computes only those, and a dataset reads only those from its files. A pyarrow RecordBatchReader can
be read only once, as in pyarrow.

## Relations

To write queries as Polars does, with typed expressions (`col("price") * 2`), use a [frame](frames.md).

A relation is a query you build one step at a time. It runs only when you ask for its rows:

```python
rel = (
    con.table("trips")
    .filter("fare > 10")
    .aggregate("city, avg(fare) AS avg_fare, count(*) AS n", "city")
    .order("n DESC")
    .limit(5)
)
rel.show()                    # prints a table
rel.pl()                      # or fetchall(), arrow(), df(), ...
rel.sql_query()               # the SQL it runs
rel.explain()                 # its plan
```

| Start from | |
|---|---|
| `con.table(name)`, `con.view(name)` | a table or view |
| `con.sql(query, alias="name", params=...)` | a query (`None` for a statement without rows, which it runs); `alias` names it, `params` gives values for its parameters |
| `con.from_arrow(obj)`, `con.from_df(df)` | a Python object |
| `con.read_csv(path, **options)`, `con.read_parquet(...)`, `con.read_json(...)` | files; options as in the SQL functions, for example `header=True` |

`params` takes a sequence (`?`, `$1`) or a mapping (`$name`), as `execute` does. The values are converted when you
call `sql` and bound each time the relation's rows are read, so a read sees the table as it is then; the column
types come from the values. Relations built from it keep its values, and two relations with values can be combined
(`cross`, `union`, `join`, ...) when both use `?` or both use names that don't clash. You can't make a view from such
a relation, and a query can't name one yet.

```python
recent = con.sql("SELECT * FROM trips WHERE fare > ?", params=[20.0])
recent.filter("city = 'Pune'").fetchall()
pintaildb.query_df(frame, "f", "SELECT count(*) FROM f")       # a DataFrame named `f` in the query
```

The steps are `filter`, `project`/`select`, `aggregate`, `order`/`sort`, `limit`, `distinct`, `join` (`how` is
`inner`, `left`, `right`, `outer`, `semi` or `anti`; the condition is SQL, or a list of column names for `USING`),
`cross`, `union`, `except_`, `intersect` and `set_alias`. `rel.column_name` is a relation of that one column.

`fetchone` and `fetchmany(n)` read a relation's rows a few at a time, and `fetchall`, `df()` or `arrow()` take the
rest. The first read runs the whole query and keeps its rows (a relation doesn't stream as `execute` does), so add
`limit(n)` when you want only the first rows. When the rows run out, `fetchmany` gives `[]` and `fetchone` gives
`None` once, which ends a `while rows := rel.fetchmany(1000):` loop; the read after that runs the query again.

### Save and write relations

Save a relation with `rel.create("table")`, `rel.insert_into("table")` or `rel.create_view("name")`. Write it to a
file with `rel.write_csv(path, ...)` (or `rel.to_csv`) or `rel.write_parquet(path, ...)` (or `rel.to_parquet`); they
run `COPY ... TO`. The keyword arguments are:

- for CSV: `sep`, `na_rep`, `header`, `quotechar`, `escapechar`, `date_format`, `timestamp_format`, `quoting`
  (`"ALL"` or `csv.QUOTE_ALL`) and `encoding` (UTF-8 only);
- for Parquet: `field_ids`, `row_group_size`, `row_group_size_bytes`, `append`, `filename_pattern` and
  `file_size_bytes`;
- for both: `compression`, `partition_by` (a list of columns), `write_partition_columns`, `per_thread_output`,
  `use_tmp_file` and `overwrite` (`False` refuses to replace a file that is there).

```python
rel.write_parquet("trips.parquet", compression="zstd")
rel.write_csv("by_city", partition_by=["city"])
pintaildb.write_csv(frame, "frame.csv")                  # a DataFrame, on the default connection
```

### Relations in SQL

A query can name a relation, as it names a dataframe: `con.sql("SELECT * FROM rel JOIN other USING (id)")`. A
[frame](frames.md) can be named the same way. The relation's query is used in its place, with the Python objects it
read when it was made, so a name reused later (`rel = con.sql("SELECT ... FROM rel")`) still means what it meant
then. The relation must belong to the same database: made on `con` or on one of its cursors. A relation of another
database, or of a closed connection, raises `InvalidInputException`. A frame named on its own connection is made SQL
on another connection to the database, so it can't read that connection's temporary tables or uncommitted changes.

## Load data

Read a file with SQL (`FROM 'data/*.parquet'`) or with a relation (`con.read_parquet(...)`). For rows that are
already in Python, `append` adds a dataframe, an Arrow object or a list of tuples to a table. It is one bulk insert,
much faster than `executemany`:

```python
con.execute("CREATE TABLE cities (name VARCHAR, population INTEGER)")
con.append("cities", [("Pune", 7), ("Delhi", 32)])
con.append("cities", population_df, by_name=True)     # columns matched by name, not position
```

## Python functions in SQL

```python
def shout(s: str) -> str:
    return s.upper() + "!"

con.create_function("shout", shout)            # types from the annotations
con.execute("SELECT shout(city) FROM trips").fetchall()

con.create_function("half", lambda d: d / 2, ["DECIMAL(10,2)"], "DECIMAL(10,3)")   # or SQL type names
con.create_function("lengths", lambda xs: [len(x) for x in xs], [list[str]], list[int])
```

A `native` function (the default) is called once per row with Python values. With `type="arrow"`, the function is
called once per chunk of up to 2048 rows: it gets pyarrow arrays and returns one. That is much faster for anything
`pyarrow.compute` can do:

```python
import pyarrow.compute as pc
con.create_function("plus", lambda a, b: pc.add(a, b), [int, int], int, type="arrow")
```

Options:

- **`null_handling`**: by default, the function is skipped for NULL arguments and the result is NULL. Pass
  `"special"` to call it with `None`.
- **`exception_handling`**: by default, an exception fails the query with its message. Pass `"return_null"` to make
  the row NULL instead.
- **`side_effects=True`**: call the function for every row even when the arguments repeat, and never fold it into a
  constant.

A Python function holds Python's GIL while it runs, so Python functions don't run in parallel with each other. The
rest of the query does.

## Notebook

`con.notebook()` opens the [notebook](notebook.md), a page in your browser to write SQL in cells, on the connection's
database. It runs in the background, so your program goes on, and both see the same tables:

```python
con = pintaildb.connect("sales.db")
nb = con.notebook()                 # opens the browser
nb.url                              # the link, with its token
con.execute("""
    CREATE TABLE totals AS
    SELECT city, sum(fare) AS fare
    FROM trips
    GROUP BY city
""")                                # now in the notebook too
nb.stop()
```

`pintaildb.notebook(...)` opens the files itself, as `pintaildb notebook` does in a terminal:

```python
pintaildb.notebook("sales.db")                  # a database file
pintaildb.notebook("sales.db", "report.pnb")    # a database and a notebook
pintaildb.notebook("trips.parquet")             # a data file: in memory, with views over the file
pintaildb.notebook()                            # the default connection's database
```

| Argument | What it does |
|---|---|
| `dir` | the folder of notebooks to list and save to |
| `listen` | the address to listen on, as `"10.0.0.2"`, for other computers to open the notebook; only this one can without it. Nothing is encrypted: see [On an address of the server](notebook.md#on-an-address-of-the-server) |
| `port` | the port to listen on (default 8765; a free one when that is taken) |
| `open_browser` | `False`: don't open a browser; use `nb.url` |
| `read_only` | open the database file read-only (`pintaildb.notebook` only) |
| `no_stop` | `True`: the page can't stop the notebook, for one that others use too; your program still can |
| `stop_after` | stop the notebook when nobody has used it for this long, as `"45m"`, `"2h"` or `"1d"`; a query that runs, and changes not committed, keep it going |
| `connection` | the connection whose database to use (`pintaildb.notebook` only) |

The notebook stops with `nb.stop()`, with **Stop the notebook server…** in the page's **⋯** menu, at the end of a `with`
block, after the time given as `stop_after`, or when the program ends. Stopping it from the page leaves the program running. A script that should stay open
ends with `nb.wait()`, which returns when the notebook is stopped from the page or with Ctrl+C:

```python
pintaildb.notebook("sales.db").wait()
```

The notebook has connections of its own. Cells see the database's tables and views and the functions you made with
`create_function`, but not temporary tables, uncommitted changes, or dataframes by name. To use a dataframe in a cell,
make it a table first: `con.execute("CREATE TABLE sales AS SELECT * FROM df")`. The notebook keeps the database open
until it stops, also after `con.close()`.

From a terminal, `python -m pintaildb notebook [FILES]` is the same as `pintaildb notebook [FILES]`, with
[its options](notebook.md#options).

## Transactions

Each statement commits on its own, unless you open a transaction:

```python
con.begin()
con.execute("UPDATE accounts SET balance = balance - 10 WHERE id = 1")
con.execute("UPDATE accounts SET balance = balance + 10 WHERE id = 2")
con.commit()             # or con.rollback()
```

`BEGIN`, `COMMIT` and `ROLLBACK` in SQL do the same.

## Threads and stopping queries

A query releases the GIL while it runs, so other Python threads keep going. One connection runs one statement at a
time. For parallel queries, give each thread its own cursor: `con.cursor()` returns a new connection to the same
database.

Ctrl+C stops a running query: it raises `KeyboardInterrupt` within about 50 ms, and the connection stays usable.
From another thread, `con.interrupt()` stops the query running on `con`.

## Errors

Errors are the PEP 249 classes, with subclasses for each kind of engine error. All of them are subclasses of
`pintaildb.Error`:

```python
try:
    con.execute("SELECT * FROM no_such_table")
except pintaildb.CatalogException as e:      # a ProgrammingError
    print(e)
```

| Class | PEP 249 parent | When |
|---|---|---|
| `ParserException` | `ProgrammingError` | the SQL doesn't parse |
| `CatalogException` | `ProgrammingError` | a table, column or function doesn't exist |
| `BinderException` | `ProgrammingError` | a query that doesn't make sense, for example wrong types |
| `InvalidInputException` | `ProgrammingError` | bad arguments, or an exception in a Python function |
| `ConstraintException` | `IntegrityError` | a key or `NOT NULL` constraint is violated |
| `ConversionException`, `OutOfRangeException`, `DivideByZeroException` | `DataError` | a value that doesn't fit |
| `TransactionException`, `IOException`, `InterruptException`, `OutOfMemoryException` | `OperationalError` | the database couldn't do it |
| `ConnectionException` | `OperationalError` and `ProgrammingError` | the connection is closed |
| `NotImplementedException` | `NotSupportedError` | a feature PintailDB doesn't have yet |
| `InternalException` | `InternalError` | a bug in PintailDB: the statement fails, and the connection keeps working |

## Not there yet

- The type functions (`list_type`, ...) are not there yet.
- There is no appender object: use `con.append(table, data)` for bulk inserts.
- There is no `remove_function`.
- There is no progress bar.
- pandas input goes through pyarrow.
