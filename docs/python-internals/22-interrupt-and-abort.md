# Interrupting and aborting a query

A query never runs on the Python thread that asked for it. It runs on a worker thread while the Python thread
waits without the GIL (the global interpreter lock), waking every 50 ms to see if a signal came in. So Ctrl-C
(`KeyboardInterrupt`) and `con.interrupt()` from another thread can both stop a long query. `con.abort()` is
different: it throws away the connection's result and stops a query that is still streaming rows, without
failing its transaction.

All examples below ran with `python3 -I` on an 8-core machine. Ctrl-C was simulated by sending SIGINT to the
process from a timer thread:

```python
threading.Timer(0.3, lambda: os.kill(os.getpid(), signal.SIGINT)).start()
```

## Step 1: Where the query runs

There are two ways a statement reaches the engine, and both wait the same way.

| Path | Used by | Code |
| --- | --- | --- |
| Streaming | `execute` with no parameters or with parameters by position | [`run_streaming` in lib.rs](../../crates/pintaildb-python/src/lib.rs), [`start` in stream.rs](../../crates/pintaildb-python/src/stream.rs) |
| Run to the end | relation reads (`rel.fetchall()`, `rel.df()`, ...), binding a relation (`con.sql`, `con.table`), `executemany`, named parameters, `begin` / `commit` / `rollback` | [`engine`](../../crates/pintaildb-python/src/lib.rs) → [`run_interruptibly` in lib.rs](../../crates/pintaildb-python/src/lib.rs) |

`run_interruptibly` starts a scoped thread that locks the engine connection and runs the work. The Python
thread loops on `recv_timeout(SIGNAL_POLL)` with the GIL released. Each time the 50 ms wait ends with nothing
received, it calls `py.check_signals()`, which runs Python's signal handlers. If a handler raises (the default
SIGINT handler raises `KeyboardInterrupt`), it calls `interrupt()` on the connection's interrupt handle and keeps
waiting until the worker has really stopped. Then it clears the handle and returns the `KeyboardInterrupt`.

`run_streaming` starts a thread with `stream::start`. That thread holds the connection and sends the result
through a `Channel`: first the column names and types, then one Arrow record batch per chunk of rows. The
channel holds at most 4 batches; when it is full, the query waits for the reader. `execute` returns as soon as
the first batch arrives (or the query ends or fails). Its wait loop polls for signals in the same way.

## Step 2: Ctrl-C during `execute`

The query is interrupted, the worker stops, and `execute` raises `KeyboardInterrupt` (not `InterruptException`).
The connection is ready for the next statement right away.

```python
con = pintaildb.connect()
threading.Timer(0.3, lambda: os.kill(os.getpid(), signal.SIGINT)).start()
try:
    con.execute("SELECT count(*) FROM range(10000000000)")
except KeyboardInterrupt as e:
    print("KeyboardInterrupt after %.2f s" % (time.perf_counter() - t), repr(e))
print("description:", con.description)
print("after:", con.execute("SELECT 42").fetchall())
```

```
KeyboardInterrupt after 0.31 s KeyboardInterrupt()
description: None
after: [(42,)]
```

`run_streaming` clears the old result before it starts, so after the Ctrl-C there is no result at all:
`description` is `None`, and `fetchall()` raises `ProgrammingError: No open result set`.

## Step 3: Ctrl-C during a fetch of a streaming result

After `execute` returns, the query keeps running on its thread and sends more rows as the reader takes them.
`fetchone` / `fetchmany` / `fetchall`, `df`, `arrow` and the other fetches all get their rows through
[`ResultSet::front` in lib.rs](../../crates/pintaildb-python/src/lib.rs). When no batch is waiting, `front`
waits on the channel for 50 ms at a time and checks for signals between waits. On a signal it:

