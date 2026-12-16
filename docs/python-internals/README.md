# How the Python library works underneath

One file per feature of the `pintaildb` Python package (crate `crates/pintaildb-python`): what each call turns into,
what is checked when, what runs when, and what the optimizer then does. Every example was run against pintaildb 0.1.2;
the outputs shown are real.

The short version: a **relation** is a SQL string. Each method wraps it in one more layer of SQL and checks it without
reading rows; reading rows runs the whole string once, and the optimizer flattens the layers. A **connection** runs
SQL at once and streams the rows from a background thread.

## Files

"In conversation" means the topic was explained step by step in a working session and written up here; "written up
later" means it was researched and written for this folder directly, by running the code the same way.

| # | File | Covers | Source |
|---|---|---|---|
| 01 | [01-relations-filter-aggregate-limit.md](01-relations-filter-aggregate-limit.md) | How a relation is built, checked and run | In conversation |
| 02 | [02-join.md](02-join.md) | `join`, aliases, `USING` vs `ON`, `JoinScope` | In conversation |
| 03 | [03-union-except-intersect.md](03-union-except-intersect.md) | Set operations and their plans | In conversation |
| 04 | [04-order-and-distinct.md](04-order-and-distinct.md) | `order`/`sort`, `distinct`, Top N | In conversation |
| 05 | [05-project-and-cross.md](05-project-and-cross.md) | `project`/`select`, `cross` | In conversation |
| 06 | [06-fetchone-and-fetchmany.md](06-fetchone-and-fetchmany.md) | A relation's fetch position (Phase 509 fix) | In conversation |
| 07 | [07-limit-and-show.md](07-limit-and-show.md) | `limit`, `show`, `repr` | In conversation |
| 08 | [08-aggregate.md](08-aggregate.md) | `aggregate`, HAVING by `filter` | In conversation |
| 09 | [09-df-and-arrow.md](09-df-and-arrow.md) | `df`, `arrow`, `pl`, record batch readers | In conversation |
| 10 | [10-params-with-join-and-union.md](10-params-with-join-and-union.md) | `params=` and combining relations | In conversation |
| 11 | [11-sql_query-and-explain.md](11-sql_query-and-explain.md) | `sql_query`, `explain` (Phase 510 fix) | In conversation |
| 12 | [12-len-and-column-access.md](12-len-and-column-access.md) | `len(rel)`, `bool(rel)`, `rel.column` | In conversation |
| 13 | [13-execute-and-cursor.md](13-execute-and-cursor.md) | `execute`, streaming, `cursor` | In conversation |
| 14 | [14-executemany-and-transactions.md](14-executemany-and-transactions.md) | `executemany`, `begin`/`commit`/`rollback` | In conversation |
| 15 | [15-register-and-from_df.md](15-register-and-from_df.md) | `register`, `from_df`/`from_arrow`, the replacement scan | In conversation |
| 16 | [16-read_csv-and-read_parquet.md](16-read_csv-and-read_parquet.md) | `read_csv`, `read_parquet` | In conversation |
| 17 | [17-python-udfs.md](17-python-udfs.md) | `create_function` | In conversation |
| 18 | [18-saving-and-writing.md](18-saving-and-writing.md) | `create`, `create_view`, `insert_into`, `write_csv`, `write_parquet` | Written up later |
| 19 | [19-append.md](19-append.md) | `con.append` | Written up later |
| 20 | [20-default-connection.md](20-default-connection.md) | Module-level `pintaildb.sql(...)` etc. | Written up later |
| 21 | [21-type-conversion.md](21-type-conversion.md) | Python ↔ SQL values | Written up later |
| 22 | [22-interrupt-and-abort.md](22-interrupt-and-abort.md) | Ctrl-C, `interrupt`, `abort` | Written up later |
| 23 | [23-connect.md](23-connect.md) | `pintaildb.connect` options | Written up later |
| 24 | [24-small-pieces.md](24-small-pieces.md) | `sql`/`query`/`from_query`, `table`/`view`, `set_alias`, `read_json`, `rowcount`, `description`, iteration, `fetchdf`, `pl`, `arraysize`, `checkpoint` | Written up later |
| 25 | [25-notebook.md](25-notebook.md) | `notebook()` and the `Notebook` object | Written up later |

