# INSERT, UPDATE, DELETE and MERGE

This page covers the statements that change the rows of a table: `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`
and `MERGE INTO`. How to create the tables themselves is in [CREATE, ALTER and DROP](ddl.md).

The examples on this page use one small table of products:

```sql
CREATE TABLE items (
    id    INTEGER PRIMARY KEY,
    name  VARCHAR,
    price DECIMAL(10, 2) DEFAULT 0,
    qty   INTEGER DEFAULT 1
);
```

## INSERT

```sql,no-run
INSERT [OR REPLACE | OR IGNORE] INTO table
    [BY NAME | BY POSITION] [(column, ...)]
    { VALUES (expr, ...) [, ...] | query | DEFAULT VALUES }
    [ON CONFLICT [(column, ...)]
        DO NOTHING | DO UPDATE SET column = expr, ... [WHERE condition]]
    [RETURNING expr, ...]
```

### VALUES

`VALUES` gives the rows to insert, one list of values per row, in the order of the table's columns. Separate
several rows with commas:

```sql
INSERT INTO items VALUES (1, 'pen', 1.50, 10);
INSERT INTO items VALUES (2, 'book', 12.00, 2), (3, 'lamp', 30.00, 1);
```

### Column list

A list of columns after the table name says which columns the values are for, in that order. Columns that
are not in the list get their default value, or NULL if they have none:

```sql
INSERT INTO items (id, name) VALUES (4, 'cup');
INSERT INTO items (name, id) VALUES ('mug', 5);
```

### DEFAULT values

The keyword `DEFAULT` in place of a value uses the column's default:

```sql
INSERT INTO items VALUES (6, 'bag', DEFAULT, DEFAULT);
SELECT * FROM items WHERE id >= 4;
```

```text
┌───────┬─────────┬───────────────┬───────┐
│  id   │  name   │     price     │  qty  │
│ int32 │ varchar │ decimal(10,2) │ int32 │
├───────┼─────────┼───────────────┼───────┤
│     4 │ cup     │          0.00 │     1 │
│     5 │ mug     │          0.00 │     1 │
│     6 │ bag     │          0.00 │     1 │
└───────┴─────────┴───────────────┴───────┘
```

`INSERT INTO t DEFAULT VALUES` inserts one row made only of default values.

### From a query

Any query can supply the rows. Its columns are matched to the table's columns by position:

```sql
INSERT INTO items SELECT 7, 'tray', 4.00, 3;
```

A `WITH` clause can come before `INSERT`:

```sql
WITH extra AS (SELECT 8 AS id, 'box' AS name, 3.00 AS price, 4 AS qty)
INSERT INTO items SELECT * FROM extra;
```

### BY NAME and BY POSITION

`BY NAME` matches the query's columns to the table's columns by name instead of position. The query may
leave columns out; they get their default value:

```sql
INSERT INTO items BY NAME SELECT 'cap' AS name, 9 AS id;
SELECT * FROM items WHERE id = 9;
```

```text
┌───────┬─────────┬───────────────┬───────┐
│  id   │  name   │     price     │  qty  │
│ int32 │ varchar │ decimal(10,2) │ int32 │
├───────┼─────────┼───────────────┼───────┤
│     9 │ cap     │          0.00 │     1 │
└───────┴─────────┴───────────────┴───────┘
```

`BY POSITION` is the default and matches columns by their order.

### RETURNING

`RETURNING` makes the statement return the rows it inserted, like a `SELECT`. It takes `*` or a list of
expressions:

```sql
INSERT INTO items VALUES (10, 'hat', 6.00, 2)
RETURNING id, price * qty AS total;
```

```text
┌───────┬───────────────┐
│  id   │     total     │
│ int32 │ decimal(18,2) │
├───────┼───────────────┤
│    10 │         12.00 │
└───────┴───────────────┘
```

## Conflicts with keys