1. closes the channel (the query's next send fails),
2. calls `interrupt()` on the connection,
3. forgets the channel, and raises `KeyboardInterrupt`.

The rows that this fetch call had already converted are lost with the exception. The test uses a slow Python
function so the fetch really has to wait:

```python
def slow(x: int) -> int:
    time.sleep(0.0002)
    return x
con.create_function("slow", slow)
con.execute("SELECT slow(range) AS r FROM range(1000000)")   # returned after 1.03 s
con.fetchmany(10)                                             # 10 rows
threading.Timer(1.0, lambda: os.kill(os.getpid(), signal.SIGINT)).start()
try:
    con.fetchall()
except KeyboardInterrupt:
    print("KeyboardInterrupt in fetchall after %.2f s" % (time.perf_counter() - t))
print("fetchone ->", con.fetchone())
print("fetchall ->", con.fetchall())
print("description:", con.description)
print("next execute:", con.execute("SELECT 1").fetchall())
```

```
KeyboardInterrupt in fetchall after 1.00 s
fetchone -> None
fetchone -> None
fetchall -> []
description: [('r', 'BIGINT', None, None, None, None, None)]
next execute: [(1,)] 0.058 s
```

The result stays in place but has no channel, so later fetches act as if it had ended (see Gotchas). The next
statement calls [`stop_stream`](../../crates/pintaildb-python/src/lib.rs), which joins the stopped query thread
and clears the interrupt flag; here that took 58 ms.

Ctrl-C is only seen while the fetch waits. When the query sends rows faster than Python takes them, `front`
never waits, so the signal is noticed late (see Gotchas).

### Record batch readers

`con.fetch_record_batch()` hands the stream to a
[`StreamReader` in stream.rs](../../crates/pintaildb-python/src/stream.rs), which pyarrow reads without the GIL.
It does not check for signals. Reading it batch by batch in a Python loop is fine, because Python checks
signals between batches:

```
for batch in reader: ...     ->  KeyboardInterrupt after 0.54 s, 4096 rows read
reader.read_all()            ->  KeyboardInterrupt after 10.19 s   (the whole query; the rows are lost)
```

## Step 4: Ctrl-C during a relation read

A relation runs its query only when its rows are asked for, through `engine` and `run_interruptibly` (Step 1).
So Ctrl-C works the same as for `execute`:

```python
rel = con.sql("SELECT count(*) AS n FROM range(10000000000)")
for name in ("fetchall", "df", "arrow"):
    threading.Timer(0.3, lambda: os.kill(os.getpid(), signal.SIGINT)).start()
    try:
        getattr(rel, name)()
    except KeyboardInterrupt:
        print("rel.%s(): KeyboardInterrupt after %.2f s" % (name, time.perf_counter() - t))
print("then:", con.sql("SELECT 7").fetchall())
```

```
rel.fetchall(): KeyboardInterrupt after 0.33 s
rel.df(): KeyboardInterrupt after 0.33 s
rel.arrow(): KeyboardInterrupt after 0.33 s
then: [(7,)]
```

## Step 5: `con.interrupt()` from another thread

[`interrupt` in lib.rs](../../crates/pintaildb-python/src/lib.rs) only sets the connection's interrupt flag. It
takes no lock and needs no result, so it is safe to call from any thread while the owning thread is blocked in
`execute` or a fetch (both release the GIL while they wait). The query stops at its next check and fails with
the engine's interrupt error, which reaches Python as `pintaildb.InterruptException` (a subclass of
`OperationalError` and `DatabaseError`), not `KeyboardInterrupt`.

```python
threading.Timer(0.3, con.interrupt).start()
try:
    con.execute("SELECT count(*) FROM range(10000000000)")
except Exception as e:
    print("%s after %.2f s: %s" % (type(e).__name__, time.perf_counter() - t, e))
print("then:", con.execute("SELECT 42").fetchall())
```

```
InterruptException after 0.31 s: INTERRUPT Error: Interrupted!
then: [(42,)]
```

The same applies to the other places a query can be waiting:

| Where the owning thread is | What it gets |
| --- | --- |
| `execute` | `InterruptException` after 0.31 s |
| `fetchall()` of a streaming result, query still working | `InterruptException` after 0.52 s, then `fetchone()` gives `None` |
| `rel.fetchall()` | `InterruptException` |
| Nothing running | Nothing. The next query runs normally (`[(1,)]` in 0.000 s) |

