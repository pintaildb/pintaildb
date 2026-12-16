# Connecting: `pintaildb.connect`

`pintaildb.connect(database, read_only, config)` opens a database and returns one connection to it. A file that this
process has open already is not opened again: the new connection is to the same database instance, as a cursor's is
(Phase 513). Each in-memory `connect()` is a new database. `config` is not given to the database when it opens. It is
applied afterwards as one `SET` per entry on the new connection.

## Step 1: The Python wrapper

`pintaildb.connect` is [`connect` in _default.py](../../crates/pintaildb-python/python/pintaildb/_default.py). It does
two things before the native call:

- `os.fspath(database)`, so a `pathlib.Path` works as well as a string.
- `":default:"` (any case) returns the module's default connection, the one `pintaildb.sql(...)` and the other
  module-level functions use. Passing `read_only` or `config` together with it raises.

```python
pintaildb.connect(":default:") is pintaildb.default_connection()   # True
pintaildb.connect(":default:", config={"threads": 1})
# InvalidInputException: Default connection fetching is only allowed without additional options
```

Everything else goes to the native [`connect` in lib.rs](../../crates/pintaildb-python/src/lib.rs), with the
defaults `database=":memory:"`, `read_only=False`, `config=None`. `config` must be a `dict`. A list of pairs raises
`TypeError: 'list' object is not an instance of 'dict'`.

## Step 2: Open the database, in memory or from a file

Without the GIL, `connect` does the following:

| `database` | Opens |
| --- | --- |
| `":memory:"` or `""` | `Database::open_in_memory()`: a new, empty, private database |
| anything else | `Database::open_shared(path, read_only)`: the database this process has open on the file, or else the file, created if missing (unless `read_only`) |

```python
a = pintaildb.connect(); b = pintaildb.connect("")
a.execute("CREATE TABLE t AS SELECT 1 AS x")
b.execute("SELECT * FROM t")
```

```
CatalogException Catalog Error: Table with name t does not exist!
```

Two in-memory connects are two separate databases. An in-memory `connect()` took 5.9 ms.

A file database writes commits to a write-ahead log (WAL) next to it, `<name>.wal`. The log is moved into the main
file on `CHECKPOINT`, when it gets large, and when the database instance goes away:

```python
con = pintaildb.connect(pathlib.Path("c2.db"))       # 0.012 s for a new file
con.execute("CREATE TABLE t AS SELECT range AS x FROM range(100000)")
```

```
after create: [('c2.db', 12288), ('c2.db.wal', 802616)]
```

`read_only=True` opens the file for reading. Writes to it fail, but temporary tables still work. A missing file is
an error and is not created. For an in-memory database the flag is ignored.

```
read: [(5,)]
INSERT INTO t VALUES (9) -> InvalidInputException: Invalid Input Error: Cannot execute statement of type "INSERT" on database "c1" which is attached in read-only mode!
CREATE TEMP TABLE tt AS SELECT 1 -> ok
read_only missing file -> IOException IO Error: Cannot open database ".../missing.db" in read-only mode: database does not exist
missing.db created? False
in-memory read_only -> CREATE TABLE ok
```

## Step 3: Prepare the first connection

Still without the GIL, `connect` then:

1. calls `database.connect()` to get the engine connection;
2. registers the table function the replacement scan reads Python objects with
   ([`scan::register` in scan.rs](../../crates/pintaildb-python/src/scan.rs)). A replacement scan lets a query name
   a pandas, Polars or pyarrow variable as if it were a table;
3. runs `LOAD icu`, as the C++ baseline's package has ICU built in. This makes the `TimeZone` and `Calendar`
   settings exist.

Any engine error here becomes the matching Python exception. Then `PyConnection::new` wraps the connection. It adds
the replacement scan, takes the connection's interrupt handle (see
[22-interrupt-and-abort.md](22-interrupt-and-abort.md)), and sets `arraysize` to 1. It keeps an `Arc` (a
reference-counted pointer) to the `Database` until it is closed, so the database lives as long as any open
connection to it.

## Step 4: Apply `config`

Each `(name, value)` pair becomes a statement run through the normal `execute` path:

```
SET "<name>" = <value>
```

The name is quoted (so case and spaces are kept), and the value is turned into a literal by
[`setting_literal` in lib.rs](../../crates/pintaildb-python/src/lib.rs). A `bool` becomes `true` / `false`, an
`int` or `float` is written as is, and anything else becomes a quoted string of `str(value)`. Afterwards the result
is cleared, so `description` is `None` on the new connection.

```python
con = pintaildb.connect(config={"threads": 2, "TimeZone": "Asia/Tokyo",
                                "memory_limit": "1GB", "preserve_insertion_order": False})
```

```
settings: {'threads': 2, 'TimeZone': 'Asia/Tokyo', 'memory_limit': '953.6 MiB', 'preserve_insertion_order': False}
description: None
```

Because it is a plain `SET`, the scope is that of each setting:

