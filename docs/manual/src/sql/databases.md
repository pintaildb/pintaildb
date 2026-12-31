# Databases and transactions

This page covers working with more than one database at a time (`ATTACH`, `USE`, `DETACH`, qualified
names, copying a database) and transactions: `BEGIN`, `COMMIT` and `ROLLBACK`, what a transaction sees,
checkpoints and the write-ahead log.

A PintailDB session always has one database open, the one the shell or the connection was started with.
Started with no file, that database lives in memory and is called `memory`; started with a file such as
`shop.db`, it is called `shop`. Other databases are added to the session with `ATTACH`.

The examples on this page start in memory, with a small table:

```sql
CREATE TABLE items (id INTEGER, name VARCHAR);
INSERT INTO items VALUES (1, 'pen'), (2, 'ink');
```

## ATTACH

`ATTACH` opens a database file and adds it to the session. If the file does not exist, it is created.

```sql,no-run
ATTACH [DATABASE] [IF NOT EXISTS] 'path' [AS name] [(option, ...)];
```

```sql
ATTACH 'sales.db';
CREATE TABLE sales.orders (id INTEGER, item_id INTEGER, qty INTEGER);
INSERT INTO sales.orders VALUES (10, 1, 3), (11, 2, 5), (12, 1, 1);
```

Without `AS`, the database takes its name from the file name without the extension: `sales.db` becomes
`sales`. With `AS`, you choose the name:

```sql
ATTACH 'archive.db' AS old_orders;
```

A name can be attached only once, and a file can be attached only once:

```sql
ATTACH 'sales.db' AS sales_again;
```

```text
Resource In Use Error: Unique file handle conflict: Cannot attach sales_again - the database file "sales.db" is already attached by database "sales". Use that database, or close or detach it first.
```

`IF NOT EXISTS` does nothing, without an error, when a database with that name is already attached:

```sql
ATTACH IF NOT EXISTS 'sales.db' AS sales;
```

### A database in memory

The path `':memory:'` attaches a new, empty database that lives in memory. Give it a name with `AS`; its
contents are lost when it is detached or the session ends. It is useful as a scratch area:

```sql
ATTACH ':memory:' AS scratch;
```

### Read-only databases

