# union, except_ and intersect

These three put the two relations' SQL side by side with a set keyword between them. As with the other methods, the
result is checked without reading rows and runs once when you fetch.

```python
a = con.table("a")   # id, name:    (1,'x') (2,'y') (2,'y') (3,'z')
b = con.table("b")   # key, label:  (2,'y') (4,'w')
```

## Step 1: The two queries side by side

All three call one helper, `set_operation` in [relation.rs of the pintaildb crate](../../crates/pintaildb/src/relation.rs),
which writes `(left) KEYWORD (right)`:

| Call | SQL it makes |
|---|---|
| `a.union(b)` | `(SELECT * FROM "a") UNION ALL (SELECT * FROM "b")` |
| `a.except_(b)` | `(SELECT * FROM "a") EXCEPT (SELECT * FROM "b")` |
| `a.intersect(b)` | `(SELECT * FROM "a") INTERSECT (SELECT * FROM "b")` |

They nest. `a.union(b).except_(b)` becomes:

```sql
((SELECT * FROM "a") UNION ALL (SELECT * FROM "b")) EXCEPT (SELECT * FROM "b")
```

The method is called `except_` with an underscore because `except` is a reserved word in Python.

Unlike `join`, there's no alias handling and no `JoinScope`. Columns are matched **by position**, not by name.

## Step 2: What each one returns

| Call | Result | Why |
|---|---|---|
| `a.union(b)` | `(1,'x') (2,'y') (2,'y') (2,'y') (3,'z') (4,'w')` | It is `UNION ALL`, so duplicates are kept. |
| `a.union(b).distinct()` | `(1,'x') (2,'y') (3,'z') (4,'w')` | To remove duplicates, add `.distinct()`. |
| `a.except_(b)` | `(1,'x') (3,'z')` | Plain `EXCEPT` removes duplicates: both copies of `(2,'y')` are gone. |
| `a.intersect(b)` | `(2,'y')` | Plain `INTERSECT` also removes duplicates. |

`union` keeps duplicates, while `except_` and `intersect` remove them.

## Step 3: Checking, and the column names

`bind` prepares the combined SQL, as for every relation:

- **Column names come from the left side.** `a.union(b).columns` is `['id', 'name']`; `b`'s names disappear.
- **Column counts must match.** `a.union(b.project("key"))` fails at that line with
  *Binder Error: Set operations can only apply to expressions with the same number of result columns*.
  If the column *types* differ, the engine casts both sides to a common type, as it does in SQL.

If both relations have `params=`, their values are combined in order, left side first
(see [10-params-with-join-and-union.md](10-params-with-join-and-union.md)).

## Step 4: Methods after a set operation wrap it

A set-operation result is an ordinary relation, so the next method wraps it:

```python
a.union(b).filter("id > 1")
```
```sql
SELECT * FROM ((SELECT * FROM "a") UNION ALL (SELECT * FROM "b")) AS __relation WHERE id > 1
```

The filter uses the left side's name, `id`. It still applies to `b`'s rows, through `b`'s first column `key`.

## Step 5: What the optimizer does

**Union with a filter** (with `b` holding `(0,'v')` and `(4,'w')`):

```
Union
  ├ Seq Scan a   Filters: id > 1
  └ Seq Scan b   Filters: key > 1
```

The filter is copied into **both** sides and renamed for each, so rows are dropped while each table is read. When a
side's min/max statistics prove every row passes, its copy of the filter is dropped entirely.

**Except** is rewritten as an anti join followed by a group-by:

```
Projection
  └ Hash Group By            ← removes duplicates
      └ Hash Join ANTI       (a.id = b.key AND a.name = b.label)
          ├ Seq Scan a
          └ Seq Scan b
```

- The **anti join** keeps the rows of `a` that have no matching row in `b`, comparing every column.
- The **group by** with no aggregates removes duplicates, as plain `EXCEPT` requires.
- The projections around it only pack values into smaller types for the hash table and unpack them afterwards.

`INTERSECT` is planned the same way, with a **semi join** (keep the rows of `a` that *do* have a match).

Both joins compare whole rows, and the match is null-safe: a `NULL` in `a` matches a `NULL` in `b`. That is how SQL's
set operations treat NULLs, unlike `=` in a join condition.
