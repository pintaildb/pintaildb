# project and cross

`project` picks or computes columns. `cross` pairs every row of one relation with every row of another. Both build
SQL the same way as the other methods: checked without reading rows, run once when you fetch.

```python
p = con.table("p")   # id, name, price, qty:  (1,'pen',10,3) (2,'ink',4,0) (3,'pad',7,5)
z = con.table("z")   # size, mult:            ('S',1) ('L',2)
```

## project

### Step 1: The SQL it makes

`project(*exprs)` wraps the previous query and puts your expressions in the `SELECT` list (`project` in
[relation.rs of the pintaildb crate](../../crates/pintaildb/src/relation.rs)):

```python
p.project("name", "price * qty AS total", "upper(name) AS up")
```
```sql
SELECT name, price * qty AS total, upper(name) AS up FROM (SELECT * FROM "p") AS __relation
```

- Each argument is copied into the SQL as written: a column, an expression, a function call, anything with `AS name`.
- `select(...)` is the same method under another name.
- After a join, `project` doesn't wrap: it replaces the join query's `SELECT *` list (through its `JoinScope`).

### Step 2: Checking

`bind` prepares the SQL:

- **Names and types are known right away:** `['name', 'total', 'up']`, `['VARCHAR', 'INTEGER', 'VARCHAR']`.
- **A call with no arguments is refused:** `p.project()` → *project() needs at least one expression*.

### Step 3: Only the chosen columns are left

The next method wraps the projection, so it sees only the columns the projection kept:

| Chain | Result |
|---|---|
| `.project("name", "price * qty AS total").filter("total > 20")` | Works, using the new name: `[('pen', 30), ('pad', 35)]`. |
| `.project("name").filter("price > 5")` | Fails: *Referenced column "price" not found*. |

Filter before you project away the columns the filter needs.

### Step 4: What the optimizer does

```
Projection   name, total
  └ Filter   (price * qty) > 20
      └ Seq Scan p   Projections: name, price, qty
```

- **The name is replaced by its expression,** so the filter can sit below the projection.
- **Unused columns aren't read.** `id` is never read.
- **This filter isn't pushed into the scan.** The scan takes filters on a single column such as `price > 5`; this one
  uses two columns, so it stays as its own `Filter` right above the scan.
- **Unused expressions are dropped.** `up` is never computed if nothing uses it.

## cross

### Step 1: The SQL it makes

`cross(other)` puts both queries in one `FROM` with a comma (`cross_product` in relation.rs), naming them `__left` and
`__right`:

```python
p.project("name").cross(z)
```
```sql
SELECT * FROM (SELECT name FROM (SELECT * FROM "p") AS __relation) AS __left,
              (SELECT * FROM "z") AS __right
```

It returns every pair of rows: 3 × 2 = 6. The columns are `['name', 'size', 'mult']`, the left side's first.

Unlike `join`:

- **No condition.**
- **No alias check.** `p.cross(p)` is allowed: the sides are always `__left` and `__right`.
- **No `JoinScope`.** The next method wraps the result in `SELECT * FROM (...) AS __relation`.

If both relations have `params=`, their values are combined left side first, as for joins and unions.

### Step 2: After a cross, the aliases are gone

`__left` and `__right` are hidden inside the subquery, so later methods use plain column names:

```python
p.cross(z).filter("price * mult > 10")
# [(1, 'pen', 10, 3, 'L', 2), (3, 'pad', 7, 5, 'L', 2)]
```

**Same-named columns on both sides:** `p.cross(p).columns` is `['id', 'name', 'price', 'qty', 'id', 'name', 'price',
'qty']`. `.filter("id = 1")` raises no error and means the **left** `id`; the right `id` can't be reached by name. To
use both, `set_alias` each side and `join`, or rename with `project("id AS id2", ...)` before the cross.

### Step 3: What the optimizer does

**`cross` on its own** is a real `Cross Product` (cost grows with left rows × right rows), reading only the columns
used:

```
Cross Product
  ├ Seq Scan p   Projections: name
  └ Seq Scan z   Projections: size, mult
```

**A cross followed by an equality filter becomes a join.** For
`z.cross(con.sql("SELECT 2 AS mult2")).filter("mult = mult2")` → `[('L', 2, 2)]`:

```
Hash Join INNER   (mult = mult2)
  ├ Seq Scan z    Filters: mult >= 2
  └ Projection 2
      └ Dummy Scan
```

- The filter `mult = mult2` compares one column from each side, so it becomes the join condition of a hash join.
  `cross().filter(a = b)` costs the same as `join(other, "a = b")`.
- `mult >= 2` on `z` comes from the other side's values (`mult2` is always 2), so non-matching rows are skipped while
  reading.

A filter that doesn't compare the two sides with `=`, like `price * mult > 10`, can't become a hash join; it runs over
the full cross product.
