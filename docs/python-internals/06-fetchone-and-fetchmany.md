# fetchone and fetchmany (on a relation)

The first call runs the whole query and keeps all of its rows. Each call then hands out the next few from that stored
result. When the rows run out, `fetchmany` gives `[]` (and `fetchone` gives `None`) once, and the read after that runs
the query again.

This page is about a **relation**'s `fetchone`/`fetchmany`. A connection's (`con.execute(...).fetchone()`) streams
instead; see [13-execute-and-cursor.md](13-execute-and-cursor.md).

```python
r = con.table("t").order("i")    # rows 0, 1, 2, 3, 4
```

## Step 1: The first call runs the whole query

Both methods call the same function, `fetch(limit)` in [relation.rs](../../crates/pintaildb-python/src/relation.rs):

- **`fetchone()`** is `fetch(1)`. It returns one row as a tuple, or `None` if there is none.
- **`fetchmany(size=1)`** is `fetch(size)`. It returns a list of tuples.

Each relation holds one stored result (`self.result`). If it's empty, `fetch` runs the relation's SQL with `run` and
keeps the result. That's the same `c.query(sql)` that `fetchall` uses, so the first `fetchone()` computes **every**
row, not just one:

| What ran (on a 20-million-row query) | Time |
|---|---|
| `rel.fetchone()`, first call | 0.23 s |
| `rel.fetchone()`, second call | 0.016 ms |
| `rel.limit(1).fetchone()` | 0.001 s |
| `con.execute(sql).fetchone()` (streams) | under 1 ms |

If you only want the first few rows, add `.limit(n)` so the engine computes only those.

## Step 2: Later calls continue where the last one stopped

The stored result (`ResultSet` in [lib.rs](../../crates/pintaildb-python/src/lib.rs)) is a queue of Arrow batches of
up to 2,048 rows, plus a counter of how many rows of the first batch were handed out. Each call:

1. Cuts the next rows out of the current batch.
2. Turns them into Python values one **column** at a time, then builds the row tuples.
3. Moves the counter forward, and drops batches that are used up.

All the methods that read rows share this stored result, so they continue from each other:

```python
r.fetchone()     # (0,)
r.fetchmany(2)   # [(1,), (2,)]
r.fetchmany()    # [(3,)]          size defaults to 1
r.fetchall()     # [(4,)]          only the rest
```

`df()`, `arrow()` and `fetch_record_batch()` take the rest the same way.

## Step 3: When the rows run out

A fetch that finds **no row left** throws the stored result away, so the call after it runs the query again
(Phase 509):

```python
r = con.sql("SELECT * FROM range(5) t(i)")
r.fetchmany(2)   # [(0,), (1,)]
r.fetchmany(2)   # [(2,), (3,)]
r.fetchmany(2)   # [(4,)]          the last, shorter chunk
r.fetchmany(2)   # []              once: this ends a loop
r.fetchmany(2)   # [(0,), (1,)]    the query ran again
```

So the usual loop ends whatever the row count:

```python
while rows := rel.fetchmany(1000):
    ...
```

- **`fetchmany(0)`** returns `[]` without throwing the result away, so it doesn't lose your place.
- **`fetchall()`, `df()` or `arrow()` after a short chunk** return what's left (nothing), as the DB-API defines
  `fetchall`.

Before Phase 509, a short last chunk already threw the result away, so a `fetchmany` loop never ended unless the row
count was a multiple of the chunk size.

## Step 4: What this means

- **A result you're partway through doesn't change.** It keeps the data from when it ran.
- **The next run sees changes.** Once the result is used up, the query runs again and sees new rows.
- **`show()`, `explain()` and `len()` don't touch the position.** They run their own queries
  (see [07-limit-and-show.md](07-limit-and-show.md), [11-sql_query-and-explain.md](11-sql_query-and-explain.md),
  [12-len-and-column-access.md](12-len-and-column-access.md)).