If the stream is paused because its channel is full, the rows already sent still arrive first:

```python
con.execute("SELECT range AS r FROM range(10000000000)")
con.fetchmany(5)
con.interrupt()
# fetchmany(1000) in a loop:
```

```
after 22005 rows: InterruptException INTERRUPT Error: Interrupted!
```

## Step 6: `con.abort()`

[`abort` in lib.rs](../../crates/pintaildb-python/src/lib.rs) calls `stop_stream`, then drops the result. It
follows the C++ baseline's `DbapiResult::Abort`. `stop_stream` takes the active stream and calls
[`ActiveStream::stop` in stream.rs](../../crates/pintaildb-python/src/stream.rs). If the query thread has not
finished, `stop` closes the channel and then joins the thread with the GIL released. The query's next send fails
with `reader_stopped`, the engine's error for "the reader went away", which ends the query **without** failing
its transaction. `abort` never calls `interrupt()`.

```python
con.execute("CREATE TABLE t AS SELECT 1 AS x")
con.begin(); con.execute("INSERT INTO t VALUES (2)")
con.execute("SELECT range AS r FROM range(10000000000)")
con.fetchmany(3)
con.abort()                      # took 0.000 s
con.fetchone()                   # ProgrammingError
con.description                  # None
con.execute("SELECT * FROM t ORDER BY x").fetchall()
con.commit()
```

```
fetchmany(3): [(0,), (1,), (2,)]
abort() took 0.000 s
fetchone -> ProgrammingError No open result set: run a statement with execute() first
description -> None
in txn: [(1,), (2,)]
after commit: [(1,), (2,)]
```

Calling `abort()` with no result does nothing. Running a new `execute` while a result streams does the same as
`abort()` first, through `stop_stream`.

The stop happens on the next send, so `abort()` is quick only when the query is sending rows. A query that is
still computing its first rows (an aggregate, a sort) does not send anything until it is done, so `abort()`
waits for the whole query (see Gotchas).

Other connection calls that are not a new `execute` (for example `con.sql(...)`, `begin()`, `commit()`) do not
throw the streaming result away. [`settle_stream` in lib.rs](../../crates/pintaildb-python/src/lib.rs) first
reads the rest of it into memory with [`ResultSet::drain`](../../crates/pintaildb-python/src/lib.rs), so it can
still be fetched afterwards:

```python
con.execute("SELECT range AS r FROM range(5000)")
con.fetchone()                   # (0,)
con.sql("SELECT 1")
con.fetchone(), len(con.fetchall())
```

```
fetchone after con.sql: (1,)  remaining: 4998
```

## Step 7: The state afterwards

The transaction depends on how the query was stopped. Interrupting fails it. Closing the channel does not.

```python
con.execute("CREATE TABLE t AS SELECT 1 AS x")
con.begin()
con.execute("INSERT INTO t VALUES (2)")
# Ctrl-C during a long execute
con.execute("SELECT * FROM t ORDER BY x").fetchall()
con.commit()
con.execute("SELECT * FROM t ORDER BY x").fetchall()
```

```
KeyboardInterrupt
TransactionException TransactionContext Error: Current transaction is aborted (please ROLLBACK)
commit ok
after commit: [(1,)]
```

| What stopped the query | Raised | Explicit transaction | Autocommit statement | Result afterwards |
| --- | --- | --- | --- | --- |
| Ctrl-C in `execute` | `KeyboardInterrupt` | aborted: every statement raises `TransactionException` until `rollback()` (or `commit()`, which rolls back) | rolled back: an interrupted `INSERT ... SELECT` left the table at 1 row | none |
| Ctrl-C in a fetch | `KeyboardInterrupt` | aborted (3 runs out of 3) | — | kept but ended: `None` / `[]` |
| Ctrl-C in a relation read | `KeyboardInterrupt` | aborted | rolled back | the relation's result is unchanged |
| `interrupt()` from another thread | `InterruptException` | aborted | rolled back | none (in `execute`), or ended (in a fetch) |
| `abort()` | nothing | still open, writes kept | — | dropped |
| a new `execute` | nothing | still open | — | replaced |

