# Appending data to a table

`con.append(table, data, by_name=False)` adds rows from Python to an existing table. It has two paths: data that can
be read as Arrow (pandas, Polars, pyarrow, ...) becomes an `INSERT INTO table SELECT * FROM appended_data` whose
`appended_data` is the data itself, handed straight to the engine; a plain list of row tuples goes through a row
appender instead. Both return the connection, so calls can be chained.

## Step 1: Pick a path

[`append` in lib.rs](../../crates/pintaildb-python/src/lib.rs) first asks `arrow_io::readable(data)`
([arrow_io.rs](../../crates/pintaildb-python/src/arrow_io.rs)), which uses `kind` in
[scan.rs](../../crates/pintaildb-python/src/scan.rs). Data is "readable as Arrow" when it is:

- a pandas `DataFrame` or a Polars `LazyFrame` (checked by class name),
- a pyarrow object with `scanner` and `schema` attributes (a pyarrow dataset),
- or anything with `__arrow_c_stream__` or `__arrow_c_array__` (pyarrow `Table`, `RecordBatch`,
  `RecordBatchReader`, Polars `DataFrame`, ...). This is the Arrow PyCapsule interface: a standard way for Python
  libraries to hand over Arrow data without copying.

Anything else is treated as an iterable of rows.

| Data | Path | `by_name` |
|---|---|---|
| pandas / Polars / pyarrow | Arrow (Steps 2–4) | allowed |
| list (or other iterable) of tuples | row appender (Step 5) | refused |

```python
con.execute("CREATE TABLE t(id INTEGER, name VARCHAR, score DOUBLE DEFAULT 1.5)")
con.append("t", pd.DataFrame({"id": [1, 2], "name": ["a", "b"], "score": [9.0, np.nan]}))
con.append("t", pa.table({"id": [5], "name": ["e"], "score": [0.5]}))
con.append("t", [(6, "f", 2.0), (7, None, None)])
con.sql("FROM t").fetchall()
# [(1, 'a', 9.0), (2, 'b', None), (5, 'e', 0.5), (6, 'f', 2.0), (7, None, None)]
```

A pandas `NaN` in a float column arrives as SQL `NULL`.

## Step 2 (Arrow path): Read all the data into memory

`arrow_io::read` collects every record batch before anything is sent to the engine:

- a Polars `LazyFrame` is `.collect()`ed first;
- a pandas `DataFrame` without `__arrow_c_stream__` is converted with `pyarrow.Table.from_pandas(df, preserve_index=False)`;
  one that has it (pandas 3.x does) is read through that method instead;
- everything else is read through the PyCapsule stream.

Then `arrow_io::rows` maps each Arrow field type to a SQL type and turns the batches into the engine's column chunks
(`DataChunk`s). The whole input is in memory at once; there is no streaming into the table.

A `RecordBatchReader` is used up by the first `append`; appending it again inserts nothing and raises nothing.

## Step 3 (Arrow path): Build the INSERT

The SQL is built by string formatting:

```sql
INSERT INTO <table_name> SELECT * FROM appended_data            -- by_name=False
INSERT INTO <table_name> BY NAME SELECT * FROM appended_data    -- by_name=True
```

`<table_name>` is pasted in **as written, not quoted**. So `s.t` is schema `s`, table `t`, and names are
case-insensitive (`S.T` works), but a name with a space needs your own quotes (see Gotchas).

The SQL and the chunks go to `Connection::append_query` ([pintaildb lib.rs](../../crates/pintaildb/src/lib.rs),
implemented in [pintaildb-database lib.rs](../../crates/pintaildb-database/src/lib.rs)). It parks the chunks on the
connection under the name `appended_data`, then runs the statement. While parsing, `add_appended_cte` adds a
non-materialized CTE (a `WITH` entry) to the INSERT:

```sql
WITH appended_data AS (SELECT * FROM __internal_appender_chunks())
INSERT INTO <table_name> SELECT * FROM appended_data
```