## Bugs and surprises found

Writing these up turned up the problems below. Each is described, with a reproduction, in the `## Gotchas` section
of its file. Two were fixed while writing: Phase 509 (a `fetchmany` loop never ended) and Phase 510 (`EXPLAIN`
through a prepared statement failed). Phase 513 fixed two more, marked **Fixed** below. The others are not
fixed yet.

**Data loss or wrong results**

| Problem | File |
|---|---|
| **Fixed (Phase 513):** two `connect()` calls on the same file opened two database instances with no lock; one's writes were lost | [23](23-connect.md) |
| A failed `write_csv`/`write_parquet` destroys the file it was replacing, even with `use_tmp_file=True` | [18](18-saving-and-writing.md) |
| `con.append(table, df)` with pandas 3 appends a non-default index as an extra column (`__index_level_0__`) | [19](19-append.md) |
| `COMMIT` after an interrupt inside a transaction succeeds silently and writes nothing | [22](22-interrupt-and-abort.md) |
| A fetch stopped by Ctrl-C or `interrupt()` then looks like a finished result (`None` / `[]`, no error) | [22](22-interrupt-and-abort.md) |
| `abort()` from another thread during `execute` gives an empty result with no error | [22](22-interrupt-and-abort.md) |
| List parameters are cast to the first item's type: `[1, None, 2.5]` comes back `[1, None, 2]` | [21](21-type-conversion.md) |
| TIMETZ loses its offset; BIT comes back as raw bytes; an unnamed STRUCT comes back as a string | [21](21-type-conversion.md) |
| `con.append` with a list of tuples is not atomic past 204,800 rows | [19](19-append.md) |

**Wrong or missing behaviour**

| Problem | File |
|---|---|
| Module-level `pintaildb.sql`/`execute` can't find the caller's DataFrame variables | [20](20-default-connection.md) |
| `con.append` puts the table name into SQL unquoted (`"My Table"` is a syntax error) | [19](19-append.md) |
| Closing a file connection set as the default silently switches to an empty in-memory database | [20](20-default-connection.md) |
| `pintaildb.notebook(":memory:")` creates a file named `:memory:` | [25](25-notebook.md) |
| A Python function named like a built-in (`add`) is silently never called | [17](17-python-udfs.md) |
| Ctrl-C is noticed late while rows keep arriving; `read_all()` ignores it until the query ends | [22](22-interrupt-and-abort.md) |
| Running other work while a large `execute` result is open reads it all into memory (5.9 GB in one test) | [13](13-execute-and-cursor.md), [22](22-interrupt-and-abort.md) |
| `create("s.t")`/`insert_into("s.t")` quote the dotted name as one identifier | [18](18-saving-and-writing.md) |
| `write_*(append=True)` on a single Parquet file replaces it; `overwrite=False` treats the name as a glob | [18](18-saving-and-writing.md) |
| Python UDFs see TIMESTAMPTZ arguments in UTC, not the session time zone | [21](21-type-conversion.md) |
| **Fixed (Phase 513):** `close()`/`with` didn't checkpoint; the `.wal` file stayed until the object was collected | [23](23-connect.md) |
| No `con.checkpoint()`; `set_alias` names can't be used in `filter`; `for row in con` is ~40× slower than `fetchall()` | [24](24-small-pieces.md) |
| `show(max_rows=1)` prints "more than 1 rows" | [07](07-limit-and-show.md) |

**By design, but easy to trip over**

- A relation's first `fetchone()` runs the whole query; it doesn't stream ([06](06-fetchone-and-fetchmany.md)).
- `execute` with named (`$name`) parameters doesn't stream ([13](13-execute-and-cursor.md)).
- Filters are not pushed into DataFrame scans ([15](15-register-and-from_df.md)).
- `with pintaildb.connect(...)` rolls back an open transaction instead of committing
  ([14](14-executemany-and-transactions.md)).
- Threads sharing one connection (or the default connection) get each other's results; use a cursor per thread
  ([13](13-execute-and-cursor.md), [20](20-default-connection.md)).
