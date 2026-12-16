# Saving and writing a relation

A `Relation` is a SQL query kept as text (see `rel.sql_query()`). The methods on this page wrap that text in one more
SQL statement (`CREATE TABLE ... AS`, `CREATE VIEW ... AS`, `INSERT INTO ...`, or `COPY (...) TO ...`) and run it at
once on the relation's connection. They return nothing to fetch: the work is the side effect.

| Method | SQL it runs | Returns |
|---|---|---|
| `rel.create(name)` | `CREATE TABLE "name" AS <query>` | `None` |
| `rel.create_view(name, replace=True)`, `rel.to_view(...)` | `CREATE [OR REPLACE] VIEW "name" AS <query>` | the same relation |
| `rel.insert_into(name)` | `INSERT INTO "name" <query>` | `None` |
| `rel.write_csv(file, **opts)`, `rel.to_csv(...)` | `COPY (<query>) TO 'file' (FORMAT csv, ...)` | `None` |
| `rel.write_parquet(file, **opts)`, `rel.to_parquet(...)` | `COPY (<query>) TO 'file' (FORMAT parquet, ...)` | `None` |

## Step 1: The relation's query text is wrapped in a statement

Every relation carries its query as text. Building a relation step by step nests that text:

```python
rel = con.sql("SELECT range AS i, range*2 AS j FROM range(100)").filter("i > 50").project("i, j")
print(rel.sql_query())
```

```sql
SELECT i, j FROM (SELECT * FROM (SELECT range AS i, range*2 AS j FROM range(100)) AS __relation WHERE i > 50) AS __relation
```

The save methods paste that text into one statement:

- [`create` in relation.rs](../../crates/pintaildb-python/src/relation.rs) builds `CREATE TABLE {name} AS {query}`.
- [`create_view` in relation.rs](../../crates/pintaildb-python/src/relation.rs) builds
  `CREATE OR REPLACE VIEW {name} AS {query}` (no `OR REPLACE` with `replace=False`). `to_view` just calls it.
- [`insert_into` in relation.rs](../../crates/pintaildb-python/src/relation.rs) builds `INSERT INTO {name} {query}`.
- [`copy_to` in relation.rs](../../crates/pintaildb-python/src/relation.rs), shared by the four writers, builds
  `COPY ({query}) TO '{file}' ({options})`.

The table or view name goes through `quoted`, which wraps the **whole** string in double quotes (and doubles any `"`
inside). So the name is always one identifier, taken exactly as written: `"My Table"` and `a"b` work, but a dot is
not a schema separator (see Gotchas).

You can see the generated statement in any error message, because errors from these calls point into it:

```python
con.execute("CREATE TABLE ti(x TINYINT)")
con.sql("SELECT 1000 AS x").insert_into("ti")
# ConversionException: Conversion Error: Type INT32 with value 1000 can't be cast because the value is out of
# range for the destination type INT8
#
# LINE 1: INSERT INTO "ti" SELECT 1000 AS x
#                                 ^^^^
```

## Step 2: Writer options become COPY options

`write_csv` / `to_csv` and `write_parquet` / `to_parquet` take keyword arguments only. They are turned into `COPY`
options by [`csv_options` and `parquet_options` in writers.rs](../../crates/pintaildb-python/src/writers.rs), before
anything runs. Each check fails with a Python exception and no file is touched.

1. **Unknown keyword** → `TypeError`, as for a normal Python signature:
   `write_parquet() got an unexpected keyword argument 'sep'`.
2. **A keyword set to `None`** is treated as not given.
3. **Wrong type** → `InvalidInputException`, e.g. `to_csv only accepts 'sep' as a string`. Booleans must be real
   `bool` (`header="yes"` is refused), integers must be real `int` (`True` is refused for `row_group_size`).
4. **The file name** goes through `os.fspath`, so `str` and `pathlib.Path` work. It is then written as a SQL string
   literal with `'` doubled, so `it's.csv` is fine.

The options always start with `FORMAT csv` or `FORMAT parquet`, then follow in a fixed order.

**CSV** (`write_csv`, `to_csv`):

