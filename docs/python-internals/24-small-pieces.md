# Small pieces of the connection and relation API

Short notes on connection and relation methods that are too small for a page of their own. Each one says what the
method does, where the code is, and what a real run printed. The code is in
[lib.rs](../../crates/pintaildb-python/src/lib.rs) (the `Connection` class),
[relation.rs](../../crates/pintaildb-python/src/relation.rs) (the `Relation` class) and
[_default.py](../../crates/pintaildb-python/python/pintaildb/_default.py) (the module-level functions).

## `con.sql` vs `con.query` vs `con.from_query`

They are the same. `query` and `from_query` just call [`sql` in lib.rs](../../crates/pintaildb-python/src/lib.rs).
`sql` splits the text into statements and runs all but the last one right away. It then asks the engine whether
the last one returns rows:

- If it does not (DDL, `INSERT`, `SET`, ...), it runs now and `sql` returns `None`.
- If it does, it becomes a `Relation`. A relation is bound now, so name and type errors are raised by `sql` itself.
  Its rows are computed only when asked for, and again each time, so later changes to the data show up.

```python
con.sql("CREATE TABLE t AS SELECT range AS id, 'n' || range AS name FROM range(3)")   # None
rel = con.sql("SELECT * FROM t")
con.execute("INSERT INTO t VALUES (3, 'n3')")
rel.fetchall()                       # [(0, 'n0'), (1, 'n1'), (2, 'n2'), (3, 'n3')]
con.sql("CREATE TABLE u AS SELECT 1 AS a; SELECT * FROM u").fetchall()   # [(1,)]
con.sql("SELECT nope FROM t")        # BinderException: Referenced column "nope" not found in FROM clause!
con.sql("SELECT * FROM t WHERE id > ?", params=[1]).fetchall()   # [(2, 'n2'), (3, 'n3')]
con.sql("SELECT 1 AS x", alias="one").alias                      # 'one'
```

`params=` is allowed only with a single statement. Unlike `execute`, `sql` does not touch the connection's own
result (`fetchone` and the other fetches).

## `con.table` / `con.view`

[`table` in lib.rs](../../crates/pintaildb-python/src/lib.rs) makes a relation over a table or a view. `view` is the
same function. A name with a dot is split once into `schema.name`. The relation's alias is the bare name.

```python
con.table("t").alias, con.table("t").fetchall()    # 't', [(0, 'n0'), (1, 'n1'), (2, 'n2')]
con.table("s.t").alias, con.table("s.t").fetchall() # 't', [(42,)]
con.view("v").fetchall()                           # [(1,), (2,)]
con.view("t").fetchall()                           # a table works too
con.table("T").fetchall()                          # names ignore case
con.table("missing")                               # CatalogException: Table with name missing does not exist!
```

The name is not parsed as SQL, so quoted names do not work: `con.table('"s"."t"')` looks for a schema literally
called `"s"`, and a table whose name contains a dot cannot be reached this way.

## `Relation.alias` / `set_alias`

`alias` is the name the relation goes by in join conditions. It is `unnamed_relation_<n>` unless it came from
`sql(..., alias=...)`, `table` (the table name) or `set_alias`.
[`set_alias` in relation.rs](../../crates/pintaildb-python/src/relation.rs) returns a **new** relation over the same
query with the new alias. The old relation keeps its own alias.

```python
a = con.sql("SELECT 1 AS id, 'x' AS v")
b = a.set_alias("left_side")
a.alias, b.alias, a is b                     # 'unnamed_relation_1', 'left_side', False

l = con.table("t").set_alias("l"); r = con.table("t").set_alias("r")
l.join(r, "l.id = r.id + 1").order("1").fetchall()
# [(1, 'n1', 0, 'n0'), (2, 'n2', 1, 'n1')]
```

The alias works only in joins. `filter` and `project` do not see it:

```python
con.table("t").set_alias("q").filter("q.id > 1").fetchall()
# BinderException: Binder Error: Referenced table "q" not found!
```

## `con.read_json`

[`read_json` in lib.rs](../../crates/pintaildb-python/src/lib.rs) goes through `read_file`. It builds
`SELECT * FROM read_json(<paths>, name := value, ...)` from its arguments and binds it as a relation. A path can be a
string, a `pathlib.Path`, or a list of them. Keyword arguments become the table function's named options: Python
`dict` becomes a struct literal, `list` a list, and `bool` / `int` / `float` / `None` the matching literal.
The file is read when the relation is bound (to get the columns) and again on each read of its rows.

```python
con.read_json("p.json").fetchall()                          # [(1, 'a'), (2, 'b')]
con.read_json(["p.json", pathlib.Path("p.ndjson")]).fetchall()
# [(1, 'a'), (2, 'b'), (3, 'c'), (4, 'd')]
con.read_json("p.json", columns={"id": "INTEGER", "tag": "VARCHAR"}).types   # ['INTEGER', 'VARCHAR']
con.read_json("p.ndjson", format="newline_delimited").fetchall()             # [(3, 'c'), (4, 'd')]
con.read_json("nofile.json")   # IOException: No files found that match the pattern ".../nofile.json"
```

`read_csv` and `read_parquet` work the same way.

## `rowcount`

[`rowcount` in lib.rs](../../crates/pintaildb-python/src/lib.rs) is always `-1`, as in the C++ baseline: a streaming
result's size is not known until it has been read. To get the number of rows an `INSERT`, `UPDATE` or `DELETE`
changed, fetch its `Count` row:

```python
con.execute("INSERT INTO t VALUES (1, 'a', 1.50, 10), (2, 'b', 2.25, 20)")
con.rowcount, con.fetchall()       # -1, [(2,)]
```

## `description`

