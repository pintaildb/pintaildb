# execute and cursor

`execute` runs the SQL as soon as you call it, and its rows **stream**: the query runs on a background thread, and
rows arrive in batches as you fetch them. `cursor()` doesn't make a separate cursor object; it opens a second
connection to the same database, with its own transaction and its own result.

## execute

### Step 1: The connection is its own cursor

There's no separate cursor class. `execute` runs the statement, stores its result on the connection, and returns
**the connection itself**:

```python
r = con.execute("SELECT ...")
r is con                         # True
con.execute("SELECT 1").fetchall()
```

So `fetchone`/`fetchmany`/`fetchall`/`df`/`arrow` on a connection read the last result of `execute` on it.
`description` gives its columns in the DB-API's 7-item form, with only name and type filled in:

```python
[('a', 'INTEGER', None, None, None, None, None), ('b', 'VARCHAR', None, None, None, None, None)]
```

### Step 2: How the values are run

`execute` → `run` in [lib.rs](../../crates/pintaildb-python/src/lib.rs) picks one of three paths:

| Values | Path | Streams? |
|---|---|---|
| none | `run_streaming` with the SQL text | yes |
| a list (`?`, `$1`) | `run_streaming` with a prepared statement and the values | yes |
| a dict (`$name`) | `run_many` with one entry: runs the whole query, keeps all rows | no |

The engine streams a prepared statement only with values by position. The same 20-million-row query returned in
**11 ms** with `[0]`, but took **0.27 s** with `{'lo': 0}`.

### Step 3: Streaming

`run_streaming` in [lib.rs](../../crates/pintaildb-python/src/lib.rs):

1. **Drops the previous result,** stopping its query if it's still running.
2. **Starts the query on a background thread** (`stream::start` in
   [stream.rs](../../crates/pintaildb-python/src/stream.rs)). That thread holds the connection and sends the column
   names and types, then one Arrow batch per chunk, then "done" or an error.
3. **Waits for the first batch only,** without the GIL, checking for Ctrl-C every 50 ms.
4. **Returns.** The rest stays with the background thread.

The `Channel` between the threads holds at most **4 batches**; when it's full, the query waits until you fetch more.
So memory stays small even for a result bigger than RAM. On 20 million rows, `execute` returned in 6.8 ms and the
first row came 4.7 ms later.

An error in the first batch is raised by `execute`; an error later in a long result is raised by the fetch that
reaches it.

### Step 4: What happens to an open result

| What you do next | What happens to the result you're reading |
|---|---|
| Another `con.execute(...)` | **Dropped**, and its query stopped. A connection holds one result. |
| Other work on the same connection (`con.sql(...)`, a relation's `fetchall`, `begin`, `commit`) | **Read to the end into memory first** (`settle_stream`), then **kept**. |
| `con.abort()` | Dropped, query stopped; the connection stays open. |
| `con.close()` | Dropped, and the connection closed. |

```python
con.execute("SELECT * FROM range(5)"); con.fetchone()
con.sql("SELECT 1").fetchall()   # [(1,)]
con.fetchall()                   # [(1,), (2,), (3,), (4,)]  ← still there
```

If the open result is very large, the second row reads all of it into memory. To keep a big result streaming while
running other queries, use a **cursor** for the other queries.

### Step 5: Several statements, and DDL

- **Several statements** separated by `;` run in order (only without values); the last one's result is kept.
- **A statement with no result** (`CREATE TABLE`) keeps nothing, so `fetchall()` returns `[]`.
- **`executemany`** is in [14-executemany-and-transactions.md](14-executemany-and-transactions.md).

## cursor

### Step 1: A new connection to the same database

`cursor()` in [lib.rs](../../crates/pintaildb-python/src/lib.rs) calls `self.database.connect()` and wraps the new
engine connection in another `PyConnection`. Its type is `Connection`, so it has every connection method.

| | Own per cursor | Shared |
|---|---|---|
| Result to fetch | yes | |
| Streaming thread | yes | |
| Transaction | yes | |
| Temporary tables, settings, prepared statements | yes | |
| Names given with `register` | yes | |
| Tables, views, data | | yes, same database |

### Step 2: Its own transaction

```python
c1.begin()
c1.execute("INSERT INTO t VALUES (3)")
c1.execute("SELECT count(*) FROM t").fetchone()    # (3,)  sees its own change
con.execute("SELECT count(*) FROM t").fetchone()   # (2,)  doesn't, yet
c1.commit()
con.execute("SELECT count(*) FROM t").fetchone()   # (3,)
```

A `CREATE TEMP TABLE tmp` on `con` gives *Table with name tmp does not exist!* in a cursor.

### Step 3: Closing

- **`c2.close()` closes only that cursor;** `con` keeps working. The database closes with its last connection.
- **A closed cursor raises** *ConnectionException: Connection already closed*.

### When to use one

- **To read a big result while querying something else.**
- **For threads.** One connection runs one statement at a time and has one result slot; give each thread a cursor.
- **To keep work in separate transactions.**
