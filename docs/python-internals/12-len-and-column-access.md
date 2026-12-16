# len(rel) and column access (rel.column)

`len(rel)` builds a `count(*)` query around the relation and runs it at once. `rel.city` builds a new relation holding
just that column and runs nothing until you read it.

```python
s = con.table("s")   # 1,000 rows: id, City, amount, filter, "my col"
```

## len(rel)

### Step 1: It wraps the SQL in count(*)

`__len__` in [relation.rs](../../crates/pintaildb-python/src/relation.rs):

1. Builds `SELECT count(*) FROM (<sql_query()>) AS __len`.
2. Runs it with `self.run` (binding the relation's values, if any).
3. Returns the single number.

```python
len(s.filter("amount > 50"))                                    # 490
len(con.sql("SELECT * FROM s WHERE amount > ?", params=[90]))   # 90
```

Only the count reaches Python.

### Step 2: It doesn't touch the fetch position

It always counts **all** rows, not the ones still to be fetched:

```python
r = s.order("id")
r.fetchmany(3)
len(r)          # 1000, not 997
r.fetchone()    # (3, ...)  ← continues where it was
```

### Step 3: bool(rel) also runs it

There's no `__bool__`, so Python uses `__len__` for truth tests. `if rel:` runs a count query each time:

```python
bool(s.filter("id < 0"))   # False
bool(s)                    # True
```

Nothing is cached; each `len()` or `if rel:` runs the query again.

### Step 4: What the optimizer does

**Counting a whole table** never scans it. `len(s)`, and even `len(s.order("id"))`, plans as:

```
Column Data Scan   ~1 row
```

The `ORDER BY` is dropped (order can't change a count), and `count(*)` is answered from the table's row count in its
statistics.

**Counting with a filter** reads only the filter's column:

```
Ungrouped Aggregate   count_star()
  └ Projection 42           ← a constant placeholder, no column read
      └ Projection 42
          └ Seq Scan s   Filters: amount > 50
```

## Column access: rel.city

### Step 1: Python calls __getattr__ only as a last resort

`__getattr__` in [relation.rs](../../crates/pintaildb-python/src/relation.rs) runs only when normal lookup finds
nothing, so methods and properties win:

- `s.filter` is the **method**, even though the table has a column named `filter`. Use `s.project("filter")`.
- The same holds for columns named `columns`, `types`, `limit`, `order`, `count`, and so on.

### Step 2: It checks the name, then projects that column

1. **It checks the name against the relation's columns,** case-insensitively (known from `bind`; no query runs).
2. **An unknown name raises `AttributeError`:** *'Relation' object has no attribute 'nope'*. So
   `hasattr(s, "nope")` is `False` and `hasattr(s, "amount")` is `True`.
3. **A known name becomes `project` of that one column,** quoted:

   ```sql
   SELECT "city" FROM (SELECT * FROM "s") AS __relation
   ```

The result is a normal relation, so everything chains:

```python
s.city.limit(2).fetchall()                    # [('c0',), ('c1',)]
s.amount.aggregate("sum(amount)").fetchall()  # [(49500,)]
len(s.amount.filter("amount > 98"))           # 10
```

### Step 3: Case and odd names

- **Any case works.** `s.city` and `s.CITY` both find `City`; the column keeps the name the table gave it
  (`['City']`).
- **Names that aren't Python identifiers** (spaces, dashes): use `getattr(s, "my col")`.

### Step 4: What it doesn't do

- **No square brackets.** `s["amount"]` raises *TypeError: 'pintaildb.Relation' object is not subscriptable*.
- **Columns aren't listed in `dir(rel)`,** so editors won't auto-complete them. `rel.columns` lists them.
