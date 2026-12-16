# The default connection and the module-level functions

`pintaildb.sql(...)`, `pintaildb.execute(...)` and the other functions on the module are thin Python wrappers: each one
picks a connection and calls the method of the same name on it. The connection is the one passed as `connection=`, or
else the *default connection*: one connection to a database in memory that the module opens the first time it is
needed, and opens again after it was closed.

All of this is plain Python, in [`_default.py`](../../crates/pintaildb-python/python/pintaildb/_default.py), and
[`__init__.py`](../../crates/pintaildb-python/python/pintaildb/__init__.py) re-exports it. No Rust code knows there is
a default connection.

## Step 1: `import pintaildb` sets up an empty slot

[`_default.py`](../../crates/pintaildb-python/python/pintaildb/_default.py) holds two module globals:

| Name | What it is |
|---|---|
| `_default` | the default connection, or `None` before first use |
| `_lock` | a `threading.Lock` around every read and write of `_default` |

Importing the package opens no database. The first call that needs the default connection opens it.

## Step 2: a module-level call picks its connection

Every wrapper starts with the helper [`_connection` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py):

```python
def _connection(connection):
    return connection if connection is not None else default_connection()
```

[`default_connection` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py) takes the lock, and
opens a new in-memory connection (`_connect(":memory:")`, the Rust `connect`) when the slot is empty *or* holds a
connection whose `_is_closed()` is true. Then it returns the slot. Because the check and the open happen under the
lock, threads that ask at the same time all get the same connection.

```python
>>> import pintaildb
>>> c1 = pintaildb.default_connection()
>>> c1 is pintaildb.default_connection(), pintaildb.connect(":default:") is c1, pintaildb.connect(":DEFAULT:") is c1
(True, True, True)
>>> pintaildb.connect(":default:", read_only=True)
InvalidInputException: Default connection fetching is only allowed without additional options
```

[`connect` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py) checks for the name
`:default:` (any case) before anything reaches Rust: it returns `default_connection()`, and refuses `read_only=True` or a
non-empty `config`. Any other name goes to the Rust `connect`.

## Step 3: the call runs on that connection

After the connection is picked, the wrapper is one line: `connection.sql(...)`, `connection.execute(...)`, and so on.
Everything that method does (binding, running without the GIL, Ctrl+C handling, errors) is the same as calling it on a
connection yourself. A few wrappers add a small twist:

| Function | What it calls | Returns |
|---|---|---|
| `execute`, `executemany` | `con.execute(...)` | the connection |
| `fetchone`, `fetchmany`, `fetchall`, `fetchdf`/`fetch_df`, `to_arrow_table`, `to_arrow_reader` | the method of the same name: reads the connection's pending result | rows |
| `description`, `rowcount` | the property of the same name (`rowcount` is always -1) | the value |
| `sql` (also `query`, `from_query`) | `con.sql(query, alias=, params=)` | a `Relation`, or `None` for a statement that is not a query (it runs at once) |
| `table`, `view`, `read_csv`/`from_csv_auto`, `read_json`, `read_parquet`/`from_parquet`, `from_arrow`/`arrow`, `from_df` | the method of the same name | a `Relation` |
| `begin`, `commit`, `rollback` | the method of the same name | the connection (the method itself returns `None`) |
| `checkpoint` | `con.execute("CHECKPOINT")` | the connection |
| `cursor` | `con.cursor()` | a **new** connection to the same database |
| `register`, `unregister`, `append`, `create_function` | the method of the same name | the connection |
| `abort`, `interrupt`, `close` | the method of the same name | `None` |
| `query_df` | see Step 5 | a `Relation` or `None` |
| `df`, `filter`, `project`, `aggregate`, `alias`, `limit`, `order`, `distinct`, `write_csv` | see Step 4 | a `Relation` (`write_csv`: `None`) |

`connection=` is keyword-only everywhere, so it can never be mistaken for a positional argument.

The fetch functions read the *one* pending result of the connection, the one the last `execute` left:

