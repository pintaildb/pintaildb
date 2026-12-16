# order and distinct

`order` and `distinct` wrap the previous query in one more layer of SQL, like `filter`. Nothing is read until you
fetch. For `order`, what happens next depends on what follows it, and `.order().limit(n)` gets a faster plan.

```python
s = con.table("s")   # city, amount:
# ('Pune',5) ('Delhi',50) ('Pune',30) ('Agra',NULL) ('Delhi',50)
```

## Step 1: The SQL they make

Both use the `over` helper in [relation.rs of the pintaildb crate](../../crates/pintaildb/src/relation.rs):

| Call | SQL it makes |
|---|---|
| `s.order("amount DESC")` | `SELECT * FROM (SELECT * FROM "s") AS __relation ORDER BY amount DESC` |
| `s.sort("city", "amount DESC")` | `... ORDER BY city, amount DESC` |
| `s.distinct()` | `SELECT DISTINCT * FROM (SELECT * FROM "s") AS __relation` |

- **`order(expr)` and `sort(*exprs)`** do the same thing. `order` takes one string, which can hold several terms;
  `sort` takes each term as its own argument. The text is copied straight into `ORDER BY`, so `DESC`, `NULLS FIRST`
  and any expression work.
- **NULLs sort last by default**, ascending and descending. Write `NULLS FIRST` to change that.
- **`distinct()` takes no arguments.** It compares whole rows. For the distinct values of some columns, `project`
  first:

  ```python
  s.project("city").distinct()   # ('Agra',) ('Delhi',) ('Pune',)
  ```

**After a join**, `sort` doesn't wrap: it adds `ORDER BY` to the join's own query (through its `JoinScope`), so
`orders.amount`-style names still work. `distinct` and `limit` after a join wrap as usual.

## Step 2: Checking

`bind` prepares the SQL, so a bad column fails at the `order()` line:

```
s.order("nope")
→ BinderException: Referenced column "nope" not found in FROM clause!
  Candidate bindings: "amount"
```

## Step 3: Order goes last (or right before limit)

Because every method wraps the previous one, `order` is just an inner subquery to whatever you call next:

| Chain | SQL | Order kept? |
|---|---|---|
| `.order(...).limit(2)` | `SELECT * FROM (... ORDER BY amount DESC) AS __relation LIMIT 2` | Yes: this is "top N". |
| `.order(...).filter("amount > 10")` | `SELECT * FROM (... ORDER BY ...) AS __relation WHERE amount > 10` | It came out sorted, but see below. |
| `.distinct().order("city")` | `SELECT * FROM (SELECT DISTINCT ...) AS __relation ORDER BY city` | Yes. |

SQL doesn't promise that a subquery's `ORDER BY` survives the query around it. A filter happens to keep rows in their
order; `aggregate`, `distinct`, `join` and `union` do not. So put `order`/`sort` at the end, with only `limit` after it.

## Step 4: What the optimizer does

**`distinct()`** becomes a group-by on every column, with no aggregates:

```
Hash Group By        ← groups on (city, amount)
  └ Seq Scan s
```

NULLs count as equal here, so `('Agra', None)` appears once.

**`order()` on its own** is a full sort: an `Order By` operator over all rows.

**`order().limit(n)`** becomes a Top N with late materialization. The plan for `s.order("amount DESC").limit(2)`:

```
Order By amount DESC
  └ Hash Join SEMI  (rowid = rowid)
      ├ Seq Scan s                     Projections: city, amount
      └ Top N 2  (amount DESC)
          └ Seq Scan s                 Projections: amount
                                       Filters: Dynamic Filter (amount)
```

1. **Top N instead of a full sort.** It keeps only the best 2 rows seen so far.
2. **Reads only the sort column first.** The right side reads just `amount` (and each row's `rowid`).
3. **Dynamic filter.** As the top 2 fill up, the current cut-off is pushed into the scan, so rows that can't beat it
   are skipped while reading.
4. **Fetches the full rows last.** The semi join on `rowid` reads `city` only for those 2 rows; the final `Order By`
   sorts just those.

On a wide table this saves a lot, because most columns are read only for the n rows you get back. The extra
`Projection` nodes (`__internal_compress_string…`, `CAST(… AS TINYINT)`) only pack values into smaller types for the
sort or hash table and unpack them afterwards.