[`description` in lib.rs](../../crates/pintaildb-python/src/lib.rs) is a list of DB-API 7-tuples
`(name, type, None, None, None, None, None)` for the last result, with the type as its SQL name. It is `None` when
there is no result.

| After | `description` |
| --- | --- |
| a new connection (also after `config=`) | `None` |
| `CREATE TABLE ...` | `[('Count', 'BIGINT', ...)]` (and `fetchall()` gives `[]`) |
| `INSERT ...` | `[('Count', 'BIGINT', ...)]` |
| `SELECT ...` | `[('id', 'INTEGER', ...), ('name', 'VARCHAR', ...), ('d', 'DECIMAL(10,2)', ...), ('h', 'HUGEINT', ...)]` |
| `CHECKPOINT` | `[('Success', 'BOOLEAN', ...)]`, no rows |
| `fetchall()` of the result | unchanged |
| a failed `execute`, `abort()`, Ctrl-C in `execute` | `None` |

## Iterating a connection (`for row in con`)

The connection is its own iterator. `__iter__` returns it, and
[`__next__` in lib.rs](../../crates/pintaildb-python/src/lib.rs) fetches one row and stops at the end. A second loop
over the same result gives nothing. Looping with no result raises `ProgrammingError`.

```python
con.execute("SELECT range FROM range(3)")
for row in con: print(row)          # (0,) (1,) (2,)
list(con)                           # []
next(iter(pintaildb.connect()))     # ProgrammingError: No open result set: run a statement with execute() first
```

Each step is a separate `fetch(1)`, which converts one row on its own. That is much slower than fetching in bulk:

| 1,000,000 rows of `range` | time |
| --- | --- |
| `fetchall()` | 0.08 s |
| `while rows := con.fetchmany(10000)` | 0.13 s |
| `for row in con` | 3.45 s |

## `fetchdf`

`con.fetchdf()` is `con.df()`, and `rel.fetchdf()` is `rel.df()`: the rows not fetched yet, as a pandas DataFrame
built through pyarrow. On a connection it reads only what is left, and after that there is nothing more:

```python
con.execute("SELECT range AS r FROM range(5)"); con.fetchmany(2)
con.fetchdf()["r"].tolist(), con.fetchdf()["r"].tolist()   # [2, 3, 4], []
```

`HUGEINT` and `UHUGEINT` columns become `float64`. `DECIMAL` becomes `object` (Python `Decimal` values):

```
   id name     d     h
0   1    a  1.50  10.0
1   2    b  2.25  20.0
{'id': dtype('int32'), 'name': <StringDtype(na_value=nan)>, 'd': dtype('O'), 'h': dtype('float64')}
```

## `pl()`

[`pl` in lib.rs](../../crates/pintaildb-python/src/lib.rs) (and on a relation) imports `polars`, reads all the
remaining rows as Arrow batches first, and gives them to `polars.DataFrame` as an Arrow stream. pyarrow is not
needed. All rows are read before polars gets them, because polars reads a stream on its own threads while this
thread holds the GIL, and a query may need the GIL (a Python function). The test machine had polars 2.1.0:

```python
con.execute("SELECT * FROM t").pl().schema
# Schema([('id', Int32), ('name', String), ('d', Decimal(precision=10, scale=2)), ('h', Decimal(precision=38, scale=0))])
con.sql("SELECT 1 AS x").pl().to_dicts()     # [{'x': 1}]
```

Unlike `df()`, `HUGEINT` stays exact here (`Decimal(38, 0)`). Without polars installed, `pl()` raises the
`ImportError` of `import polars`.

## `arraysize`

How many rows `fetchmany()` returns when called with no size. It starts at 1 (the DB-API default) on every
connection and cursor. Setting it to 0 stores 1, and a negative number raises `OverflowError`.

```python
con.arraysize                               # 1
con.execute("SELECT range FROM range(10)")
con.fetchmany()                             # [(0,)]
con.arraysize = 4; con.fetchmany()          # [(1,), (2,), (3,), (4,)]
con.arraysize = 0; con.arraysize            # 1
con.arraysize = -1                          # OverflowError: can't convert negative int to unsigned
```

It has no effect on `fetchall`, `df`, `arrow` or iteration.

## `checkpoint`

There is no `con.checkpoint()` method. Only the module-level
[`pintaildb.checkpoint` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py) exists. It runs
`CHECKPOINT` on the given connection (or the default one) and returns that connection. `CHECKPOINT` moves the WAL
(write-ahead log) into the database file:

```python
f = pintaildb.connect("s3.db")
f.execute("CREATE TABLE big AS SELECT range FROM range(100000)")
# before: [('s3.db', 12288), ('s3.db.wal', 802632)]
pintaildb.checkpoint(connection=f) is f      # True
# after:  [('s3.db', 536576)]
```

On an in-memory database it does nothing. It fails inside a transaction that has changes:

```
TransactionException TransactionContext Error: Cannot CHECKPOINT: the current transaction has transaction local changes
```

## Gotchas

**`con.checkpoint()` is missing.** The C++ baseline's connection has it. Here
`con.checkpoint()` raises `AttributeError: 'pintaildb.Connection' object has no attribute 'checkpoint'`. Use
`pintaildb.checkpoint(connection=con)` or `con.execute("CHECKPOINT")`.

**A relation's alias cannot be used in `filter` / `project`.** `con.table("t").set_alias("q").filter("q.id > 1")`
raises `Binder Error: Referenced table "q" not found!`. The alias is only used to name the relation in join
conditions.

**`con.table` does not accept quoted names.** `con.table('"s"."t"')` raises
`Catalog Error: Table with name ""s"."t"" does not exist because schema ""s"" does not exist.`