| Setting kind | Example | Seen by `con.cursor()` | Seen by another `connect()` |
| --- | --- | --- | --- |
| global (database-wide) | `threads`, `memory_limit`, `preserve_insertion_order` | yes (`threads` 2) | in memory: no (`threads` 8); the same file: yes |
| session (per connection) | `TimeZone` | no (the machine's local zone) | no |

Errors are those of `SET`:

```
{'no_such_setting': 1} -> CatalogException Catalog Error: unrecognized configuration parameter no_such_setting
{'threads': 'abc'} -> InvalidInputException Invalid Input Error: Failed to cast value: Could not convert string 'abc' to INT64
{'access_mode': 'READ_ONLY'} -> InvalidInputException Invalid Input Error: Cannot change access_mode setting while database is running
{'default_order': 'DESC'} -> ok, {'default_order': 'DESC'}
```

## Step 5: More connections to the same database

The process keeps a cache of the databases it has open, by file
([`instance_cache.rs`](../../crates/pintaildb/src/instance_cache.rs), the C++ baseline's `DBInstanceCache`):

| Call | Database instance |
| --- | --- |
| `con.cursor()` | the same one: shares tables, global settings and the file; has its own transaction and result |
| `pintaildb.connect(same_path)` again, while it is open | the same one, like a cursor |
| the same, with another `read_only` | none: `ConnectionException: Can't open a connection to same database file with a different configuration than existing connections` |
| `pintaildb.connect(same_path)` after every connection to it closed | a new one, opened from the file |
| `pintaildb.connect()` (in memory) | always a new one |

The key is the file's absolute path with links resolved (in lower case on macOS and Windows), so `"db.pintail"`,
`"./db.pintail"` and a `pathlib.Path` to it are the same file. If the database is shutting down (writing its
checkpoint) when another `connect` asks for it, that `connect` waits until it has, and then opens the file anew.

[`cursor` in lib.rs](../../crates/pintaildb-python/src/lib.rs) calls `self.database.connect()` and wraps the new
connection. It runs neither `LOAD icu` nor `config`; the global settings and ICU belong to the database, so the
cursor has them already. A cursor keeps working after the connection it came from is closed:

```python
c = pintaildb.connect(); cur = c.cursor(); c.close()
cur.execute("SELECT 5").fetchall()      # [(5,)]
```

Two `connect` calls on one file see each other's commits, as two cursors do. `config` given to the second applies
global settings to the shared database; the C++ baseline's package refuses a `connect` whose configuration differs
from the open database's, but here only `read_only` is compared.

Before Phase 513 each `connect` opened a new instance on the file, with no lock between instances of one process.
The two did not see each other's writes, and the one to checkpoint last undid the other's commits.

## Step 6: Closing

[`close` in lib.rs](../../crates/pintaildb-python/src/lib.rs) marks the connection closed, stops a result that is
still streaming, drops the result and the objects given to `register`, and drops the engine connection without the
GIL. An open transaction is rolled back. Closing twice does nothing. Afterwards every method that uses the engine,
and every relation made on the connection, raises `ConnectionException: Connection already closed`:

```
execute -> ConnectionException Connection already closed
rel.fetchall -> ConnectionException Connection already closed
cursor -> ConnectionException Connection already closed
sql -> ConnectionException Connection already closed
```

`close()` also lets go of the database. When it was the last connection to it (no cursor or other `connect` of the
file still open, and no notebook serving it), the database closes: it writes its checkpoint, the WAL goes into the
file, and the file can be opened again with other options, though the Python object is still there:

```python
con.close()           # after close(): [('c2.db', 536576)]
```

Before Phase 513 the closed object kept the database open until it was garbage collected.

A closed default connection is replaced the next time it is needed:
`pintaildb.default_connection() is not d` gives `True` after `d.close()`.

## Step 7: The `with` block

`__enter__` returns the connection, and `__exit__` calls `close()` and returns `False`, so an exception inside the
block is raised again. Nothing is committed or rolled back on purpose. Autocommit statements are already committed,
and a transaction started with `begin()` is rolled back by the close:

```python
with pintaildb.connect("c6.db") as con:
    con.execute("CREATE TABLE t (x INTEGER)")
    con.begin()
    con.execute("INSERT INTO t VALUES (1)")
# reopened: SELECT count(*) FROM t -> [(0,)]

try:
    with pintaildb.connect("c2.db") as con:
        con.execute("INSERT INTO t VALUES (2)")
        raise ValueError("boom")
except ValueError as e:
    print("ValueError propagates:", e)        # the INSERT is kept
```

As with `close()`, the database closes at the end of the block when that was its last connection.

## Gotchas

**Fixed in Phase 513: two `connect()` calls on one file lost writes.** Each call opened its own instance, and
nothing locked the file between instances of one process. With `a` and `b` both connected to `c3.db`, `a` inserted
`2` and `b` inserted `3`; after reopening, the table held `[(1,), (3,)]`. Now both connections are to one database,
and the table holds all three rows.

**Fixed in Phase 513: `close()` and the end of a `with` block did not checkpoint.** The WAL stayed until the
connection object was garbage collected. Now the database closes with its last connection.

**Settings that must be given at open cannot be passed in `config`.** `config` runs `SET` on a database that is
already open, so `{"access_mode": "READ_ONLY"}` fails with "Cannot change access_mode setting while database is
running". Use `read_only=True` instead.

**A bad `config` still creates the file.** `pintaildb.connect("c5.db", config={"nope": 1})` raises
`CatalogException`, but `c5.db` exists afterwards.

**`read_only=True` is silently ignored for `":memory:"`.** `CREATE TABLE` works on it.

## In short

| Want | Do |
| --- | --- |
| A private scratch database | `pintaildb.connect()` |
| A file | `pintaildb.connect("x.db")`, once per process |
| Another connection or thread on the same database | `con.cursor()` |
| Settings | `config={...}` (runs `SET`; session settings apply to this connection only) |
| Read-only | `read_only=True` (files only) |
| Everything written into the main file | `pintaildb.checkpoint(connection=con)`, or drop the last reference |
