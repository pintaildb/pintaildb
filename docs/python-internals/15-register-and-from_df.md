# register and from_df

Neither copies any data. Both give a Python object a name the SQL can use. When a query reaches that name and finds no
table with it, the engine calls the connection's **replacement scan**, a hook that swaps the name for a scan that
reads the Python object as Arrow while the query runs.

## from_df

### Step 1: A relation over a generated name

`from_df(df)` is exactly `from_arrow(df)` (in [lib.rs](../../crates/pintaildb-python/src/lib.rs)):

1. **Checks the object can be read as Arrow** (`readable` in
   [arrow_io.rs](../../crates/pintaildb-python/src/arrow_io.rs)): pyarrow tables, batches and readers; pandas and
   Polars DataFrames; Polars LazyFrames; anything with `__arrow_c_stream__`. Otherwise:
   `con.from_df([1, 2, 3])` → *NotSupportedError: A list can not be read as Arrow*.
2. **Makes up a name** such as `unnamed_relation_1`. The relation's SQL is `SELECT * FROM "unnamed_relation_1"`.
3. **Stores `{name: df}` in the relation's `objects`**, then calls `bind`, which gives the columns and types without
   reading rows: `['id', 'city', 'amount']`, `['BIGINT', 'VARCHAR', 'BIGINT']` (int64 → BIGINT).

### Step 2: The name is looked up when the relation binds or runs

The relation's `objects` are put where the replacement scan can see them (`scans.scoped`, through `begin_scans`).
When the binder reaches `"unnamed_relation_1"` and finds no table, `ScanState::scan` in
[arrow_io.rs](../../crates/pintaildb-python/src/arrow_io.rs) finds the DataFrame and replaces the name with a call to
a hidden table function, `__pintaildb_python_scan(<number>)`. The number stands for the object in a registry in
[scan.rs](../../crates/pintaildb-python/src/scan.rs), released when the statement ends.

### Step 3: The DataFrame is read while the query runs

The table function in [scan.rs](../../crates/pintaildb-python/src/scan.rs):

- **When the query binds:** reads only the schema.
- **When the query runs:** opens an Arrow stream on the object and converts it **2,048 rows at a time**, so the rows
  are never in memory twice.

A pandas DataFrame goes through `pyarrow.Table.from_pandas(..., preserve_index=False)`, so **the index is dropped**.

It's read on every run, so the relation sees the DataFrame as it is **then**:

| What you do | What the next read sees |
|---|---|
| Change the DataFrame in place (`df.loc[10, 'amount'] = 999`) | The new value |
| Point the variable at a new DataFrame (`df = pd.DataFrame(...)`) | Still the old one: the relation holds the object, not the variable |

### Step 4: The plan

```
Projection   b
  └ Filter   a > 990
      └ Table Scan      ← __pintaildb_python_scan
```

- **Only the needed columns are read** (projection pushdown). pandas converts only those columns; a Polars LazyFrame
  computes only those; a pyarrow dataset reads only those from its files.
- **Filters are not pushed down.** Every row is converted, then `Filter` drops most. For a big frame with a selective
  filter, filter it in pandas/Polars first.

## register

### Step 1: A name in a per-connection map

`register(name, obj)` in [lib.rs](../../crates/pintaildb-python/src/lib.rs) stores `{name.lower(): obj}` in that
connection's `scans.registered` and returns the connection. Nothing is checked or read. `unregister(name)` removes it.

```python
con.register("Sales", sales_df)
con.execute("SELECT * FROM SALES").fetchall()   # [(1, 100), (2, 200)]
```

From there it's the same path as Steps 2–4 above.

### Step 2: The order of the lookup

The replacement scan runs only for a name **the catalog doesn't have**. Then `lookup` in
[arrow_io.rs](../../crates/pintaildb-python/src/arrow_io.rs) tries, in order:

1. **Names you registered** on this connection.
2. **Objects of the relation being run** (`from_df`'s names, and anything captured as in step 4).
3. **A local variable** of the Python code that called into the connection.
4. **A global variable** of that code.

Steps 3–4 accept only objects that can be read as Arrow.

| Situation | Result |
|---|---|
| A real table with the same name exists | **The table wins.** |
| A cursor | Has its own `registered` map: a name registered on `con` gives *Table with name orders_view does not exist!* in `con.cursor()`. |
| After `unregister` | The name is gone, **unless** a Python variable of that name exists; steps 3–4 then find the variable. |

### Step 3: Without register — variables by name

```python
local_df = pd.DataFrame({"v": [1, 2, 3]})
con.sql("SELECT sum(v) FROM local_df").fetchall()   # [(6,)]
```

The frame is taken from `sys._getframe(0)` when `execute`, `sql` or a fetch begins.

### Step 4: Relations keep what they found

When a relation is built and the lookup finds a variable, that object is **captured** into the relation's `objects`,
so the relation keeps working after the variable is gone:

```python
rel = con.sql("SELECT * FROM local_df")
del local_df
rel.fetchall()            # [(1,), (2,), (3,)]

def f():
    frame_in_f = pd.DataFrame({"z": [5]})
    return con.sql("SELECT * FROM frame_in_f")
f().fetchall()            # [(5,)]
```

Registered names are not captured; they stay on the connection until `unregister` or `close()`.

A relation can also be named in another query (`con.sql("SELECT * FROM rel")`): its SQL is used in place of the name,
on a connection to the same database, and not for a relation made with `params=`.

## Which to use

| | `from_df` / `from_arrow` | `register` |
|---|---|---|
| Gives you | A relation to chain | A name for plain SQL |
| Lives in | The relation | The connection, until `unregister`/`close` |
| Name | Generated (`unnamed_relation_N`); `set_alias` to rename | The one you choose |
| Seen by cursors | Yes, if the relation is used on them | No |