| Keyword | COPY option | Notes |
|---|---|---|
| `sep` | `DELIMITER 'x'` | string |
| `na_rep` | `NULL 'x'` | text written for NULL |
| `header` | `HEADER true/false` | bool; header is on by default |
| `quotechar` | `QUOTE 'x'` | |
| `escapechar` | `ESCAPE 'x'` | engine refuses more than 1 byte |
| `date_format` | `DATEFORMAT '...'` | strftime format |
| `timestamp_format` | `TIMESTAMPFORMAT '...'` | |
| `quoting` | `FORCE_QUOTE *` | only `'ALL'`, `'FORCE'` (any case) or `csv.QUOTE_ALL` (= 1) |
| `encoding` | none | only `'utf-8'` / `'utf8'` accepted; adds no option |
| `compression` | `COMPRESSION 'x'` | e.g. `'gzip'`; a `.gz` file name compresses too |
| `overwrite` | `OVERWRITE_OR_IGNORE true/false` | see Step 3 |
| `per_thread_output` | `PER_THREAD_OUTPUT` | |
| `use_tmp_file` | `USE_TMP_FILE` | |
| `partition_by` | `PARTITION_BY ("a", "b")` | must be a `list` of strings |
| `write_partition_columns` | `WRITE_PARTITION_COLUMNS` | |

**Parquet** (`write_parquet`, `to_parquet`):

| Keyword | COPY option | Notes |
|---|---|---|
| `compression` | `COMPRESSION 'x'` | e.g. `'zstd'` |
| `field_ids` | `FIELD_IDS {...}` or `'auto'` | a dict (nested dicts for nested columns) becomes a struct literal |
| `row_group_size_bytes` | `ROW_GROUP_SIZE_BYTES` | int, or a string such as `'10MB'` / `'auto'` |
| `row_group_size` | `ROW_GROUP_SIZE n` | int only |
| `partition_by`, `write_partition_columns` | as for CSV | |
| `append` | `APPEND true/false` | |
| `overwrite` | `OVERWRITE_OR_IGNORE` | see Step 3 |
| `per_thread_output`, `use_tmp_file` | as for CSV | |
| `filename_pattern` | `FILENAME_PATTERN '...'` | e.g. `'out_{i}'` |
| `file_size_bytes` | `FILE_SIZE_BYTES` | int or string such as `'1MB'` |

Example:

```python
import csv
rel = con.sql("SELECT * FROM (VALUES (1, 'a,b', NULL, DATE '2024-01-05'), "
              "(2, 'x', 3.5, DATE '2024-02-01')) t(id, s, f, d)")
rel.to_csv(pathlib.Path("b.csv"), sep="|", na_rep="NA", header=False,
           quoting=csv.QUOTE_ALL, date_format="%d/%m/%Y")
```

```sql
COPY (SELECT * FROM (VALUES ...) t(id, s, f, d)) TO 'b.csv'
  (FORMAT csv, DELIMITER '|', NULL 'NA', HEADER false, DATEFORMAT '%d/%m/%Y', FORCE_QUOTE *)
```

```text
"1"|"a,b"|NA|"05/01/2024"
"2"|"x"|"3.5"|"01/02/2024"
```

Some refusals, as seen:

```python
rel.write_csv("a.csv", quoting="minimal")
# InvalidInputException: to_csv 'quoting' supported options are ALL or FORCE (both set FORCE_QUOTE=True)
rel.write_csv("a.csv", quoting=csv.QUOTE_MINIMAL)
# InvalidInputException: Only csv.QUOTE_ALL is a supported option for 'quoting' currently
rel.write_csv("a.csv", encoding="latin-1")
# InvalidInputException: The only supported encoding option is 'UTF8
rel.write_csv("a.csv", partition_by="id")
# InvalidInputException: to_csv only accepts 'partition_by' as a list of strings
rel.write_parquet("c.parquet", field_ids={1: 1})
# InvalidInputException: NestedDictToStruct only accepts a dictionary with string keys
```

