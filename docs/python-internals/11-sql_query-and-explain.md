# sql_query and explain

`sql_query()` runs nothing: it returns the SQL string the relation has built up. `explain()` runs `EXPLAIN` over that
SQL and returns the plan as text.

```python
r = con.table("s").filter("amount > 50").aggregate("city, count(*) AS n", "city")
```

## sql_query

### Step 1: It returns the stored string

`sql_query` in [relation.rs](../../crates/pintaildb-python/src/relation.rs) is `self.relation.sql()`. A relation *is*
its SQL text:

```python
r.sql_query()
# SELECT city, count(*) AS n FROM (SELECT * FROM (SELECT * FROM "s") AS __relation WHERE amount > 50) AS __relation GROUP BY city
```

- **It costs nothing and runs nothing.** No query, no binding, the fetch position isn't touched.
- **It returns the text as built, not as optimized.** You see every `SELECT * FROM (...) AS __relation` layer; the
  flattening happens later, in the optimizer, which `explain()` shows.
- **It's what every read runs.** `fetchall`, `arrow`, `explain` and `show` all start from this string.

### Step 2: Markers stay as they are

```python
p = con.sql("SELECT * FROM s WHERE amount > ?", params=[90])
p.sql_query()                                # SELECT * FROM s WHERE amount > ?
con.sql(p.sql_query()).fetchall()            # Values were not provided for the following parameters: 1
con.execute(p.sql_query(), [90]).fetchall()  # 90 rows
```

The values live inside the relation, not in the text, so pass them again to rerun the string.

## explain

### Step 1: It runs EXPLAIN over that SQL

`explain()` in [relation.rs](../../crates/pintaildb-python/src/relation.rs):

1. Runs `EXPLAIN <sql_query()>` with `self.run`, binding the relation's values if it has any.
2. Fetches every row; `EXPLAIN` returns rows of `(explain_key, explain_value)`.
3. Joins the last column of each row with newlines and returns that as a `str`.

It returns a string, so use `print(r.explain())` to see the boxes:

```
Projection          city, n
  └ Hash Group By   Groups: city   count_star()
      └ Projection  (packs city into a small integer)
          └ Seq Scan s   Projections: city   Filters: amount > 50
```

This is the optimized plan: the nesting is gone and the filter sits in the scan.

### Step 2: It doesn't touch the fetch position

```python
f = con.table("s").order("id")
f.fetchone()   # (0, ...)
f.explain()
f.fetchone()   # (1, ...)  ← continues where it was
```

### Step 3: Plain EXPLAIN only

`explain()` takes no arguments, so there's no `EXPLAIN ANALYZE` (the plan run for real, with timings). Write it out:

```python
print(con.execute("EXPLAIN ANALYZE " + r.sql_query()).fetchall()[0][1])
```

### Step 4: EXPLAIN through a prepared statement (Phase 510)

A relation with values runs through a prepared statement (`prepare` + `execute`). Before Phase 510, preparing an
`EXPLAIN` sent it to the core binder, which binds no `EXPLAIN`, so all of these failed with
*EXPLAIN statements is not yet ported*:

- `p.explain()` on a relation with `params=`;
- `con.execute("EXPLAIN … ?", [90])`, and even `con.execute("EXPLAIN SELECT 1", [])`;
- `con.sql("EXPLAIN …")`, which prepares to learn the columns.

Now `prepare_statement` in [lib.rs of pintaildb-database](../../crates/pintaildb-database/src/lib.rs) handles it as the C++
baseline's `Binder::Bind(ExplainStatement &)` does: it binds the statement being explained (which checks it and types
its parameters), and gives the result as two VARCHAR columns, `explain_key` and `explain_value`. All the calls above
work. `PREPARE x AS EXPLAIN …` in SQL is still a parser error, as in the C++ baseline.
