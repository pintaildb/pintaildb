# executemany and transactions

`executemany` prepares the SQL once, then runs it once per set of values, each as a separate statement. Transactions
are the SQL commands `BEGIN`, `COMMIT` and `ROLLBACK`; each connection (and each cursor) has its own. Without
`begin()`, every statement commits by itself.

## executemany

### Step 1: Prepared once, run once per set of values

`executemany(sql, rows)` in [lib.rs](../../crates/pintaildb-python/src/lib.rs):

1. **Converts every set of values to engine values first.** An item is a list/tuple (for `?`) or a dict (for
   `$name`). A bad value fails here, before anything runs.
2. **An empty list does nothing.** The previous result is kept: `execute("SELECT 99")`, then
   `executemany("SELECT ?", [])`, then `fetchall()` gives `[(99,)]`.
3. **Otherwise it calls `run_many`**, on the engine's thread, without the GIL:
   - The first item `prepare`s the SQL; every later item reuses that prepared statement.
   - Each item runs with `execute(statement, values)` or `execute_named(...)`.
   - Only the **last** result is kept, read fully into memory (not streamed).

```python
con.executemany("SELECT ? * 2", [[1], [2], [3]]).fetchall()   # [(6,)]   only the last
con.executemany("SELECT $a + $b", [{"a": 1, "b": 2}, {"a": 10, "b": 20}]).fetchall()   # [(30,)]
```

Plain `execute` with a dict of named values also goes through `run_many`, with one item; that's why it doesn't
stream.

### Step 2: Each item is its own statement

Preparing once skips parsing and binding after the first item, but each item still runs as a full statement: its own
plan, its own run and, without `begin()`, its own commit. Inserting 20,000 rows of `(INT, VARCHAR)`:

| Method | Time |
|---|---|
| `executemany("INSERT INTO t VALUES (?, ?)", rows)` | 2.72 s |
| One `INSERT … VALUES (…), (…), …` with all rows | 0.39 s |
| `INSERT INTO t SELECT * FROM tbl` from a pyarrow table | 0.008 s |

For loading many rows, put them in a pyarrow table or DataFrame and insert with one statement (see
[15-register-and-from_df.md](15-register-and-from_df.md)).

### Step 3: A failure partway through

Each item commits by itself, so the items before a failure **stay**:

```python
con.executemany("INSERT INTO t VALUES (?, ?)", [(1, 'a'), (2, 'b'), (1, 'dup'), (3, 'c')])
# ConstraintException: Duplicate key "id: 1" violates primary key constraint.
con.execute("SELECT * FROM t").fetchall()   # [(1, 'a'), (2, 'b')]  ← kept; (3, 'c') never ran
```

For all-or-nothing, wrap it in a transaction.

## Transactions

### Step 1: The methods are SQL commands

`begin()`, `commit()` and `rollback()` in [lib.rs](../../crates/pintaildb-python/src/lib.rs) each run one SQL command
through `run_ignoring`:

| Method | Runs | Without an open transaction |
|---|---|---|
| `begin()` | `BEGIN TRANSACTION` | starts one |
| `commit()` | `COMMIT` | does nothing (the Transaction error is ignored) |
| `rollback()` | `ROLLBACK` | does nothing |

`con.execute("BEGIN")` … `con.execute("ROLLBACK")` works the same. Like any statement, these first finish reading a
result that is still streaming.

### Step 2: Autocommit is the default

Without `begin()`, each statement starts a transaction and commits it when it ends. Inside `begin()` … `commit()`,
everything commits together, and other connections don't see the changes until then. You can't nest them: a second
`begin()` raises *cannot start a transaction within a transaction*.

### Step 3: An error ends the transaction

```python
con.begin()
con.executemany("INSERT INTO t VALUES (?, ?)", [(1,'a'), (2,'b'), (1,'dup')])   # ConstraintException
con.execute("SELECT 1")
# TransactionException: Current transaction is aborted (please ROLLBACK)
con.rollback()
con.execute("SELECT count(*) FROM t").fetchone()   # (0,)  ← (1,'a') and (2,'b') undone too
```

The all-or-nothing pattern (also faster: no commit per item):

```python
con.begin()
try:
    con.executemany(sql, rows)
    con.commit()
except Exception:
    con.rollback()
    raise
```

### Step 4: Leaving with and close() roll back

`with pintaildb.connect(...) as c:` calls `close()` on exit (`__exit__`). It does **not** commit. Closing with a
transaction open rolls it back:

```python
with pintaildb.connect("tx.db") as c:
    c.begin()
    c.execute("INSERT INTO z VALUES (1)")
# reopened: count(*) FROM z → 0   ← rolled back
```

Python's `sqlite3` is different: its `with conn:` commits when the block ends without an error. Here, call `commit()`
yourself.