An insert that would give two rows the same value of a `PRIMARY KEY` or `UNIQUE` column fails:

```sql
INSERT INTO items VALUES (1, 'pen', 2.00, 5);
```

```text
Constraint Error: Duplicate key "id: 1" violates primary key constraint.
```

The following forms say what to do instead. They need a primary key or unique constraint on the table.

### ON CONFLICT DO NOTHING

`ON CONFLICT DO NOTHING` skips the rows that would clash and inserts the others:

```sql
INSERT INTO items VALUES (3, 'lamp', 35.00, 1), (11, 'vase', 15.00, 1)
ON CONFLICT DO NOTHING
RETURNING *;
```

```text
┌───────┬─────────┬───────────────┬───────┐
│  id   │  name   │     price     │  qty  │
│ int32 │ varchar │ decimal(10,2) │ int32 │
├───────┼─────────┼───────────────┼───────┤
│    11 │ vase    │         15.00 │     1 │
└───────┴─────────┴───────────────┴───────┘
```

### ON CONFLICT DO UPDATE

`ON CONFLICT (column, ...) DO UPDATE SET ...` updates the existing row instead (an "upsert"). In the `SET`
expressions, `EXCLUDED.column` is the value the new row would have had, and a plain column name is the
existing row's value:

```sql
INSERT INTO items VALUES (3, 'lamp', 35.00, 1)
ON CONFLICT (id) DO UPDATE SET price = EXCLUDED.price, qty = qty + EXCLUDED.qty;
SELECT * FROM items WHERE id = 3;
```

```text
┌───────┬─────────┬───────────────┬───────┐
│  id   │  name   │     price     │  qty  │
│ int32 │ varchar │ decimal(10,2) │ int32 │
├───────┼─────────┼───────────────┼───────┤
│     3 │ lamp    │         35.00 │     2 │
└───────┴─────────┴───────────────┴───────┘
```

When several rows of one `INSERT` have the same key, they are applied one after the other, in the order of the
input. With `qty = qty + EXCLUDED.qty` each of them adds its amount, and with `price = EXCLUDED.price` the last
one wins. `RETURNING` gives such a row once, as it is at the end.

The list of conflict columns can be left out when the table has a primary key. A `WHERE` after the `SET`
list updates only the rows that meet it; the others are left as they are:

```sql
INSERT INTO items VALUES (3, 'lamp', 40.00, 1)
ON CONFLICT (id) DO UPDATE SET price = EXCLUDED.price
WHERE EXCLUDED.price > 100;
SELECT price FROM items WHERE id = 3;
```

```text
┌───────────────┐
│     price     │
│ decimal(10,2) │
├───────────────┤
│         35.00 │
└───────────────┘
```

### INSERT OR REPLACE and INSERT OR IGNORE

`INSERT OR REPLACE` is short for `ON CONFLICT DO UPDATE` that sets every column to the new value, and
`INSERT OR IGNORE` is short for `ON CONFLICT DO NOTHING`:

```sql
INSERT OR REPLACE INTO items VALUES (1, 'pen', 2.00, 5);
INSERT OR IGNORE INTO items VALUES (2, 'notebook', 0, 0);
SELECT * FROM items WHERE id <= 2;
```

```text
┌───────┬─────────┬───────────────┬───────┐
│  id   │  name   │     price     │  qty  │
│ int32 │ varchar │ decimal(10,2) │ int32 │
├───────┼─────────┼───────────────┼───────┤
│     1 │ pen     │          2.00 │     5 │
│     2 │ book    │         12.00 │     2 │
└───────┴─────────┴───────────────┴───────┘
```

## UPDATE

```sql,no-run
UPDATE table [AS alias] SET column = expr [, ...]
    [FROM other_tables]
    [WHERE condition]
    [RETURNING expr, ...]
```

`UPDATE` changes the columns named in `SET` in every row that meets the `WHERE` condition; without `WHERE`
it changes every row. The expressions can use the row's current values, `DEFAULT`, and subqueries:

