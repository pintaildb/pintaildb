# aggregate

`aggregate` wraps the previous query in one `SELECT … GROUP BY`. It's checked without reading rows and runs once
when you fetch. Calling `.filter()` afterwards does the job of SQL's `HAVING`.

```python
s = con.table("s")   # id 0..999, city 'c0'/'c1'/'c2', kind 0/1, amount
```

## Step 1: The SQL it makes

`aggregate(aggr_expr, group_expr=None)` (`aggregate` in
[relation.rs of the pintaildb crate](../../crates/pintaildb/src/relation.rs)) puts your expressions in the `SELECT`
list and your groups in `GROUP BY`:

| Call | SQL it makes |
|---|---|
| `s.aggregate("sum(amount) AS total, count(*) AS n")` | `SELECT sum(amount) AS total, count(*) AS n FROM (...) AS __relation` |
| `s.aggregate(["city", "kind", "avg(amount) AS avg"], ["city", "kind"])` | `SELECT city, kind, avg(amount) AS avg FROM (...) AS __relation GROUP BY city, kind` |

- **Each argument can be a string or a list of strings.** A list is joined with commas (`expressions` in
  [relation.rs](../../crates/pintaildb-python/src/relation.rs)).
- **Without `group_expr`, all rows form one group.** No `GROUP BY` is written, and you get one row: `[(49500, 1000)]`.
- **Any aggregate SQL works:** `count(DISTINCT kind)`, `max(amount) - min(amount) AS spread`, and so on.
- **After a join,** `aggregate` writes `SELECT … FROM <the join> WHERE … GROUP BY …` through the `JoinScope`, so
  `orders.amount`-style names still work (see [02-join.md](02-join.md)).

## Step 2: Checking, and the mistakes it catches

| Call | Error, at the `aggregate()` line |
|---|---|
| `s.aggregate("city, sum(amount)")` (forgot the group) | *column "city" must appear in the GROUP BY clause or must be part of an aggregate function* |
| `s.aggregate("city, amount", "city")` (plain column, not grouped) | the same, for `amount` |

**Group columns are not added to the output for you.** `s.aggregate("count(*) AS n", "city")` has the columns `['n']`
and returns `[(334,), (333,), (333,)]`. To see the group, list it in `aggr_expr` too: `"city, count(*) AS n"`.

## Step 3: A filter afterwards works on the groups

```python
s.aggregate("city, count(*) AS n", "city").filter("n > 333")     # [('c0', 334)]
```
```sql
SELECT * FROM (SELECT city, count(*) AS n FROM (...) GROUP BY city) AS __relation WHERE n > 333
```

| Chain | Acts like |
|---|---|
| `.filter(...).aggregate(...)` | `WHERE`: filters rows, then groups them |
| `.aggregate(...).filter(...)` | `HAVING`: groups, then filters the groups |

## Step 4: What the optimizer does

**No groups → `Ungrouped Aggregate`** (one running total per aggregate, no hash table):

```
Ungrouped Aggregate   sum_no_overflow(amount), count_star()
  └ Seq Scan s        Projections: amount
```

- Only needed columns are read.
- `sum` became `sum_no_overflow`: the statistics show the sum can't overflow, so a faster version skips the check.

**Groups → `Hash Group By`** (one hash-table entry per group):

```
Projection          city, kind, avg
  └ Hash Group By   Groups: city, kind   Aggregates: avg(amount)
      └ Projection  (packs city and kind into smaller types)
          └ Seq Scan s   Projections: city, kind, amount
```

When the group keys are small integers with a known range (such as `i % 2`), the optimizer uses a
**`Perfect Hash Group By`**: each group gets a fixed slot in an array, so no hashing is needed.

**A filter after an aggregate goes where it can:**

- **On an aggregate value** (`n > 333`): the filter stays above the `Hash Group By`, because `n` only exists after
  grouping.
- **On a group column** (`.filter("city = 'c0'")`): it's moved down into the table scan (`Filters: city = 'c0'`), so
  only about 334 of 1,000 rows are read and grouped. Removing other cities first can't change c0's totals.
