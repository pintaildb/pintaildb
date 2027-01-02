# Triggers

A trigger is a statement that runs on its own whenever rows of a table are inserted, updated or deleted. Use one to
keep a log of changes, to keep totals up to date, or to refuse rows that break a rule.

The examples on this page use two tables, the stock of a shop and a log of what happens to it:

```sql
CREATE TABLE stock (id INTEGER, item VARCHAR, qty INTEGER);
CREATE TABLE stock_log (action VARCHAR, item VARCHAR, old_qty INTEGER, new_qty INTEGER);
```

## CREATE TRIGGER

This trigger writes every new row of `stock` to the log:

```sql
CREATE TRIGGER log_insert AFTER INSERT ON stock
REFERENCING NEW TABLE AS added
FOR EACH STATEMENT
INSERT INTO stock_log SELECT 'added', item, NULL, qty FROM added;
```

From now on, an `INSERT` into `stock` fills the log too:

```sql
INSERT INTO stock VALUES (1, 'pen', 10), (2, 'paper', 50), (3, 'glue', 5);
SELECT * FROM stock_log ORDER BY item;
```

```text
┌─────────┬─────────┬─────────┬─────────┐
│ action  │  item   │ old_qty │ new_qty │
│ varchar │ varchar │  int32  │  int32  │
├─────────┼─────────┼─────────┼─────────┤
│ added   │ glue    │    NULL │       5 │
│ added   │ paper   │    NULL │      50 │
│ added   │ pen     │    NULL │      10 │
└─────────┴─────────┴─────────┴─────────┘
```

The general form is:

```sql,no-run
CREATE [OR REPLACE] TRIGGER [IF NOT EXISTS] name
{BEFORE | AFTER} {INSERT | DELETE | UPDATE [OF column, ...]} ON table
[REFERENCING [NEW TABLE AS name] [OLD TABLE AS name]]
[FOR EACH {STATEMENT | ROW}]
statement;
```