The messages name `to_csv` / `to_parquet` even when you called `write_csv` / `write_parquet`; they follow the C++
baseline's package word for word (including the missing closing quote after `'UTF8`).

## Step 3: `overwrite=False` is checked in Python first

`COPY` to a single file replaces it silently, and the default (no `overwrite` keyword) does exactly that:

```python
rel.write_csv("a.csv")
rel.write_csv("a.csv")        # fine, the file is replaced
```

With `overwrite=False`, `copy_to` first runs a separate query on the same connection:

```sql
SELECT count(*) FROM glob('a.csv')
```

If that finds anything it raises before writing:

```python
rel.write_csv("a.csv", overwrite=False)
# IOException: Cannot write to "a.csv" - it exists! Pass overwrite=True to overwrite the file
```

This pre-check only runs for a *single-file* write. `single_file()` in writers.rs says a write is not single-file
when the options contain `PARTITION_BY`, `FILE_SIZE_BYTES`, `APPEND` (with any value), or `PER_THREAD_OUTPUT true`.
For those, `OVERWRITE_OR_IGNORE false` is passed on and the engine decides; for a non-empty partition directory it
refuses:

```python
rel.write_csv("part", partition_by=["g"])
rel.write_csv("part", partition_by=["g"])
# IOException: IO Error: Directory "part" is not empty! Enable OVERWRITE option to overwrite files
rel.write_csv("part", partition_by=["g"], overwrite=True)   # ok
```

## Step 4: The statement runs on the connection

All five methods end in `run_statement`, which calls the relation's `run`
([relation.rs](../../crates/pintaildb-python/src/relation.rs)). That:

- runs the SQL through the connection's `engine` helper, with the relation's captured Python objects available to
  the replacement scan (the lookup that lets SQL name a pandas / Arrow variable). So a relation made from a DataFrame
  can still be saved after the Python variable is deleted, because the relation holds on to the object:

  ```python
  df = pd.DataFrame({"a": [1, 2]})
  rr = con.sql("SELECT * FROM df")
  del df
  rr.write_parquet("df.parquet")    # works: [(1,), (2,)]
  ```

- binds `params=` values if the relation was made with them. `create`, `insert_into` and the writers all accept such
  a relation (the statement is prepared and executed with the values). `create_view` refuses one, because a view
  stores only SQL text and could not keep the values:

  ```python
  rel = con.sql("SELECT range AS i FROM range(10) WHERE range < ?", params=[3])
  rel.create("pt")               # 3 rows
  rel.create_view("pv")
  # InvalidInputException: A view can't keep the values given with params=; make the view from a query without them
  ```

- does not touch the relation's own pending rows. A relation you are part-way through fetching keeps its place:

  ```python
  r2 = con.sql("SELECT range AS i FROM range(5)")
  r2.fetchone()                  # (0,)
  r2.write_csv("after_fetch.csv")   # all 5 rows are written
  r2.fetchone()                  # (1,)
  ```

Nothing is lazy here: the statement runs before the method returns, in the connection's current transaction
(autocommit if none is open).

## Step 5: What the engine does with each statement

The statement is planned like any other query. The relation's nested `SELECT * FROM (...) AS __relation` layers are
flattened by the optimizer, so the saved plan is the same as for hand-written SQL. One sink operator sits on top:

| Method | Top operator in EXPLAIN |
|---|---|
| `create` | `Create Table As` |
| `insert_into` | `Insert` |
| `write_csv` / `write_parquet` | `Copy To File` |
| `create_view` | none: nothing is run; the view is stored in the catalog |

For the `rel` from Step 1, `con.execute("EXPLAIN COPY (" + rel.sql_query() + ") TO 'x.csv' (FORMAT csv)")` gives:

```text
╭─ Copy To File ─────╮
│ ~20 rows           │
╰──────────┬─────────╯
╭─ Projection ───────╮
│ Projections: i, j  │
│ ~20 rows           │
╰──────────┬─────────╯
╭─ Filter ─┴─────────╮
│ Expression: i > 50 │
│ ~20 rows           │
╰──────────┬─────────╯
╭─ Range ──┴─────────╮
│ ~100 rows          │
╰────────────────────╯
```

`EXPLAIN CREATE TABLE x AS ...` and `EXPLAIN INSERT INTO "t" ...` show the same tree with `Create Table As` /
`Insert` on top. (`EXPLAIN CREATE VIEW` is not supported: `NotImplementedException`.)

What each one then checks:

- **`create`**: the table must not exist (`CatalogException: Table with name "t1" already exists!`). Column names
  and types come from the query; every column is nullable.
- **`insert_into`**: the target must exist and is matched **by position**, not by name. The column count must match
  (`BinderException: table "three" has 3 columns but 1 values were supplied`). Values are cast to the column types
  the way `INSERT` casts: `BIGINT` into `VARCHAR` gives `'0'`, `'1'`, ..., and an out-of-range value fails the whole
  statement.
- **`create_view`**: the view stores the query text. Querying the view re-runs it, so it sees later changes to the
  tables it reads and fails once they are dropped. The view is an ordinary (not `TEMP`) view: in a file database it is
  still there after reopening. `replace=False` refuses an existing name
  (`CatalogException: View with name "v1" already exists!`). The method returns the same relation object (`v is rel`
  is `True`), not a relation over the view.
- **`write_csv` / `write_parquet`**: the file is opened by the engine; a missing parent directory gives
  `IOException: IO Error: Cannot open file "nodir/x.csv": No such file or directory (os error 2)`. Partitioned writes
  make `col=value/` folders with `data_0.<ext>` files, and leave the partition column out of the files unless
  `write_partition_columns=True`. Parquet `row_group_size` is rounded up to whole vectors of 2048 rows:
  `row_group_size=4000` over 10,000 rows gave row groups of 4096, 4096, 1808.

## Gotchas

**1. A dotted name is not schema-qualified.** `quoted` quotes the whole string, so `"s.t"` is one identifier in the
default schema:

```python
con.execute("CREATE SCHEMA s")
rel.create("s.t")
con.sql("SELECT table_schema, table_name FROM information_schema.tables").fetchall()
# [('main', 's.t')]
con.execute("CREATE TABLE s.real(i BIGINT)")
rel.insert_into("s.real")
# CatalogException: Catalog Error: Table with name s.real does not exist!
# Did you mean "s.real"?
```

There is no way to pass a schema to `create` / `insert_into` / `create_view`. (`Connection.append` does split on the
dot; see [19-append.md](19-append.md).)

**2. A view made from a DataFrame relation depends on the Python variable, not the object.** The relation keeps its
DataFrame alive, but the view only stores `SELECT ... FROM df`, which is looked up again on every query:

```python
df = pd.DataFrame({"a": [1, 2, 3]})
rel = con.sql("SELECT a*10 AS b FROM df")
rel.create_view("vdf")
con.sql("SELECT * FROM vdf").fetchall()   # [(10,), (20,), (30,)]
del df
con.sql("SELECT * FROM vdf").fetchall()
# CatalogException: Catalog Error: Table with name df does not exist!
rel.create("tdf")                         # still works: the relation holds the DataFrame
```

In a file database the view is persisted too, so it is broken in every later session.

**3. A failed write destroys the file it was replacing, even with `use_tmp_file=True`.** The output file is truncated
before the query finishes; if the query then fails, the old contents are gone and a partial file is left:

```python
con.sql("SELECT 42 AS v").write_csv("keep.csv")
r = con.sql("SELECT CASE WHEN range = 50000 THEN error('boom') ELSE range END AS v FROM range(100000)")
r.write_csv("keep.csv", use_tmp_file=True)
# InvalidInputException: Invalid Input Error: boom
open("keep.csv").read()     # 'v\n'   (the old '42' is gone)
```

The same happens with no keyword and with `use_tmp_file=False`, and a new file is left behind half-written. The C++
baseline CLI, given the same two `COPY` statements, keeps `keep.csv` as `v\n42\n`.

**4. `overwrite=False` treats the file name as a glob pattern.** The pre-check is `glob('<name>')`, so `[`, `]`, `?`
and `*` in a name match other files:

```python
rel.write_csv("f1.csv")
rel.write_csv("f[1].csv", overwrite=False)
# IOException: Cannot write to "f[1].csv" - it exists! Pass overwrite=True to overwrite the file
os.listdir(".")    # ['f1.csv']   -- "f[1].csv" does not exist
```

**5. `overwrite` together with `append` always fails, even `append=False`.** Any `append` value adds an `APPEND`
option, and the engine allows only one of them:

```python
rel.write_parquet("c.parquet", overwrite=True, append=False)
# BinderException: Binder Error: Can only set one of OVERWRITE_OR_IGNORE, OVERWRITE or APPEND
```

`append=False` alone (no `overwrite`) also switches off the `overwrite=False` pre-check, since `single_file()` sees
an `APPEND` option.

**6. `append=True` on a single Parquet file replaces it.** It only adds files to a directory write:

```python
rel.write_parquet("s.parquet")                 # 10 rows
rel.write_parquet("s.parquet", append=True)
con.sql("SELECT count(*) FROM 's.parquet'").fetchall()   # [(10,)], not 20

rel.write_parquet("ap", partition_by=["g"])
rel.write_parquet("ap", partition_by=["g"], append=True)  # g=0/ now has data_0.parquet and a <uuid>.parquet
```

**7. A `bytes` path is refused** with a plain `TypeError`, although `os.fspath` accepts it:

```python
rel.write_csv(b"bytes.csv")
# TypeError: 'bytes' object is not an instance of 'str'
```

## In short

| | Runs when | Checked in Python | Checked by the engine |
|---|---|---|---|
| `create` | at the call | nothing | table must not exist |
| `create_view` | at the call (stores text only) | no `params=` | name free unless `replace=True` |
| `insert_into` | at the call | nothing | table exists; column count; casts by position |
| `write_csv` / `write_parquet` | at the call | keyword names and types; `overwrite=False` glob pre-check | option clashes, directory state, file I/O |