```python
>>> pintaildb.sql("SELECT 1")          # a relation; leaves no pending result
>>> pintaildb.fetchall()
ProgrammingError: No open result set: run a statement with execute() first
>>> pintaildb.execute("SELECT * FROM range(5)")
>>> pintaildb.fetchone()
(0,)
>>> pintaildb.sql("SELECT 42").fetchall()   # a relation in between does not lose the result
[(42,)]
>>> pintaildb.fetchall()
[(1,), (2,), (3,), (4,)]
>>> pintaildb.execute("SELECT * FROM range(5)"); pintaildb.execute("SELECT 99"); pintaildb.fetchall()
[(99,)]                                       # a second execute replaces the first result
```

## Step 4: the frame-first helpers turn a DataFrame into a relation

`df`, `filter`, `project`, `aggregate`, `alias`, `limit`, `order`, `distinct` and `write_csv` take a DataFrame first.
Each is `from_df(df, connection=connection)` followed by the `Relation` method of the same name (`alias` calls
`set_alias`; `aggregate` passes `group_expr or None`, so the default `""` means no grouping). Nothing runs until the
relation is read.

They are wrapped by [`_frame_first` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py), which
lets the frame also come as the keyword `df=`: when `df` is in the keyword arguments it is popped and put first, and
the positional arguments follow it.

```python
>>> frame = pd.DataFrame({"k": [1, 2, 2, 3], "v": [10, 20, 30, 40]})
>>> pintaildb.filter(frame, "k = 2").fetchall()
[(2, 20), (2, 30)]
>>> pintaildb.filter("k = 2", df=frame).fetchall()           # df= by keyword, the rest by position
[(2, 20), (2, 30)]
>>> pintaildb.filter(df=frame, filter_expr="k = 3").fetchall()
[(3, 40)]
>>> pintaildb.aggregate(frame, "k, sum(v)", "k").order("k").fetchall()
[(1, 10), (2, 50), (3, 40)]
>>> pintaildb.limit(frame, 2, 1).fetchall()
[(2, 20), (2, 30)]
>>> pintaildb.alias(frame, "named").alias
'named'
```

`df` has two meanings. With a frame it is `from_df(frame)`, a `Relation`. With no frame it is `connection.df()`: the
pending result of the connection as a pandas DataFrame.

```python
>>> type(pintaildb.df(frame)).__name__
'Relation'
>>> pintaildb.execute("SELECT 7 AS seven"); pintaildb.df()
   seven
0      7
>>> pintaildb.df()          # the rows were read: an empty frame with the same columns, no error
Empty DataFrame
Columns: [seven]
Index: []
```

## Step 5: `query_df` gives a DataFrame a name for one query

[`query_df` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py) has to make a DataFrame
visible under a name of the caller's choosing. The connection's *replacement scan* (the step that, when a table name
is not in the catalog, looks for a Python object of that name) reads the local and then the global variables of the
Python frame that called into the connection. So `query_df` builds that frame: it calls `eval("__connection.sql(__query)",
{}, scope)` where `scope` holds only `__connection`, `__query` and `virtual_table_name: df`. Inside that `eval`, the
calling frame's locals are exactly those three names.

```python
>>> pintaildb.query_df(frame, "T", "SELECT count(*) FROM T").fetchall()
[(4,)]
>>> r = pintaildb.query_df(frame, "tbl", "SELECT sum(v) FROM tbl"); del frame; r.fetchall(), r.fetchall()
([(100,)], [(100,)])                       # the relation keeps the frame it found, and can be read again
>>> pintaildb.query_df(pd.DataFrame({"v": [1]}), "x", "CREATE TABLE y AS SELECT * FROM x")   # not a query: runs, None
>>> pintaildb.sql("FROM y").fetchall()
[(1,)]
```

Two things follow from the lookup:

- The name is matched as written in the SQL, case and all: `query_df(frame, "t", "... FROM T")` fails with
  `CatalogException`.
- A real table of the same name wins, because the replacement scan only runs for names the catalog does not have:
  with a table `tbl` holding 99, `query_df(pd.DataFrame({"v": [1]}), "tbl", "SELECT v FROM tbl")` gives `[(99,)]`.

## Step 6: `set_default_connection` replaces the slot

[`set_default_connection` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py) checks that its
argument is a `Connection` (else `TypeError`), then stores it under the lock. It does not close the connection that was
there before, and it does not check whether the new one is open.