`__internal_appender_chunks()` is a table function that reads the parked chunks. Because it is a CTE, it wins over
any real table called `appended_data` and over a Python variable of that name. After the statement, the chunks are
dropped from the connection whether it worked or not.

## Step 4 (Arrow path): The engine binds and runs a normal INSERT

From here it is an ordinary `INSERT ... SELECT`, so the ordinary rules apply:

**Without `by_name`, columns go by position.** The count must match the table:

```python
con.append("t", pd.DataFrame({"name": ["c"], "id": [3]}))
# BinderException: Binder Error: table "t" has 3 columns but 2 values were supplied
```

Column names are ignored, so a frame in the wrong order is cast into the wrong columns:

```python
con.append("t", pd.DataFrame({"name": ["d"], "id": ["4"], "score": [1]}))
# ConversionException: Conversion Error: Could not convert string 'd' to INT32 when casting from source column name
```

**With `by_name=True`, columns are matched by name** (case-insensitive). Table columns the data does not have get
their `DEFAULT` (or NULL); a data column the table does not have is an error:

```python
con.append("t", pd.DataFrame({"NAME": ["a"], "Id": [1]}), by_name=True)
# row: (1, 'a', 1.5)     -- score took its DEFAULT 1.5
con.append("t", pd.DataFrame({"id": [1], "extra": [2]}), by_name=True)
# BinderException: Binder Error: Table "t" does not have a column with name "extra"
```

**Values are cast to the table's types** as `INSERT` casts them: `123` into `VARCHAR` gives `'123'`, `"2.5"` into
`DOUBLE` gives `2.5`, and an out-of-range value fails:

```python
con.append("t", pd.DataFrame({"id": [2**40], "name": ["a"], "score": [1.0]}))
# ConversionException: Conversion Error: Type INT64 with value 1099511627776 can't be cast because the value is
# out of range for the destination type INT32 when casting from source column id
```

**It is one statement, so it is all or nothing.** A constraint failure anywhere leaves the table unchanged:

```python
con.execute("CREATE TABLE k(i INT PRIMARY KEY, s VARCHAR)")   # holds 4 rows
con.append("k", pd.DataFrame({"i": [100, 101, 1], "s": ["x", "y", "dup"]}))
# ConstraintException: Constraint Error: Duplicate key "i: 1" violates primary key constraint.
con.sql("SELECT count(*) FROM k").fetchall()   # [(4,)]
```

It runs inside the current transaction; `con.begin()` / `con.rollback()` undoes it. Without one it autocommits.

## Step 5 (rows path): Convert each value, then flush through an Appender

For a list of tuples, `by_name=True` is refused at once:

```python
con.append("t", [(9, "h", 1.0)], by_name=True)
# NotSupportedError: by_name needs data that can be read as Arrow, not rows
```

Otherwise:

1. Every value of every row is turned into an engine `Value` with `params::to_value`
   ([params.rs](../../crates/pintaildb-python/src/params.rs)), the same conversion used for query parameters. This
   happens for all rows, in Python, before the engine is called.
2. The table name is split on the first `.`: `s.t` opens `appender_in(Some("s"), "t")`, a plain name opens
   `appender("t")` ([pintaildb lib.rs](../../crates/pintaildb/src/lib.rs)). Opening it looks up the table's columns,
   so a missing table fails here: `CatalogException: Catalog Error: Table "nosuch" could not be found`.
3. `Appender::append_row` casts each value to its column's type (`Could not convert 'x' to INTEGER` on failure) and
   checks the row has exactly one value per column
   (`InvalidInputException: Invalid Input Error: Call to EndRow before all columns have been appended to!`).
   A row with too many values gives `Too many appends for chunk!`.
4. Every 204,800 rows, and once more at the end, `flush` packs the rows into chunks of 2048 and calls
   `ClientContext::append`, which builds and runs the same kind of `INSERT ... FROM
   __pintaildb_internal_appended_data` statement as Step 3, naming the table fully (`catalog.schema.table`).

The rows path always fills every column by position; there is no default-filling.

It is much slower than the Arrow path because every value is converted one at a time. Appending 1,000,000 rows of
`(BIGINT, VARCHAR)`:

