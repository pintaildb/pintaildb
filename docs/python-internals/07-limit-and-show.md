# limit and show

`limit` wraps the query in one more layer of SQL, like the other methods. `show()` reads rows, but with its own
query, separate from `fetchone`/`fetchmany`.

```python
s = con.table("s")   # id 0..999, city 'c0'/'c1'/'c2', amount
```

## limit

### Step 1: The SQL it makes

`limit(n, offset=0)` wraps the previous query (`limit` in
[relation.rs of the pintaildb crate](../../crates/pintaildb/src/relation.rs)):

| Call | SQL it makes |
|---|---|
| `s.limit(3)` | `SELECT * FROM (SELECT * FROM "s") AS __relation LIMIT 3 OFFSET 0` |
| `s.order("id").limit(3, offset=5)` | `SELECT * FROM (... ORDER BY id) AS __relation LIMIT 3 OFFSET 5` → rows 5, 6, 7 |

- **`OFFSET` is always written,** as `OFFSET 0` when you don't give one.
- **Both numbers must be unsigned.** `s.limit(-1)` fails in Python before any SQL is built:
  *OverflowError: can't convert negative int to unsigned*.
- **After a join, `limit` wraps** as usual (no `JoinScope`).

### Step 2: Each later call works on the limited rows

| Chain | Result |
|---|---|
| `s.order("id").limit(5).filter("amount > 20")` | Takes the first 5 rows, *then* filters them: `[(3,'c0',21), (4,'c1',28)]`. |
| `s.limit(10).limit(3, 2)` | Rows 2, 3, 4: the inner limit picks 10, the outer skips 2 and keeps 3. |
| `s.limit(3)` with no `order` | *Some* 3 rows. Without `order`, SQL doesn't promise which. |

Filter before `limit`, and put `order` right before `limit`.

### Step 3: What the optimizer does

```
Limit 3
  └ Seq Scan s
```

The limit stops asking the scan for data once it has 3 rows, so most of the table is never read.

`order` + `limit` becomes Top N, with the offset in the same operator (`Top: 3, Offset: 5`); see
[04-order-and-distinct.md](04-order-and-distinct.md).

## show

### Step 1: show runs its own query

`show(max_rows=20)` calls `render` in [relation.rs](../../crates/pintaildb-python/src/relation.rs), which wraps the
relation's SQL once more:

```sql
SELECT * FROM (<the relation's SQL>) AS __show LIMIT 21      -- max_rows + 1
```

It asks for **one more** row than it shows, to tell whether there are more:

| Rows returned | Last line printed |
|---|---|
| more than `max_rows` | `(more than 20 rows; first 20 shown)` |
| `max_rows` or fewer | `(N rows)` |

That costs at most one extra row. It never counts the whole result.

### Step 2: It doesn't touch the fetch position

`render` keeps its result to itself; it never touches the stored result that `fetchone`/`fetchmany` read from:

```python
r = s.order("id")
r.fetchone()            # (0, 'c0', 0)
r.show(max_rows=1)      # prints row 0
r.fetchone()            # (1, 'c1', 7)   ← continues where it was
```

But it also runs the query every time you call it, and it returns `None` (it only prints).

### Step 3: Building the table

`text_table` in relation.rs builds the box:

```
┌────────┬─────────┬────────┐
│   id   │  city   │ amount │
│ bigint │ varchar │ bigint │
├────────┼─────────┼────────┤
│      0 │ c0      │      0 │
│      1 │ c1      │      7 │
│      2 │ c2      │     14 │
└────────┴─────────┴────────┘
(more than 3 rows; first 3 shown)
```

- **Two header lines:** the column names, then their types in lower case (both known from `bind`).
- **Each value is converted with Python's `str()`;** `None` shows as `NULL`.
- **Numbers align right, everything else left.** Each column is as wide as its widest cell, name or type.

### Step 4: Printing a relation in the REPL uses show

`__repr__` and `__str__` call the same `render` with 20 rows. Typing `rel` at the prompt, or `print(rel)`, runs the
query and prints this table.

### Step 5: What the optimizer does with show

The extra `LIMIT 21` is just another limit: `s.show()` reads only the first 21 rows of the table. Over
`order("id").limit(3, offset=5)`, the plan is `Limit 21` on top of the Top N, which costs nothing extra.

## Gotchas

- With `max_rows=1` the last line reads "(more than 1 rows; first 1 shown)": a plural for one row.