```python
>>> pintaildb.set_default_connection(None)
TypeError: set_default_connection() takes a Connection, not NoneType
>>> c = pintaildb.connect(); c.close()
>>> pintaildb.set_default_connection(c)        # accepted
>>> pintaildb.default_connection() is c        # but it is closed, so the next use opens a new one
False
```

## Step 7: after `close()`

`pintaildb.close()` closes the default connection (or the one passed as `connection=`; the default one is then left
alone). Nothing else happens at that moment: the slot still holds the closed connection. The next module-level call
goes through `default_connection()`, sees `_is_closed()`, and opens a **new database in memory**. What the old one held
is gone.

```python
>>> pintaildb.execute("CREATE TABLE gone (x INTEGER)")
>>> first = pintaildb.default_connection()
>>> pintaildb.close()
>>> pintaildb.default_connection() is first
False
>>> pintaildb.sql("SELECT * FROM gone")
CatalogException: Catalog Error: Table with name gone does not exist!
```

A connection you kept a reference to stays closed: `first.execute("SELECT 1")` raises
`ConnectionException: Connection already closed`.

## Gotchas

**`pintaildb.sql` and `pintaildb.execute` don't see your DataFrame variables.** On a connection, `con.sql("FROM my_df")`
finds the local variable `my_df`. Through the module it does not, because the frame that calls into the connection is
the wrapper `sql` in `_default.py`, whose locals are `query`, `alias`, `params`, `connection` and whose globals are
`_default.py`'s:

```python
import pintaildb, pandas as pd
my_df = pd.DataFrame({"a": [1, 2, 3], "b": ["x", "y", "z"]})
pintaildb.sql("SELECT sum(a) FROM my_df")
# CatalogException: Catalog Error: Table with name my_df does not exist!
pintaildb.execute("SELECT sum(a) FROM my_df")
# CatalogException: Catalog Error: Table with name my_df does not exist!
pintaildb.default_connection().sql("SELECT sum(a) FROM my_df").fetchall()
# [(6,)]
```

The same happens for a local inside a function. Ways around it: `pintaildb.default_connection().sql(...)`,
`pintaildb.register("my_df", my_df)`, `pintaildb.query_df(my_df, "my_df", ...)`, or `pintaildb.from_df(my_df)`. No test
in `tests/test_default_connection.py` covers this lookup.

**Closing a file connection that was made the default silently drops to memory.** After
`set_default_connection(pintaildb.connect("f.db"))` and `pintaildb.close()`, the next module call runs on a new
*in-memory* database, with no warning:

```python
f = pintaildb.connect("f.db")
f.execute("CREATE OR REPLACE TABLE kept AS SELECT 1 AS i")
pintaildb.set_default_connection(f)
pintaildb.sql("FROM kept").fetchall()     # [(1,)]
pintaildb.close()
pintaildb.sql("FROM kept").fetchall()
# CatalogException: Catalog Error: Table with name kept does not exist!
```

**Threads must not share the default connection's results.** The lock only guards opening the connection; after
that every thread uses the same connection, with its one pending result. Four threads each running
`pintaildb.execute("SELECT ?", [i]).fetchone()` 200 times gave `ProgrammingError` 707 times and a wrong or missing row
87 times out of 800. With `con = pintaildb.cursor()` once per thread (a new connection to the same database), it gave
0 wrong. This matches `pintaildb.threadsafety = 1` in `__init__.py` ("threads may share the module, not connections").

## In short

| Call | What happens underneath |
|---|---|
| first module call | `default_connection()` opens `:memory:` under the lock |
| `pintaildb.X(..., connection=c)` | `c.X(...)`; the default is not touched |
| `pintaildb.X(...)` | `default_connection().X(...)` |
| `pintaildb.filter(frame, ...)` and the other frame-first helpers | `from_df(frame).filter(...)`, frame by position or as `df=` |
| `pintaildb.query_df(frame, name, sql)` | `con.sql(sql)` from inside an `eval` whose only locals include `name: frame` |
| `connect(":default:")` | `default_connection()`; options refused |
| `set_default_connection(c)` | type check, then the slot holds `c`; nothing is closed |
| `close()` then any module call | a new, empty database in memory |
