# Relations: filter, aggregate and limit

Each call like `.filter()`, `.aggregate()` or `.limit()` only builds a bigger SQL string. Nothing runs until you ask
for rows. Then the whole string runs once as a normal SQL query, and the optimizer merges it into one simple plan.

```python
con.execute("CREATE TABLE t AS SELECT range AS i FROM range(10)")
rel = con.table("t").filter("i > 2").aggregate("i % 2 AS odd, count(*) AS n", "i % 2").limit(5)
rel.fetchall()   # [(1, 4), (0, 3)]
```

## Step 1: Each method wraps the previous SQL

A relation is just a SQL string: `struct Relation { sql: String }` in
[relation.rs of the pintaildb crate](../../crates/pintaildb/src/relation.rs). Each method puts the previous query
inside a subquery called `__relation` (with the `over` helper) and adds one clause around it:

| Call | SQL it makes |
|---|---|
| `con.table("t")` | `SELECT * FROM "t"` |
| `.filter("i > 2")` | `SELECT * FROM (<previous>) AS __relation WHERE i > 2` |
| `.aggregate(...)` | `SELECT i % 2 AS odd, count(*) AS n FROM (<previous>) AS __relation GROUP BY i % 2` |
| `.limit(5)` | `SELECT * FROM (<previous>) AS __relation LIMIT 5 OFFSET 0` |

So after the three calls, `rel.sql_query()` gives this nested query:

```sql
SELECT * FROM (
  SELECT i % 2 AS odd, count(*) AS n FROM (
    SELECT * FROM (SELECT * FROM "t") AS __relation WHERE i > 2
  ) AS __relation GROUP BY i % 2
) AS __relation LIMIT 5 OFFSET 0
```

None of the methods change the old relation; each returns a new one. That's why you can keep
`base = con.table("t")` and build several different queries from it.

## Step 2: Each new relation is checked, but no rows are read

Every method goes through `derive` → `bind` in [relation.rs](../../crates/pintaildb-python/src/relation.rs). `bind`
**prepares** the SQL without running it. That does two things:

- **Errors show up right away.** A wrong column name in `.filter("x > 2")` raises at that line, not later when you
  fetch.
- **Column names and types are known.** That's how `rel.columns` and `rel.types` work before any query runs.

If the relation has `params=`, `bind` runs `SELECT * FROM (...) LIMIT 0` instead, which works out the types without
reading any rows (see [10-params-with-join-and-union.md](10-params-with-join-and-union.md)).

## Step 3: Fetching rows runs the query once

`fetchall()`, `df()`, `arrow()`, `show()` and the other readers call `take` in
[relation.rs](../../crates/pintaildb-python/src/relation.rs). It sends the whole nested SQL to the connection as one
query. The normal engine path does the rest: parse → bind → optimize → physical plan → run. The Python layer adds no
special processing of its own.

## Step 4: The optimizer removes the nesting

The nested subqueries don't cost anything. This is the actual `EXPLAIN` for that query:

```
Limit 5
  └ Perfect Hash Group By   (groups: i % 2, count_star())
      └ Seq Scan t          (Filters: i > 2, Projections: i)
```

- All the `SELECT * FROM (...)` layers are flattened away.
- The filter `i > 2` is pushed down into the table scan, so rows that fail it are dropped while the table is read.
- Only column `i` is read (projection pushdown).
- The aggregate uses a perfect-hash group-by, because `i % 2` has only a few possible values.

So the chained version runs the same plan you'd get by writing
`SELECT i % 2 AS odd, count(*) FROM t WHERE i > 2 GROUP BY 1 LIMIT 5` yourself.

## Two details

- **Order of calls matters.** The order is the order the clauses run in: `.filter().aggregate()` filters rows before
  grouping (like `WHERE`). `.aggregate().filter("n > 3")` filters the groups afterwards (like `HAVING`).
- **Fetching again runs the query again.** Results aren't cached. After the last row is read, the next `fetchall()`
  runs the SQL again, so it sees any new data in the table.

See also: [08-aggregate.md](08-aggregate.md) and [07-limit-and-show.md](07-limit-and-show.md) for more on those two
methods.