In every case the connection stays open, and the interrupt flag is cleared before the next statement: by
`run_interruptibly`, by `stop_stream`, or by the engine at the start of a statement.

## Gotchas

**A fetch interrupted by Ctrl-C or `interrupt()` looks like a result that ended.** After the `KeyboardInterrupt`
or `InterruptException`, `fetchone()` returns `None` and `fetchall()` returns `[]`, and `description` still
shows the columns. Nothing tells a later caller that rows were cut off. Reproduction: the Step 3 example
(`fetchone -> None`, `fetchall -> []`).

**Ctrl-C is noticed late, or not at all, while rows keep coming.** `front` and `drain` check for signals only
when the channel has nothing for them. With a fast query there is always a batch waiting:

```python
con.execute("SELECT range AS r FROM range(200000000)")
threading.Timer(0.1, lambda: os.kill(os.getpid(), signal.SIGINT)).start()
con.fetch_arrow_table()
```

```
no Ctrl-C: fetch_arrow_table 200000000 rows in 3.23 s
Ctrl-C at 0.1 s: KeyboardInterrupt after 0.66 s / 0.74 s / 1.06 s / 1.44 s   (four runs)
```

The worst case is `drain`, which runs before any non-`execute` call while a result streams and reads the whole
rest into memory. With `con.execute("SELECT range AS r FROM range(10000000000)")` followed by `con.sql("SELECT 1")`
and Ctrl-C at 0.5 s, the `KeyboardInterrupt` came after 30.74 s, with a peak RSS (resident memory) of 5900 MB.
The `close()` that followed then spent more than a minute freeing the batches that had been read in (a `sample`
of the process showed it in `drop_in_place<RecordBatch>`). Even without Ctrl-C, `con.sql("SELECT 1")` after
`execute` of `range(100000000)` took 0.22 s and raised peak RSS from 34 MB to 813 MB.

**`reader.read_all()` on `fetch_record_batch()` ignores Ctrl-C until the query ends.** `StreamReader` never
checks signals. The `KeyboardInterrupt` is raised only after the whole query has run (10.19 s in Step 3), and the
table is lost. A `for batch in reader` loop does not have this problem.

**`abort()` from another thread during `execute` gives an empty result, and `abort()` waits for the query.**

```python
Q = "SELECT count(*) FROM range(3000000000)"      # 1.92 s on its own
threading.Timer(0.3, abort_and_time_it).start()
con.execute(Q)                                     # returns, no error
con.fetchall()
```

```
query alone: 1.92 s
execute returned after 0.30 s
fetchall -> []                 # checked 0.2 s later, while abort() still ran
abort() call took 1.71 s
fetchall -> ProgrammingError No open result set: run a statement with execute() first   # checked after 3 s
```

`execute` sees the closed channel as `Closed`, which its loop treats as "done". It keeps the columns it already
had and builds a result with no rows. So a `count(*)` returns `[]` instead of raising. Meanwhile `abort()` blocks
in `ActiveStream::stop`, joining a thread whose query does not send again until it is done. Use `interrupt()`
from other threads.

**`COMMIT` of a transaction aborted by an interrupt raises nothing.** Both `con.commit()` and
`con.execute("COMMIT")` return normally, but nothing is written:

```
KeyboardInterrupt
COMMIT ok
[(1,)]          # the INSERT of 2 made before the Ctrl-C is gone
```

`commit()` also ignores every `TransactionException` on purpose (see
[`run_ignoring`](../../crates/pintaildb-python/src/lib.rs)), so code that relies on `commit()` raising to detect
a lost transaction will not notice.

## In short

- Every wait for a query releases the GIL and checks for signals every 50 ms. Ctrl-C interrupts the query and
  raises `KeyboardInterrupt`. `interrupt()` from another thread raises `InterruptException` in the waiting thread.
- An interrupt fails the open transaction. Roll back (or commit, which rolls back).
- `abort()` and a new `execute` close the stream instead of interrupting it, so the transaction survives.
- A fetch interrupted halfway leaves a result that looks finished. Treat the rows as incomplete.