```sql
UPDATE items SET qty = qty + 1 WHERE name = 'pen';
UPDATE items SET price = price * 1.1, qty = 0 WHERE id = 2 RETURNING *;
```

```text
┌───────┬─────────┬───────────────┬───────┐
│  id   │  name   │     price     │  qty  │
│ int32 │ varchar │ decimal(10,2) │ int32 │
├───────┼─────────┼───────────────┼───────┤
│     2 │ book    │         13.20 │     0 │
└───────┴─────────┴───────────────┴───────┘
```

### UPDATE ... FROM

`FROM` joins other tables into the update. The `WHERE` clause gives the join condition, and the `SET`
expressions can use the other tables' columns:

```sql
CREATE TABLE price_changes (id INTEGER, new_price DECIMAL(10, 2));
INSERT INTO price_changes VALUES (1, 1.75), (3, 28.00);

UPDATE items AS i
SET price = c.new_price
FROM price_changes AS c
WHERE i.id = c.id
RETURNING i.id, i.name, i.price;
```

```text
┌───────┬─────────┬───────────────┐
│  id   │  name   │     price     │
│ int32 │ varchar │ decimal(10,2) │
├───────┼─────────┼───────────────┤
│     1 │ pen     │          1.75 │
│     3 │ lamp    │         28.00 │
└───────┴─────────┴───────────────┘
```

## DELETE

```sql,no-run
DELETE FROM table [AS alias]
    [USING other_tables]
    [WHERE condition]
    [RETURNING expr, ...]
```

`DELETE` removes the rows that meet the `WHERE` condition; without `WHERE` it removes every row.
`RETURNING` returns the rows it removed:

```sql
DELETE FROM items WHERE qty = 0 RETURNING name;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ book    │
└─────────┘
```

### DELETE ... USING

`USING` joins other tables into the delete, as `FROM` does for `UPDATE`:

```sql
DELETE FROM items USING price_changes AS c
WHERE items.id = c.id AND c.new_price > 20;
SELECT id, name FROM items ORDER BY id;
```

```text
┌───────┬─────────┐
│  id   │  name   │
│ int32 │ varchar │
├───────┼─────────┤
│     1 │ pen     │
│     4 │ cup     │
│     5 │ mug     │
│     6 │ bag     │
│     7 │ tray    │
│     8 │ box     │
│     9 │ cap     │
│    10 │ hat     │
│    11 │ vase    │
└───────┴─────────┘
```

## TRUNCATE

`TRUNCATE` removes every row of a table. It is the same as `DELETE FROM` without a `WHERE`. The word `TABLE`
is optional:

```sql
TRUNCATE price_changes;
SELECT count(*) FROM price_changes;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            0 │
└──────────────┘
```

## MERGE INTO

```sql,no-run
MERGE INTO target [AS alias]
    USING source [AS alias]
    { ON condition | USING (column, ...) }
    WHEN MATCHED [AND condition] THEN
        { UPDATE SET ... | UPDATE BY NAME | UPDATE SET *
        | DELETE | DO NOTHING | ERROR }
    WHEN NOT MATCHED [BY TARGET] [AND condition] THEN
        { INSERT VALUES (...) | INSERT (column, ...) VALUES (...)
        | INSERT BY NAME | INSERT * | DO NOTHING | ERROR }
    WHEN NOT MATCHED BY SOURCE [AND condition] THEN
        { UPDATE SET ... | DELETE | DO NOTHING | ERROR }
    [RETURNING expr, ...]
```

`MERGE INTO` applies the rows of a source (a table or a query) to a target table in one statement. Each
source row is matched to target rows with the `ON` condition (or `USING (columns)`, for columns with the
same name on both sides). The `WHEN` clauses then say what to do:

- `WHEN MATCHED`: for a target row that has a matching source row: update it, delete it, do nothing, or
  stop with an error.