| Part | What it says |
|---|---|
| `BEFORE`, `AFTER` | whether the trigger runs before or after the change is made |
| `INSERT`, `DELETE`, `UPDATE` | which kind of change it waits for; for more than one kind, create a trigger for each |
| `UPDATE OF column, ...` | only an `UPDATE` that sets one of these columns |
| `REFERENCING` | names for the rows that changed, see [below](#the-rows-that-changed) |
| `FOR EACH STATEMENT` | once per statement, however many rows it changes; the default |
| `FOR EACH ROW` | once for each row that changes, see [below](#for-each-row) |
| `statement` | one `INSERT`, `UPDATE`, `DELETE` or `MERGE INTO`, which can start with `WITH` |

An `INSERT` with `ON CONFLICT DO UPDATE`, and an `INSERT OR REPLACE`, set off the triggers for `INSERT` and those for
`UPDATE`, whether or not a row conflicts. The triggers for `UPDATE` see the rows that were updated, each once.

A trigger belongs to its table. Two tables can have triggers of the same name, but one table can't, even for different
kinds of changes.

## The rows that changed

A trigger with `AFTER` and `FOR EACH STATEMENT` can read the rows that the statement changed, as if they were a table. You
choose the name:

| Kind of change | `NEW TABLE AS` | `OLD TABLE AS` |
|---|---|---|
| `INSERT` | the new rows | |
| `UPDATE` | the rows after the change | the rows before it |
| `DELETE` | | the deleted rows |

An `UPDATE` can have both. Join them on a key to see what changed in each row:

```sql
CREATE TRIGGER log_update AFTER UPDATE ON stock
REFERENCING OLD TABLE AS before NEW TABLE AS after
FOR EACH STATEMENT
INSERT INTO stock_log
SELECT 'changed', after.item, before.qty, after.qty
FROM before JOIN after USING (id);
CREATE TRIGGER log_delete AFTER DELETE ON stock
REFERENCING OLD TABLE AS removed
FOR EACH STATEMENT
INSERT INTO stock_log SELECT 'removed', item, qty, NULL FROM removed;
```

```sql
UPDATE stock SET qty = qty - 3 WHERE item IN ('pen', 'glue');
DELETE FROM stock WHERE item = 'paper';
SELECT * FROM stock_log WHERE action <> 'added' ORDER BY action, item;
```

```text
┌─────────┬─────────┬─────────┬─────────┐
│ action  │  item   │ old_qty │ new_qty │
│ varchar │ varchar │  int32  │  int32  │
├─────────┼─────────┼─────────┼─────────┤
│ changed │ glue    │       5 │       2 │
│ changed │ pen     │      10 │       7 │
│ removed │ paper   │      50 │    NULL │
└─────────┴─────────┴─────────┴─────────┘
```

`UPDATE OF` can't be combined with `REFERENCING`.

## FOR EACH ROW

With `FOR EACH ROW`, the trigger's statement runs once for each row, which it reads as `new.column` after an `INSERT` and
as `old.column` after a `DELETE`:

```sql
CREATE TABLE visits (page VARCHAR, seconds INTEGER);
CREATE TABLE long_visits (page VARCHAR, minutes DOUBLE);
CREATE TRIGGER keep_long AFTER INSERT ON visits
FOR EACH ROW
INSERT INTO long_visits
SELECT new.page, new.seconds / 60 WHERE new.seconds >= 60;
INSERT INTO visits VALUES ('home', 12), ('docs', 90), ('blog', 240);
SELECT * FROM long_visits ORDER BY page;
```

```text
┌─────────┬─────────┐
│  page   │ minutes │
│ varchar │ double  │
├─────────┼─────────┤
│ blog    │     4.0 │
│ docs    │     1.5 │
└─────────┴─────────┘
```

This form is short to write but slow for many rows, as it runs a statement for each. When you load data in bulk, use `FOR
EACH STATEMENT` with `REFERENCING`, which handles all rows at once. `FOR EACH ROW` also has more [limits](#limits).

## Keep a total up to date

A trigger can update another table. Here, each new payment is added to the balance of its account:

```sql
CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER);
CREATE TABLE payments (account INTEGER, amount INTEGER);
INSERT INTO accounts VALUES (1, 100), (2, 0);
CREATE TRIGGER add_payments AFTER INSERT ON payments
REFERENCING NEW TABLE AS p
FOR EACH STATEMENT
UPDATE accounts SET balance = balance + s.total
FROM (SELECT account, sum(amount) AS total FROM p GROUP BY account) s
WHERE accounts.id = s.account;
INSERT INTO payments VALUES (1, 20), (2, 5), (2, 7);
SELECT * FROM accounts ORDER BY id;
```

```text
┌───────┬─────────┐
│  id   │ balance │
│ int32 │  int32  │
├───────┼─────────┤
│     1 │     120 │
│     2 │      12 │
└───────┴─────────┘
```

Add the rows up first, as the subquery does: an account with two payments in one `INSERT` must be updated once, with their
sum.

## Refuse a change

A trigger is part of the statement that sets it off. If the trigger fails, the whole statement fails, and nothing it did is
kept. With the function `error`, a trigger can thus check a rule that a `CHECK` constraint can't express, such as one that
looks at another table:

```sql
CREATE TABLE refused (reason VARCHAR);
CREATE TRIGGER known_account AFTER INSERT ON payments
REFERENCING NEW TABLE AS p
FOR EACH STATEMENT
INSERT INTO refused
SELECT error('there is no account ' || account) FROM p
WHERE account NOT IN (SELECT id FROM accounts);
INSERT INTO payments VALUES (1, 50), (9, 10);
```

```text
Invalid Input Error: there is no account 9
```

Neither payment was stored, and the balance of account 1 is as before:

```sql
SELECT (SELECT count(*) FROM payments) AS payments,
       (SELECT balance FROM accounts WHERE id = 1) AS balance;
```

```text
┌──────────┬─────────┐
│ payments │ balance │
│  int64   │  int32  │
├──────────┼─────────┤
│        3 │     120 │
└──────────┴─────────┘
```

The table `refused` stays empty. It is there because a trigger has to be a statement that writes.

For a rule on a single row, use a [CHECK constraint](ddl.md#column-constraints), which is simpler and faster.

## When triggers run

- The `BEFORE` triggers run first, then the statement itself, then the `AFTER` triggers. Several triggers of the same kind
  run in the order of their names.
- A `FOR EACH STATEMENT` trigger runs also when the statement changes no rows.
- `COPY ... FROM` into the table counts as an `INSERT`, and `TRUNCATE` as a `DELETE`.
- If the trigger's statement writes to a table with triggers of its own, those run too.
- Inside a transaction, a `ROLLBACK` also takes back what the triggers did.

## List triggers

`pintaildb_triggers()` lists the triggers of all open databases. Its column `sql` has the statement that creates each one:

```sql
SELECT trigger_name, table_name, action_timing AS timing,
       event_manipulation AS event, for_each
FROM pintaildb_triggers()
ORDER BY table_name, trigger_name;
```

```text
┌───────────────┬────────────┬─────────┬─────────┬───────────┐
│ trigger_name  │ table_name │ timing  │  event  │ for_each  │
│    varchar    │  varchar   │ varchar │ varchar │  varchar  │
├───────────────┼────────────┼─────────┼─────────┼───────────┤
│ add_payments  │ payments   │ AFTER   │ INSERT  │ STATEMENT │
│ known_account │ payments   │ AFTER   │ INSERT  │ STATEMENT │
│ log_delete    │ stock      │ AFTER   │ DELETE  │ STATEMENT │
│ log_insert    │ stock      │ AFTER   │ INSERT  │ STATEMENT │
│ log_update    │ stock      │ AFTER   │ UPDATE  │ STATEMENT │
│ keep_long     │ visits     │ AFTER   │ INSERT  │ ROW       │
└───────────────┴────────────┴─────────┴─────────┴───────────┘
```

## DROP TRIGGER

`DROP TRIGGER` needs the name of the table too. With `IF EXISTS`, it is no error if there is no such trigger:

```sql
DROP TRIGGER keep_long ON visits;
DROP TRIGGER IF EXISTS keep_long ON visits;
```

Dropping a table drops its triggers. A table that a trigger of *another* table uses can't be dropped by itself:

```sql
DROP TABLE stock_log;
```

```text
Dependency Error: Cannot drop entry "stock_log" because there are entries that depend on it.
trigger "log_delete" on table "stock" depends on table "stock_log".
trigger "log_insert" on table "stock" depends on table "stock_log".
trigger "log_update" on table "stock" depends on table "stock_log".
Use DROP...CASCADE to drop all dependents.
```

`DROP TABLE stock_log CASCADE` drops those triggers along with it. For the same reason, a table with triggers can't be
renamed, and the columns of a table that a trigger uses can't be changed or removed, only added to. Drop the trigger,
make the change, and create the trigger again.

Adding a column is allowed, but an `INSERT` in a trigger that doesn't name its columns then has too few values, and every
change that sets it off fails. If a table may grow, name them: `INSERT INTO stock_log (action, item) ...`.

## Limits

These give an error, most of them already at `CREATE TRIGGER`:

- **Views and `INSTEAD OF`:** a trigger can only be on a table.
- **Loops:** a trigger can't write to its own table, neither directly nor through the triggers of other tables.
- **`MERGE INTO` a table with triggers.** A trigger's own statement can be a `MERGE INTO`, if the table it writes has none.
- **Other databases:** a trigger can only use tables of the database that its table is in.
- **`ON CONFLICT DO UPDATE`** and `INSERT OR REPLACE` into a table that has an `AFTER INSERT` trigger with
  `NEW TABLE AS`. In an `AFTER UPDATE` trigger it works.
- **`BEFORE` triggers** can't read the rows that are about to change.
- **Older files:** a database file written for a storage version before 2.0 can't hold triggers. See
  [Storage versions](../storage/file.md#storage-versions).

`FOR EACH ROW` has these limits as well:

- It works only with `AFTER INSERT` and `AFTER DELETE`.
- Its statement can't be an `UPDATE`, and has to use at least one column of `new` or `old`.
- The table can't have generated columns, nor `FOR EACH STATEMENT` triggers for the same kind of change.
- `RETURNING` and `ON CONFLICT` can't be used in statements that set it off.
- It can't write to a table that has a `FOR EACH ROW` trigger of its own.