The `READ_ONLY` option attaches a file so that it can be read but not changed. The file must already exist.
A file can be attached only once per session, so to attach a file again in another mode, detach it first
(see [DETACH](#detach) below):

```sql
ATTACH 'history.db';
CREATE TABLE history.prices AS SELECT 1 AS item_id, 1.50 AS price;
DETACH history;
ATTACH 'history.db' (READ_ONLY);
SELECT * FROM history.prices;
```

```text
┌─────────┬──────────────┐
│ item_id │    price     │
│  int32  │ decimal(3,2) │
├─────────┼──────────────┤
│       1 │         1.50 │
└─────────┴──────────────┘
```

Any statement that would change it fails:

```sql
INSERT INTO history.prices VALUES (2, 4.25);
```

```text
Invalid Input Error: Cannot execute statement of type "INSERT" on database "history" which is attached in read-only mode!
```

`READ_WRITE` is the default and can be written out: `ATTACH 'history.db' (READ_WRITE)`.

With `READ_ONLY`, the option `SKIP_DAMAGED_ROWS` leaves out rows that a checkpoint of releases 0.1.0 to 0.1.3 damaged
(see [Rescue a damaged table](../storage/file.md#rescue-a-damaged-table)), and `IGNORE_METADATA_CHECKSUMS` opens a file
whose metadata a crash left with a wrong checksum (see
[A database file that doesn't open](../storage/damaged.md)).

## List the databases

`SHOW DATABASES` lists the databases attached to the session:

```sql
SHOW DATABASES;
```

```text
┌───────────────┐
│ database_name │
│    varchar    │
├───────────────┤
│ history       │
│ memory        │
│ old_orders    │
│ sales         │
│ scratch       │
└───────────────┘
```

The table function `pintaildb_databases()` gives more detail: the file each database is in, whether it is
read-only, and the internal databases `system` and `temp` (which hold the built-in catalog and temporary
tables):

```sql
SELECT database_name, path, readonly, internal
FROM pintaildb_databases()
ORDER BY database_name;
```

```text
┌───────────────┬────────────┬──────────┬──────────┐
│ database_name │    path    │ readonly │ internal │
│    varchar    │  varchar   │ boolean  │ boolean  │
├───────────────┼────────────┼──────────┼──────────┤
│ history       │ history.db │ true     │ false    │
│ memory        │ NULL       │ false    │ false    │
│ old_orders    │ archive.db │ false    │ false    │
│ sales         │ sales.db   │ false    │ false    │
│ scratch       │ NULL       │ false    │ false    │
│ system        │ NULL       │ false    │ true     │
│ temp          │ NULL       │ false    │ true     │
└───────────────┴────────────┴──────────┴──────────┘
```

`SHOW ALL TABLES` lists the tables of every attached database (see [Other statements](other.md#show)).

## Qualified names

A table's full name has three parts: `database.schema.table`. Every database has a schema called `main`, and
tables are created there unless you name another schema. You can leave parts out:

| Name | Means |
|---|---|
| `orders` | the table `orders` in the current schema of the current database |
| `sales.orders` | the table `orders` in the schema `main` of the database `sales`; but if the current database has a schema called `sales`, the table `orders` in that schema |
| `sales.main.orders` | the table `orders` in the schema `main` of the database `sales` |

The same applies to views, sequences, macros and schemas: `CREATE SCHEMA sales.staging` creates a schema in
the database `sales`.

A name without a database is looked up in the current database (or along the `search_path`), also in a statement that
names another database: in `SELECT f(id) FROM sales.orders`, `f` is not found if only `sales` has a macro of that name;
write `sales.f(id)`. The names in a view are looked up in the database that holds the view.

```sql
SELECT * FROM sales.main.orders WHERE qty > 1;
```

```text
┌───────┬─────────┬───────┐
│  id   │ item_id │  qty  │
│ int32 │  int32  │ int32 │
├───────┼─────────┼───────┤
│    10 │       1 │     3 │
│    11 │       2 │     5 │
└───────┴─────────┴───────┘
```

## USE

`USE` changes the current database, and optionally the current schema. Names that are not qualified are then
looked up there, and new tables are created there.

```sql
USE sales;
SELECT current_database(), current_schema();
```

```text
┌────────────────────┬──────────────────┐
│ current_database() │ current_schema() │
│      varchar       │     varchar      │
├────────────────────┼──────────────────┤
│ sales              │ main             │
└────────────────────┴──────────────────┘
```

```sql
SELECT count(*) FROM orders;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            3 │
└──────────────┘
```

`USE database.schema` sets both. Go back to the database the session started with:

```sql
USE memory;
```

## Query across databases

One query can read tables of several databases. Join them as any other tables:

```sql
SELECT o.id, i.name, o.qty
FROM sales.orders AS o
JOIN memory.items AS i ON i.id = o.item_id
ORDER BY o.id;
```

```text
┌───────┬─────────┬───────┐
│  id   │  name   │  qty  │
│ int32 │ varchar │ int32 │
├───────┼─────────┼───────┤
│    10 │ pen     │     3 │
│    11 │ ink     │     5 │
│    12 │ pen     │     1 │
└───────┴─────────┴───────┘
```

Data can be moved between databases with `CREATE TABLE ... AS` or `INSERT INTO ... SELECT`:

```sql
CREATE TABLE old_orders.orders AS SELECT * FROM sales.orders WHERE id < 12;
SELECT count(*) FROM old_orders.orders;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            2 │
└──────────────┘
```

A statement or transaction may read any number of databases but write to only one of them. See
[One database per transaction](#one-database-per-transaction) below.

A statement reads each database as it was at one moment, whatever other connections commit meanwhile. If another
connection is writing to one of them at that time, the statement waits until that is done.
[`max_execution_time`](../config/settings.md) limits the wait, and interrupting the statement ends it. A query that a
function runs while another query calls it can't wait for good. It fails after about 10 seconds, and can then be run again:

```text
TransactionContext Error: Cannot read database "sales" now, as another connection is writing to it. Run the statement again.
```

## COPY FROM DATABASE

`COPY FROM DATABASE` copies everything in one database into another: schemas, tables with their rows, views,
sequences and macros. The target database must be attached and should be empty.

```sql,no-run
COPY FROM DATABASE source TO target [(SCHEMA | DATA)];
```

```sql
ATTACH 'backup.db';
COPY FROM DATABASE sales TO backup;
SELECT * FROM backup.orders;
```

```text
┌───────┬─────────┬───────┐
│  id   │ item_id │  qty  │
│ int32 │  int32  │ int32 │
├───────┼─────────┼───────┤
│    10 │       1 │     3 │
│    11 │       2 │     5 │
│    12 │       1 │     1 │
└───────┴─────────┴───────┘
```

With `(SCHEMA)` only the definitions are copied and the tables stay empty; with `(DATA)` only the rows are
copied, into tables that must already exist in the target.

```sql
ATTACH ':memory:' AS empty_copy;
COPY FROM DATABASE sales TO empty_copy (SCHEMA);
SELECT count(*) FROM empty_copy.orders;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            0 │
└──────────────┘
```

## DETACH

`DETACH` closes a database and removes it from the session. The file stays on disk. `IF EXISTS` avoids an
error when no database has that name.

```sql,no-run
DETACH [DATABASE] [IF EXISTS] name;
```

```sql
DETACH scratch;
DETACH DATABASE IF EXISTS no_such_database;
```

The current database can't be detached; `USE` another one first:

```sql
DETACH memory;
```

```text
Binder Error: Cannot detach database "memory" because it is the default database. Select a different database using `USE` to allow detaching.
```

## Transactions

A transaction is a group of statements that takes effect as a whole or not at all. Other connections see
none of its changes until it commits; if it is rolled back, or the process stops before the commit, none of
them happen.

### Autocommit

Outside an explicit transaction, every statement runs in a transaction of its own and is committed as soon as
it finishes. A statement that fails changes nothing, even if it had already changed some rows.

### BEGIN, COMMIT and ROLLBACK

`BEGIN` starts a transaction. `COMMIT` makes its changes permanent; `ROLLBACK` undoes them.

```sql
CREATE TABLE accounts (name VARCHAR, balance INTEGER);
INSERT INTO accounts VALUES ('alice', 100), ('bob', 50);

BEGIN;
UPDATE accounts SET balance = balance - 30 WHERE name = 'alice';
UPDATE accounts SET balance = balance + 30 WHERE name = 'bob';
COMMIT;

SELECT * FROM accounts;
```

```text
┌─────────┬─────────┐
│  name   │ balance │
│ varchar │  int32  │
├─────────┼─────────┤
│ alice   │      70 │
│ bob     │      80 │
└─────────┴─────────┘
```

Inside the transaction, its own changes are visible. After `ROLLBACK` they are gone:

```sql
BEGIN;
DELETE FROM accounts;
SELECT count(*) FROM accounts;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            0 │
└──────────────┘
```

```sql
ROLLBACK;
SELECT count(*) FROM accounts;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            2 │
└──────────────┘
```

Changes to the schema are part of the transaction too: a table created inside a transaction that is rolled
back does not exist afterwards.

These spellings are the same:

| Start | Commit | Roll back |
|---|---|---|
| `BEGIN` | `COMMIT` | `ROLLBACK` |
| `BEGIN TRANSACTION` | `COMMIT TRANSACTION` | `ROLLBACK TRANSACTION` |
| `START TRANSACTION` | `END` | `ABORT` |

Transactions don't nest. `BEGIN` inside a transaction is an error, and so is `COMMIT` or `ROLLBACK` outside
one:

```sql
COMMIT;
```

```text
TransactionContext Error: cannot commit - no transaction is active
```

### Errors inside a transaction

When a statement inside a transaction fails, the transaction is aborted. Every following statement fails until
you end it, and ending it with `COMMIT` or `ROLLBACK` undoes everything the transaction did:

```sql
BEGIN;
INSERT INTO accounts VALUES ('carol', 10);
INSERT INTO accounts VALUES ('dave', 'lots');
```

```text
Conversion Error: Could not convert string 'lots' to INT32
```

```sql
SELECT count(*) FROM accounts;
```

```text
TransactionContext Error: Current transaction is aborted (please ROLLBACK)
```

```sql
ROLLBACK;
SELECT count(*) FROM accounts;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            2 │
└──────────────┘
```

### Read-only transactions

`BEGIN TRANSACTION READ ONLY` starts a transaction that may only read:

```sql
BEGIN TRANSACTION READ ONLY;
INSERT INTO accounts VALUES ('carol', 10);
```

```text
TransactionContext Error: Cannot write to database "memory" - transaction is launched in read-only mode
```

```sql
ROLLBACK;
```

### One database per transaction

A transaction can read from every attached database, but it can write to only one. Writing to a second one is
an error; the statement fails, and the transaction can go on with the first database:

```sql
BEGIN;
INSERT INTO sales.orders VALUES (13, 2, 2);
INSERT INTO backup.orders VALUES (13, 2, 2);
```

```text
TransactionContext Error: Attempting to write to database backup in a transaction that has already modified database sales - a single transaction can only write to a single attached database.
```

```sql
COMMIT;
SELECT count(*) FROM sales.orders;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            4 │
└──────────────┘
```

### Snapshot isolation

Several connections can use the same database at the same time: threads of one program sharing a database,
cursors in Python, or the connections of the [server](../interfaces/server.md). Each transaction works on a
*snapshot*: it sees the database as it was when the transaction started, plus its own changes.

- A reader never waits for a writer, and never sees changes that are not committed.
- Changes that other transactions commit after yours started stay invisible to yours, for as long as it
  runs. A query run twice in one transaction gives the same answer.
- A statement in autocommit mode is its own transaction, so it sees everything committed before it starts.

Two transactions may write to the same table at the same time. They conflict only when both change the
same row, or both insert the same key into a `PRIMARY KEY` or `UNIQUE` column. The transaction that comes
second gets an error and is aborted; it has to roll back and try again. For example, with two connections
A and B on the same database:

```sql,no-run
-- A                                          -- B
BEGIN;                                        BEGIN;
UPDATE accounts SET balance = 0
WHERE name = 'alice';
                                              SELECT balance FROM accounts
                                              WHERE name = 'alice';
                                              -- 70: A has not committed
                                              UPDATE accounts SET balance = 1
                                              WHERE name = 'alice';   -- fails
```

```text
TransactionContext Error: Conflict on update!
```

Deleting a row that another open transaction has changed fails in the same way with `Conflict on tuple
deletion!`. Two inserts of the same key fail when the second one commits, with `Failed to commit: PRIMARY KEY
or UNIQUE constraint violation: duplicate key "..."`.

A database file can be open in one process at a time. To share it, open it once and use several connections in
that process.

## Checkpoints and the write-ahead log

A database file is changed in two steps. A commit first writes its changes to the *write-ahead log* (WAL), a
file next to the database with `.wal` added to its name. That is quick, and it is enough to keep the changes
if the process stops: the next time the database is opened, the log is replayed. From time to time the
changes in the log are written into the database file itself and the log is removed. That step is a
*checkpoint*.

```sql
ATTACH 'shop.db';
CREATE TABLE shop.stock AS SELECT range AS id FROM range(1000);
SELECT file FROM glob('shop.db*');
```

```text
┌─────────────┐
│    file     │
│   varchar   │
├─────────────┤
│ shop.db     │
│ shop.db.wal │
└─────────────┘
```

PintailDB checkpoints on its own when the log grows past the `checkpoint_threshold` setting (16 MiB by
default; see [SET](other.md#set-and-reset)), and when a database is detached or closed. `CHECKPOINT` runs one
now. It takes the name of a database, or checkpoints the current one:

```sql
CHECKPOINT shop;
SELECT file FROM glob('shop.db*');
```

```text
┌─────────┐
│  file   │
│ varchar │
├─────────┤
│ shop.db │
└─────────┘
```

While a transaction, or a query over several databases, still reads rows that another connection has updated since, no
checkpoint of their database is made: a commit leaves it to a later one, and `CHECKPOINT` fails as below. If such queries
always overlap, the log grows past the setting until there is a moment without one.

`CHECKPOINT` fails if other connections have write transactions open, or if the current transaction has
changes of its own. `FORCE CHECKPOINT` instead waits for the other write transactions to finish; it can't be
run inside a transaction.

```sql
FORCE CHECKPOINT shop;
```

A database in memory has no file and no log, so a checkpoint there does nothing.