- `WHEN NOT MATCHED` (or `WHEN NOT MATCHED BY TARGET`): for a source row with no matching target row:
  insert it.
- `WHEN NOT MATCHED BY SOURCE`: for a target row that no source row matches: update or delete it.

Each `WHEN` can have an extra `AND` condition. The clauses are tried in order, and the first one whose
condition holds is used.

```sql
CREATE TABLE stock (id INTEGER PRIMARY KEY, qty INTEGER);
INSERT INTO stock VALUES (1, 10), (2, 5);
CREATE TABLE delivery (id INTEGER, qty INTEGER);
INSERT INTO delivery VALUES (1, 3), (2, -5), (3, 7);

MERGE INTO stock USING delivery ON stock.id = delivery.id
WHEN MATCHED AND stock.qty + delivery.qty <= 0 THEN DELETE
WHEN MATCHED THEN UPDATE SET qty = stock.qty + delivery.qty
WHEN NOT MATCHED THEN INSERT VALUES (delivery.id, delivery.qty);

SELECT * FROM stock ORDER BY id;
```

```text
┌───────┬───────┐
│  id   │  qty  │
│ int32 │ int32 │
├───────┼───────┤
│     1 │    13 │
│     3 │     7 │
└───────┴───────┘
```

### BY NAME and *

`INSERT BY NAME` and `UPDATE BY NAME` match the source's columns to the target's by name. `INSERT *` and
`UPDATE SET *` take every column from the source, by position:

```sql
MERGE INTO stock AS s
USING (SELECT 4 AS id, 1 AS qty) AS d USING (id)
WHEN MATCHED THEN UPDATE BY NAME
WHEN NOT MATCHED THEN INSERT BY NAME;

MERGE INTO stock AS s
USING (SELECT 3 AS id, 8 AS qty) AS d ON s.id = d.id
WHEN MATCHED THEN UPDATE SET *
WHEN NOT MATCHED THEN INSERT *;

SELECT * FROM stock ORDER BY id;
```

```text
┌───────┬───────┐
│  id   │  qty  │
│ int32 │ int32 │
├───────┼───────┤
│     1 │    13 │
│     3 │     8 │
│     4 │     1 │
└───────┴───────┘
```

### RETURNING

`MERGE` can return the rows it inserted, updated or deleted:

```sql
MERGE INTO stock AS s
USING (SELECT 5 AS id, 9 AS qty) AS d ON s.id = d.id
WHEN NOT MATCHED THEN INSERT (id, qty) VALUES (d.id, d.qty)
RETURNING *;
```

```text
┌───────┬───────┐
│  id   │  qty  │
│ int32 │ int32 │
├───────┼───────┤
│     5 │     9 │
└───────┴───────┘
```

### ERROR

`THEN ERROR` stops the statement with an error, and nothing it did is kept. Use it to check that the source
holds only rows you expect. An expression after `ERROR` adds a message:

```sql
MERGE INTO stock AS s
USING (SELECT 1 AS id) AS d ON s.id = d.id
WHEN MATCHED THEN ERROR 'id ' || d.id || ' is already in stock';
```

```text
Constraint Error: Merge error condition WHEN MATCHED: id 1 is already in stock
```

## Run a statement on every change

A [trigger](triggers.md) runs a statement of yours whenever rows of a table are inserted, updated or deleted, for example to
keep a log.

## Rows changed

`INSERT`, `UPDATE`, `DELETE` and `MERGE` without `RETURNING` print nothing in the shell. To see how many rows
each statement changed, turn on `.changes` (see [The shell](../interfaces/shell.md)). It prints the rows the
statement changed and the total changed since the shell started:

```sql
.changes on
UPDATE stock SET qty = qty + 1 WHERE id > 1;
.changes off
```

```text
changes:   3   total_changes: 30
```

With `RETURNING`, the statement returns the changed rows themselves, so `count(*)` over them is not needed.