| Data | Time |
|---|---|
| pandas DataFrame | 0.03 s |
| list of tuples | 0.31 s |

## Gotchas

**1. A pandas index that is not the default goes in as an extra column.** pandas 3.1 DataFrames have
`__arrow_c_stream__`, so `from_pandas(preserve_index=False)` is skipped, and the stream includes the index as
`__index_level_0__`. If the frame has one column fewer than the table, the index silently fills the last column:

```python
con.execute("CREATE TABLE t(id INTEGER, name VARCHAR, score DOUBLE DEFAULT 1.5)")
di = pd.DataFrame({"id": [1], "name": ["a"]}, index=[10])
con.append("t", di)
con.sql("FROM t").fetchall()
# [(1, 'a', 10.0)]      -- score is the index value 10
```

With a full frame it fails instead:

```python
con.append("t", pd.DataFrame({"id": [1], "name": ["a"], "score": [9.0]}, index=[10]))
# BinderException: Binder Error: table "t" has 3 columns but 4 values were supplied
con.append("t", pd.DataFrame({"id": [1], "name": ["a"], "score": [9.0]}, index=[10]), by_name=True)
# BinderException: Binder Error: Table "t" does not have a column with name "__index_level_0__"
```

A default `RangeIndex` is not included. Querying the same frame with `con.sql("FROM df")` drops the index, so the
two paths disagree. Workaround: `df.reset_index(drop=True)`.

**2. The table name is quoted differently on the two paths.**

| `table_name` | DataFrame | list of tuples |
|---|---|---|
| `'s.t'` | ok | ok |
| `'S.T'` | ok | ok |
| `'My Table'` | `ParserException: syntax error at or near "SELECT"` | ok |
| `'"My Table"'` | ok | `CatalogException: Table ""My Table"" could not be found` |

On the Arrow path the name is raw SQL text, so whatever is in it becomes part of the statement.

**3. The rows path is not atomic past 204,800 rows.** Each flush is its own statement, so with autocommit the
earlier batches stay when a later one fails:

```python
con.execute("CREATE TABLE k(i INT PRIMARY KEY)")
con.append("k", [(i,) for i in range(300000)] + [(5,)])
# ConstraintException: Constraint Error: Duplicate key "i: 5" violates primary key constraint.
con.sql("SELECT count(*) FROM k").fetchall()   # [(204800,)]
```

Wrap the call in `con.begin()` ... `con.commit()` to make it all or nothing.

**4. An all-`None` pandas column cannot be appended.** Arrow gives such a column the `null` type, which is not read
yet. Also true for an empty `object` column:

```python
con.execute("CREATE TABLE k(i INT, s VARCHAR)")
con.append("k", pd.DataFrame({"i": [1], "s": [None]}))
# NotImplementedException: Not implemented Error: Unsupported Internal Arrow Type: Null can not be read yet
```

`con.sql("SELECT * FROM df")` over the same frame fails the same way. A typed empty frame
(`pd.Series([], dtype="str")`) works.

**5. A pyarrow dataset passes the first check but cannot be read.** `kind` accepts it, but `arrow_io::read` needs
the PyCapsule interface, which a dataset does not have:

```python
con.append("k", pyarrow.dataset.dataset("ds_dir"))
# ValueError: Expected object with __arrow_c_array__ or __arrow_c_stream__ method
```

Use `dataset.to_table()` first.

## In short

| | Arrow data (pandas, Polars, pyarrow) | List of tuples |
|---|---|---|
| SQL | `INSERT INTO name [BY NAME] SELECT * FROM appended_data` | `INSERT INTO catalog.schema.table FROM ...` per flush |
| Table name | pasted raw | split on `.`, looked up as given |
| Column match | by position, or by name with `by_name=True` | by position only |
| Missing columns | DEFAULT with `by_name=True`; else an error | always an error |
| Casting | by the INSERT, per column | per value, in the Appender |
| Atomic | yes (one statement) | per 204,800 rows |
| Speed (1M rows) | 0.03 s | 0.31 s |
