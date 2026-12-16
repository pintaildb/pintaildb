# join

A join works the same way as the other methods: it builds SQL, checks it without reading rows, and runs it once when
you fetch. The one difference is that a joined relation remembers how the join was built, so the methods you call
after it can still use names like `orders.cust`.

```python
o = con.table("orders")      # id, cust, amount
c = con.table("customers")   # id, city
j = o.join(c, "orders.cust = customers.id")
j.filter("amount > 10").aggregate("city, sum(amount) AS total", "city").fetchall()
# [('Pune', 50), ('Delhi', 30)]
```

## Step 1: Each relation has an alias

Every relation has a name it's called by in the SQL (its *alias*). `con.table("orders")` gets the alias `orders`.
Relations without a natural name (for example from `con.sql(...)`) get `unnamed_relation_N`, and you can set your own
with `set_alias("o")`.

`join` in [relation.rs](../../crates/pintaildb-python/src/relation.rs) puts both relations' SQL side by side, each
under its alias:

```sql
SELECT * FROM (SELECT * FROM "orders") AS "orders"
INNER JOIN (SELECT * FROM "customers") AS "customers"
ON orders.cust = customers.id
```

That's why the condition can say `orders.cust` and `customers.id`.

If both sides have the same alias, it raises an error. For example, `o.join(o, "id")` fails with
*Both relations have the alias "orders": give one another with set_alias()*.

## Step 2: How the condition and `how` are read

- **The condition string** (`is_using` in relation.rs):
  - If it is only column names (`"id"`, or `"a, b"`), it becomes `USING (id)`. The match is on columns with the same
    name on both sides:
    ```sql
    ... AS "o" INNER JOIN (...) AS "c" USING (id)
    ```
  - Anything else (`"orders.cust = customers.id"`) becomes `ON <condition>`.
- **`how=`** picks the join keyword (`join_kind`):

  | `how=` | SQL keyword |
  |---|---|
  | `inner` (the default) | `INNER JOIN` |
  | `left` | `LEFT JOIN` |
  | `right` | `RIGHT JOIN` |
  | `outer` or `full` | `FULL OUTER JOIN` |
  | `semi` | `SEMI JOIN` |
  | `anti` | `ANTI JOIN` |

  With `how="left"`, an order whose customer has no row comes back as `(4, 30, 70, None, None)`.

## Step 3: Methods after a join add to the same query

For other relations, `.filter()` wraps the previous SQL as `SELECT * FROM (previous) AS __relation WHERE ...`. After a
join, that would break two things:

1. **Duplicate column names.** Both sides have `id`, so `SELECT *` over the join gives two columns named `id`. Wrapped
   in a subquery, `id` becomes ambiguous.
2. **Hidden aliases.** Outside the subquery, `orders` and `customers` can't be seen any more, so
   `.filter("orders.amount > 10")` would fail.

So a joined relation keeps a `JoinScope` (in relation.rs): the `FROM ... JOIN ... ON ...` text, plus a list of `WHERE`
conditions. The next method adds to that same query instead of wrapping it.

| Call | SQL it makes |
|---|---|
| `o.join(c, ...)` | `SELECT * FROM <orders> JOIN <customers> ON ...` |
| `.filter("amount > 10")` | the same query + `WHERE (amount > 10)` |
| another `.filter(...)` | adds `AND (...)` to the `WHERE` |
| `.aggregate("city, sum(amount) AS total", "city")` | `SELECT city, sum(amount) AS total FROM <same join> WHERE (amount > 10) GROUP BY city` |
| `.project(...)` / `.sort(...)` | replace the `SELECT` list, or add `ORDER BY` |

After `aggregate`, `project` or `sort`, the result is an ordinary relation again. From then on, further calls (and
`limit`/`distinct` at any point) wrap it in `SELECT * FROM (...) AS __relation` as before.

## Step 4: Checking, running, and joins with `params=`

- `bind` prepares the SQL, so a mistake in the condition raises at the `join()` line. It also gives the columns:
  `['id', 'cust', 'amount', 'id', 'city']`. Both `id` columns are kept, because `SELECT *` over a join returns every
  column from both sides.
- `fetchall()` sends the whole SQL to the engine once.
- If both relations were made with `params=`, their values are combined. See
  [10-params-with-join-and-union.md](10-params-with-join-and-union.md).

## Step 5: What the optimizer does with it

The real `EXPLAIN` for the join + filter + aggregate:

```
Projection (city, total)
  └ Hash Group By            (city, sum(amount))
      └ Hash Join INNER      (id = cust)
          ├ Seq Scan customers   Projections: id, city      Filters: id <= 30
          └ Seq Scan orders      Projections: cust, amount  Filters: amount > 10
```

- **Subqueries removed.** The `(SELECT * FROM "orders")` wrappers are flattened into plain scans.
- **Filter moved below the join.** `amount > 10` is applied while reading `orders`, so fewer rows go into the join.
- **Only needed columns read.** `orders.id` is never read.
- **Hash join with sides chosen.** The optimizer picks which table to build the hash table from (here `customers`).
- **Extra filter on the other table.** `id <= 30` on `customers` was never written by you. `cust` in `orders` is at
  most 30, so customers above 30 can't match and are skipped while reading.

So the chained Python calls run the same plan as a hand-written
`SELECT city, sum(amount) FROM orders JOIN customers ON ... WHERE amount > 10 GROUP BY city`.
