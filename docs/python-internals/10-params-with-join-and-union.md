# params with join and union

A relation made with `con.sql(query, params=...)` keeps its SQL (markers such as `?` still in it) and the values you
gave. When you join or union two such relations, the two SQL texts are pasted together, so the combined relation needs
both sets of values in the order its markers now appear. `Values::combine` builds that list, and refuses the cases it
can't number safely.

```python
o: id, cust, amount   (1,10,5) (2,10,50) (3,20,30) (4,30,70)
c: id, city           (10,'Pune') (20,'Delhi') (30,'Agra')
```

## Step 1: What a relation made with params keeps

```python
big = con.sql("SELECT * FROM o WHERE amount > ?", params=[20])
```

The SQL keeps its `?`. The value is converted once and stored next to it as `Values` (in
[relation.rs](../../crates/pintaildb-python/src/relation.rs)):

| Kind | Markers | How the values are stored |
|---|---|---|
| `None` | none | (no values) |
| `Positional` | `?`, `$1`, `?1` | a list, plus a flag for whether the SQL has a numbered marker (`$1`, `?1`) |
| `Named` | `$name` | a map from name (lower case) to value |

- **Binding needs the values.** A column's type can depend on its value: `SELECT ? AS x` is `DOUBLE` with `1.5` and
  `VARCHAR` with `'a'`. So `bind` runs `SELECT * FROM (<sql>) AS __params LIMIT 0` with the values, which gives the
  types without reading rows.
- **Every read binds the values again.** `Values::run` prepares the SQL and executes it with the stored values, so a
  later read sees new rows in the table.

## Step 2: Join and union paste the SQL left side first

| Call | SQL |
|---|---|
| `big.union(small)` | `(SELECT * FROM o WHERE amount > ?) UNION ALL (SELECT * FROM o WHERE amount < ?)` |
| `big.join(pune, "cust = c.id")` | `SELECT * FROM (SELECT … amount > ?) AS "o" INNER JOIN (SELECT … city = ?) AS "c" ON cust = c.id` |
| `except_`, `intersect` | `(left) EXCEPT (right)`, `(left) INTERSECT (right)` |
| `cross` | `SELECT * FROM (left) AS __left, (right) AS __right` |

Each goes through `derive(..., Some(other))`, which calls `Values::combine(left, right)`.

A relation from `con.sql(...)` is called `unnamed_relation_N`, so give it an alias (`.set_alias("c")`) before using
`c.id` in a join condition.

## Step 3: How the values are combined

| Left | Right | Result |
|---|---|---|
| no values | any | the other side's values, unchanged |
| `?` list | `?` list | **left's list, then right's**: `[20] + ['Pune']` = `[20, 'Pune']` |
| named | named | **merged**; an error if the same name has two different values |
| any numbered `$1` / `?1` | anything with values | **error** |
| by position | by name | **error** |

**`?` markers.** A `?` is numbered by its place in the text, and the left side's markers come first, so joining the
lists in order lines every value up with its marker. `big.join(pune, …)` gives `[(2, 10, 50, 10, 'Pune')]`.
`big.union(big)` works too: two `?` and the values `[20, 20]`.

**Named markers** are merged. The same name with the same value is shared; with different values:

```
InvalidInputException: The parameter $min is given different values by the two relations being combined
```

**Numbered markers.** `$1` on both sides would both mean the first value, and the code doesn't rewrite SQL, so it
refuses whenever either side is numbered, even `num.union(num)`:

```
Two relations made with params= can't be combined when one has a numbered parameter ($1, ?1); use ? or named parameters
```

This only applies when **both** sides have values: `num.union(con.table("o"))` works.

**Mixing `?` and names** is refused: *A relation with parameters by position can't be combined with one with
parameters by name*.

All of these errors are raised at the `join()`/`union()` line, before any query runs.

## Step 4: Methods after a join or union add no values

`filter`, `aggregate`, `order`, `limit`, `project` keep the values unchanged; their text goes *after* the existing
markers, so no position changes. You can't add a new value later:

```
big.filter("amount < ?")
→ Values were not provided for the following parameters: 2
```

Put every value in the `con.sql(...)` that creates the relation.

## Other limits

- **No views.** `create_view` refuses a relation with values: *A view can't keep the values given with params=; make
  the view from a query without them.*
- **No naming it in a query.** A relation with values can't be used by name inside another query
  (`con.sql("SELECT * FROM rel")`) yet.
