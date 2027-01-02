# CREATE, ALTER and DROP

This page covers the statements that create, change and remove tables, views, schemas, sequences, indexes,
types and macros, and the functions that list them. How to change the rows of a table is in
[INSERT, UPDATE, DELETE and MERGE](dml.md), and statements that run on their own when rows change are in
[Triggers](triggers.md).

## CREATE TABLE

```sql,no-run
CREATE [OR REPLACE] [TEMPORARY] TABLE [IF NOT EXISTS] name (
    column type [constraint ...] [, ...]
    [, table_constraint ...]
)
```

`CREATE TABLE` makes a table from a list of columns, each with a name and a type. The types are described in
[Data types](types/index.html).

```sql
CREATE TABLE customers (
    id      INTEGER PRIMARY KEY,
    email   VARCHAR UNIQUE NOT NULL,
    name    VARCHAR NOT NULL,
    country VARCHAR DEFAULT 'NL'
);
```

### Column constraints

A column definition can carry these constraints:

| Constraint | Meaning |
|---|---|
| `PRIMARY KEY` | the column identifies the row: no two rows have the same value, and it is never NULL |
| `UNIQUE` | no two rows have the same value (NULLs are allowed) |
| `NOT NULL` | the column is never NULL |
| `CHECK (condition)` | every row must meet the condition |
| `REFERENCES table (column)` | a foreign key: every value must exist in the other table's column |
| `DEFAULT expr` | the value used when an insert gives none: a constant or a call such as `now()`, not a query |

```sql
CREATE TABLE orders (
    order_id    INTEGER PRIMARY KEY,
    customer_id INTEGER REFERENCES customers (id),
    amount      DECIMAL(10, 2) CHECK (amount > 0),
    placed      DATE DEFAULT current_date
);
```

A statement that breaks a constraint fails, and none of its rows are kept:

```sql
INSERT INTO customers VALUES
    (1, 'ann@example.org', 'Ann', DEFAULT), (2, 'bob@example.org', 'Bob', 'BE');
INSERT INTO customers VALUES (3, 'ann@example.org', 'Ann B', 'NL');
```

```text
Constraint Error: Duplicate key "email: ann@example.org" violates unique constraint.
```

```sql
INSERT INTO orders (order_id, customer_id, amount) VALUES (10, 9, 100);
```

```text
Constraint Error: Violates foreign key constraint because key "id: 9" does not exist in the referenced table
```

```sql
INSERT INTO orders (order_id, customer_id, amount) VALUES (10, 1, -5);
```

```text
Constraint Error: CHECK constraint failed on table "orders" with expression CHECK((amount > 0))
```

A row that other rows refer to through a foreign key cannot be deleted while they do. This also holds between transactions: if one
deletes a row while another adds a row that refers to it, the second to commit fails. The same holds if one drops a table while
another creates a table that refers to it.

### Table constraints

Constraints on more than one column go after the columns. `CONSTRAINT name` in front of a constraint gives it
a name:

```sql
CREATE TABLE routes (
    origin      VARCHAR,
    destination VARCHAR,
    km          INTEGER,
    PRIMARY KEY (origin, destination),
    CONSTRAINT different_ends CHECK (origin <> destination)
);
```

`UNIQUE (columns)` and `FOREIGN KEY (columns) REFERENCES table (columns)` can be written the same way.

### Generated columns

A generated column is computed from the other columns of the row each time it is read. Write
`GENERATED ALWAYS AS (expr) VIRTUAL`, or just `AS (expr)`; the type can be left out:

```sql
CREATE TABLE lines (
    amount DECIMAL(10, 2),
    vat    DECIMAL(10, 2) GENERATED ALWAYS AS (amount * 0.21) VIRTUAL,
    total  AS (amount + vat)
);
INSERT INTO lines VALUES (100);
SELECT * FROM lines;
```

```text
┌───────────────┬───────────────┬───────────────┐
│    amount     │      vat      │     total     │
│ decimal(10,2) │ decimal(10,2) │ decimal(11,2) │
├───────────────┼───────────────┼───────────────┤
│        100.00 │         21.00 │        121.00 │
└───────────────┴───────────────┴───────────────┘
```

Generated columns cannot be inserted into or updated, and `INSERT ... VALUES` without a column list gives
values only for the other columns.

## CREATE TABLE AS

`CREATE TABLE name AS query` makes a table from the result of a query, with its column names and types:

```sql
CREATE TABLE numbers AS SELECT i, i * i AS square FROM range(4) t(i);
SELECT * FROM numbers;
```

```text
┌───────┬────────┐
│   i   │ square │
│ int64 │ int64  │
├───────┼────────┤
│     0 │      0 │
│     1 │      1 │
│     2 │      4 │
│     3 │      9 │
└───────┴────────┘
```

A list of names after the table name renames the columns, and `WITH NO DATA` creates the table empty:

```sql
CREATE TABLE pairs (a, b) AS SELECT 1, 2;
CREATE TABLE empty_numbers AS SELECT * FROM numbers WITH NO DATA;
```

## OR REPLACE and IF NOT EXISTS

Creating an object whose name is taken fails:

```sql
CREATE TABLE numbers (x INTEGER);
```

```text
Catalog Error: Table with name "numbers" already exists!
```

`CREATE OR REPLACE` drops the old object first and `IF NOT EXISTS` does nothing if the name is taken. Both
work for tables, views, sequences, macros and types; `IF NOT EXISTS` also for schemas and indexes.

```sql
CREATE OR REPLACE TABLE numbers AS SELECT 42 AS answer;
CREATE TABLE IF NOT EXISTS numbers (x INTEGER);
SELECT * FROM numbers;
```

```text
┌────────┐
│ answer │
│ int32  │
├────────┤
│     42 │
└────────┘
```

## Temporary tables

`CREATE TEMPORARY TABLE` (or `CREATE TEMP TABLE`) makes a table that lasts only until the connection closes.
Temporary tables live in the `temp` database, are never written to a database file, and are seen only by the
connection that made them:

```sql
CREATE TEMP TABLE scratch AS SELECT 1 AS v;
SELECT database_name, table_name, temporary
FROM pintaildb_tables()
WHERE table_name = 'scratch';
```

```text
┌───────────────┬────────────┬───────────┐
│ database_name │ table_name │ temporary │
│    varchar    │  varchar   │  boolean  │
├───────────────┼────────────┼───────────┤
│ temp          │ scratch    │ true      │
└───────────────┴────────────┴───────────┘
```

Views, sequences and macros can be temporary as well (`CREATE TEMP VIEW`, `CREATE TEMP MACRO`, ...).

## ALTER TABLE

`ALTER TABLE` changes a table that exists. The examples use this table:

```sql
CREATE TABLE people (id INTEGER, name VARCHAR, age INTEGER);
INSERT INTO people VALUES (1, 'Ann', 30), (2, 'Bob', NULL);
```

### Columns

`ADD COLUMN` adds a column. Rows that exist get its default, or NULL. A `NOT NULL` column needs a default:

```sql
ALTER TABLE people ADD COLUMN city VARCHAR DEFAULT 'Utrecht';
ALTER TABLE people ADD COLUMN score DOUBLE;
```

`DROP COLUMN` removes one, and `RENAME COLUMN ... TO` renames one:

```sql
ALTER TABLE people DROP COLUMN score;
ALTER TABLE people RENAME COLUMN name TO full_name;
```

`ADD COLUMN IF NOT EXISTS` and `DROP COLUMN IF EXISTS` do nothing when the column is already there or
already gone. The word `COLUMN` is optional in all of these.

### Column type

`ALTER COLUMN ... TYPE` (or `SET DATA TYPE`) changes a column's type, casting the values it holds.
`USING expr` gives the expression that computes the new values instead:

```sql
ALTER TABLE people ALTER COLUMN age TYPE BIGINT;
ALTER TABLE people ALTER COLUMN age TYPE INTEGER USING coalesce(age, 0);
SELECT * FROM people;
```

```text
┌───────┬───────────┬───────┬─────────┐
│  id   │ full_name │  age  │  city   │
│ int32 │  varchar  │ int32 │ varchar │
├───────┼───────────┼───────┼─────────┤
│     1 │ Ann       │    30 │ Utrecht │
│     2 │ Bob       │     0 │ Utrecht │
└───────┴───────────┴───────┴─────────┘
```

### Defaults and NOT NULL

`SET DEFAULT` and `DROP DEFAULT` change the value new rows get when an insert gives none. A default can call functions,
such as `now()` or `nextval('ids')`, but can't have a query in it; give such a value in the `INSERT`. `SET NOT NULL`
and `DROP NOT NULL` add and remove the `NOT NULL` constraint; `SET NOT NULL` fails if the column holds a
NULL:

```sql
ALTER TABLE people ALTER COLUMN city SET DEFAULT 'Leiden';
ALTER TABLE people ALTER COLUMN city DROP DEFAULT;
ALTER TABLE people ALTER COLUMN id SET NOT NULL;
ALTER TABLE people ALTER COLUMN id DROP NOT NULL;
```

### Constraints

`ADD PRIMARY KEY (columns)` and `ADD UNIQUE (columns)` add a key to a table; they fail if the data has
duplicates:

```sql
ALTER TABLE people ADD PRIMARY KEY (id);
ALTER TABLE people ADD UNIQUE (full_name);
```

### Fields of a struct column

For a [STRUCT](types/nested.md) column, `ADD COLUMN`, `DROP COLUMN` and `RENAME COLUMN` take a dotted name
and change one field:

```sql
ALTER TABLE people ADD COLUMN address STRUCT(street VARCHAR);
ALTER TABLE people ADD COLUMN address.zip VARCHAR;
ALTER TABLE people RENAME COLUMN address.street TO line1;
DESCRIBE people;
```

```text
┌───────────────────────────────────────────────────────┐
│                        people                         │
│                                                       │
│ id        integer                            not null │
│ full_name varchar                            unique   │
│ age       integer                                     │
│ city      varchar                                     │
│ address   struct(line1 varchar, zip varchar)          │
└───────────────────────────────────────────────────────┘
```

### Renaming a table

```sql
ALTER TABLE people RENAME TO persons;
```

`ALTER TABLE IF EXISTS` does nothing when the table does not exist. `ALTER VIEW ... RENAME TO` renames a
view.

## DROP

`DROP` removes an object. The kind of object must match:

```sql,no-run
DROP { TABLE | VIEW | SCHEMA | SEQUENCE | INDEX | TYPE
     | MACRO | MACRO TABLE | FUNCTION }
    [IF EXISTS] name [CASCADE]
```

```sql
DROP TABLE pairs;
DROP TABLE IF EXISTS pairs;
DROP VIEW numbers;
```

```text
Catalog Error: Existing object "numbers" is of type Table, trying to drop type View
```

An object that others depend on, such as a schema with tables in it or a sequence used in a column default,
cannot be dropped. `CASCADE` drops the dependent objects with it. A table that another table refers to with a
foreign key cannot be dropped until that table is dropped:

```sql
DROP TABLE customers;
```

```text
Catalog Error: Could not drop the table because this table is main key table of the table "orders"
```

## CREATE VIEW

A view is a stored query. It is run each time the view is used, so it always shows the current data:

```sql
CREATE TABLE sales (region VARCHAR, amount INTEGER);
INSERT INTO sales VALUES ('north', 10), ('south', 20), ('north', 5);

CREATE VIEW region_totals AS
SELECT region, sum(amount) AS total FROM sales GROUP BY region;

SELECT * FROM region_totals ORDER BY region;
```

```text
┌─────────┬────────┐
│ region  │ total  │
│ varchar │ int128 │
├─────────┼────────┤
│ north   │     15 │
│ south   │     20 │
└─────────┴────────┘
```

`CREATE OR REPLACE VIEW` changes the query of a view. A list of names after the view's name renames its
columns:

```sql
CREATE OR REPLACE VIEW region_totals (area, total, n) AS
SELECT region, sum(amount), count(*) FROM sales GROUP BY region;

SELECT * FROM region_totals ORDER BY area;
```

```text
┌─────────┬────────┬───────┐
│  area   │ total  │   n   │
│ varchar │ int128 │ int64 │
├─────────┼────────┼───────┤
│ north   │     15 │     2 │
│ south   │     20 │     1 │
└─────────┴────────┴───────┘
```

## CREATE SCHEMA

A schema is a namespace for tables, views and the other objects. Every database starts with the schema
`main`. Objects in another schema are named `schema.name`, or `database.schema.name` (see
[Databases](databases.md)):

```sql
CREATE SCHEMA staging;
CREATE TABLE staging.raw_sales (line VARCHAR);
INSERT INTO staging.raw_sales VALUES ('north,10');
SELECT * FROM memory.staging.raw_sales;
```

```text
┌──────────┐
│   line   │
│ varchar  │
├──────────┤
│ north,10 │
└──────────┘
```

`USE` or `SET schema` changes the schema that names without a schema refer to:

```sql
USE staging;
SELECT current_schema();
USE main;
```

```text
┌──────────────────┐
│ current_schema() │
│     varchar      │
├──────────────────┤
│ staging          │
└──────────────────┘
```

A schema that holds objects is dropped with `DROP SCHEMA name CASCADE`:

```sql
DROP SCHEMA staging;
```

```text
Dependency Error: Cannot drop entry "staging" because there are entries that depend on it.
table "raw_sales" depends on schema "staging".
Use DROP...CASCADE to drop all dependents.
```

```sql
DROP SCHEMA staging CASCADE;
```

## CREATE SEQUENCE

A sequence hands out numbers in order. `nextval('name')` takes the next one, and `currval('name')` returns
the one last taken:

```sql
CREATE SEQUENCE serial;
SELECT nextval('serial') AS a, nextval('serial') AS b;
SELECT currval('serial');
```

```text
┌───────┬───────┐
│   a   │   b   │
│ int64 │ int64 │
├───────┼───────┤
│     1 │     2 │
└───────┴───────┘
┌───────────────────┐
│ currval('serial') │
│       int64       │
├───────────────────┤
│                 2 │
└───────────────────┘
```

The options set where it starts, the step, the limits, and whether it starts again at the other limit when
it reaches one (`CYCLE`). Without `CYCLE`, going past a limit is an error:

```sql,no-run
CREATE SEQUENCE name
    [START [WITH] n] [INCREMENT [BY] n]
    [MINVALUE n] [MAXVALUE n] [CYCLE]
```

```sql
CREATE SEQUENCE odd START WITH 5 INCREMENT BY 2 MAXVALUE 9 CYCLE;
SELECT nextval('odd') AS n FROM range(4);
```

```text
┌───────┐
│   n   │
│ int64 │
├───────┤
│     5 │
│     7 │
│     9 │
│     1 │
└───────┘
```

A sequence used as a column default numbers the rows as they are inserted:

```sql
CREATE SEQUENCE ticket_ids START 100 INCREMENT BY 10;
CREATE TABLE tickets (id INTEGER DEFAULT nextval('ticket_ids'), what VARCHAR);
INSERT INTO tickets (what) VALUES ('printer'), ('network');
SELECT * FROM tickets;
```

```text
┌───────┬─────────┐
│  id   │  what   │
│ int32 │ varchar │
├───────┼─────────┤
│   100 │ printer │
│   110 │ network │
└───────┴─────────┘
```

## CREATE INDEX

`CREATE INDEX` builds an ART index (a radix tree) on one or more columns or expressions. Indexes speed up
queries that look up a few rows by an exact value. `CREATE UNIQUE INDEX` also makes the indexed values unique,
like a `UNIQUE` constraint:

```sql
CREATE TABLE users (id INTEGER, email VARCHAR, city VARCHAR);
INSERT INTO users VALUES
    (1, 'ann@example.org', 'Delft'), (2, 'bob@example.org', 'Delft');

CREATE INDEX users_city ON users (city);
CREATE INDEX users_city_id ON users (city, id);
CREATE INDEX users_lower_email ON users (lower(email));
CREATE UNIQUE INDEX users_email ON users (email);

INSERT INTO users VALUES (3, 'ann@example.org', 'Gouda');
```

```text
Constraint Error: Duplicate key "email: ann@example.org" violates unique constraint.
```

A unique index cannot be made on data that already has duplicates:

```sql
CREATE UNIQUE INDEX users_unique_city ON users (city);
```

```text
Constraint Error: Data contains duplicates on indexed column(s)
```

`PRIMARY KEY` and `UNIQUE` constraints make an index of their own. `DROP INDEX name` removes an index.

## CREATE TYPE

`CREATE TYPE name AS type` gives a name to a type, most often an `ENUM` or a `STRUCT`. The name can then be
used like any other type. The types are described in [Other types](types/other.md) and
[Nested types](types/nested.md).

```sql
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE TYPE point AS STRUCT(x DOUBLE, y DOUBLE);
CREATE TABLE diary (day DATE, m mood, p point);
INSERT INTO diary VALUES ('2026-01-01', 'happy', {'x': 1, 'y': 2});
SELECT * FROM diary;
```

```text
┌────────────┬────────────────────────────┬────────────────────────────┐
│    day     │             m              │             p              │
│    date    │ enum('sad', 'ok', 'happy') │ struct(x double, y double) │
├────────────┼────────────────────────────┼────────────────────────────┤
│ 2026-01-01 │ happy                      │ {'x': 1.0, 'y': 2.0}       │
└────────────┴────────────────────────────┴────────────────────────────┘
```

## CREATE MACRO

A macro is a function written in SQL. When a query uses it, the macro's expression takes its place, with the
arguments put in for the parameters. `CREATE FUNCTION` is another name for `CREATE MACRO`.

```sql
CREATE MACRO add_vat(price) AS price * 1.21;
SELECT add_vat(100);
```

```text
┌───────────────┐
│ add_vat(100)  │
│ decimal(13,2) │
├───────────────┤
│        121.00 │
└───────────────┘
```

### Default parameters

A parameter written `name := value` has a default and can be left out. Pass it by name:

```sql
CREATE MACRO with_vat(price, rate := 0.21) AS price * (1 + rate);
SELECT with_vat(100) AS standard, with_vat(100, rate := 0.09) AS reduced;
```

```text
┌───────────────┬───────────────┐
│   standard    │    reduced    │
│ decimal(18,2) │ decimal(18,2) │
├───────────────┼───────────────┤
│        121.00 │        109.00 │
└───────────────┴───────────────┘
```

A parameter can have a type, as in `CREATE MACRO next(a INTEGER) AS a + 1`. The body can be any expression,
including a subquery.

### Overloads

One macro can have several definitions with different numbers of parameters, separated by commas. The call
uses the one that matches its number of arguments:

```sql
CREATE MACRO area(w) AS w * w, (w, h) AS w * h;
SELECT area(3) AS square, area(3, 4) AS rectangle;
```

```text
┌────────┬───────────┐
│ square │ rectangle │
│ int32  │   int32   │
├────────┼───────────┤
│      9 │        12 │
└────────┴───────────┘
```

### Table macros

`AS TABLE` followed by a query makes a table macro, used in `FROM` like a table:

```sql
CREATE MACRO evens(n := 6) AS TABLE
    SELECT i FROM range(n) t(i) WHERE i % 2 = 0;
SELECT * FROM evens(n := 10);
```

```text
┌───────┐
│   i   │
│ int64 │
├───────┤
│     0 │
│     2 │
│     4 │
│     6 │
│     8 │
└───────┘
```

`DROP MACRO name` removes a scalar macro and `DROP MACRO TABLE name` a table macro.

## COMMENT ON

`COMMENT ON` attaches a description to a table, column, view, sequence, index, type or macro. The catalog
functions below show it in their `comment` column. `IS NULL` removes it.

```sql
COMMENT ON TABLE customers IS 'One row per account';
COMMENT ON COLUMN customers.email IS 'Login address';
COMMENT ON VIEW region_totals IS 'Sales per region';
SELECT table_name, comment FROM pintaildb_tables() WHERE comment IS NOT NULL;
```

```text
┌────────────┬─────────────────────┐
│ table_name │       comment       │
│  varchar   │       varchar       │
├────────────┼─────────────────────┤
│ customers  │ One row per account │
└────────────┴─────────────────────┘
```

## Inspecting the catalog

These table functions list the objects in every attached database. Each returns one row per object, with
the database, schema and name, the `sql` that would create it, and details that depend on the kind of
object; select the columns you need.

| Function | Lists |
|---|---|
| `pintaildb_tables()` | tables, with their number of columns, estimated rows and constraints |
| `pintaildb_columns()` | the columns of every table and view: type, default, nullable, comment |
| `pintaildb_constraints()` | primary keys, unique, NOT NULL, CHECK and foreign key constraints |
| `pintaildb_views()` | views (`internal` is true for the built-in ones) |
| `pintaildb_sequences()` | sequences, with their options and last value |
| `pintaildb_indexes()` | indexes, with their columns or expressions |
| `pintaildb_schemas()` | schemas |
| `pintaildb_types()` | types, the built-in ones and those made with `CREATE TYPE` |
| `pintaildb_functions()` | functions and macros |

```sql
SELECT column_name, data_type, is_nullable, column_default, comment
FROM pintaildb_columns()
WHERE table_name = 'customers';
```

```text
┌─────────────┬───────────┬─────────────┬────────────────┬───────────────┐
│ column_name │ data_type │ is_nullable │ column_default │    comment    │
│   varchar   │  varchar  │   boolean   │    varchar     │    varchar    │
├─────────────┼───────────┼─────────────┼────────────────┼───────────────┤
│ id          │ INTEGER   │ false       │ NULL           │ NULL          │
│ email       │ VARCHAR   │ false       │ NULL           │ Login address │
│ name        │ VARCHAR   │ false       │ NULL           │ NULL          │
│ country     │ VARCHAR   │ true        │ 'NL'           │ NULL          │
└─────────────┴───────────┴─────────────┴────────────────┴───────────────┘
```

```sql
SELECT table_name, constraint_type, constraint_text
FROM pintaildb_constraints()
WHERE table_name = 'orders'
ORDER BY constraint_index;
```

```text
┌────────────┬─────────────────┬────────────────────────────────────────────────────┐
│ table_name │ constraint_type │                  constraint_text                   │
│  varchar   │     varchar     │                      varchar                       │
├────────────┼─────────────────┼────────────────────────────────────────────────────┤
│ orders     │ PRIMARY KEY     │ PRIMARY KEY(order_id)                              │
│ orders     │ FOREIGN KEY     │ FOREIGN KEY (customer_id) REFERENCES customers(id) │
│ orders     │ CHECK           │ CHECK((amount > 0))                                │
│ orders     │ NOT NULL        │ NOT NULL                                           │
└────────────┴─────────────────┴────────────────────────────────────────────────────┘
```

```sql
SELECT sequence_name, start_value, increment_by, last_value
FROM pintaildb_sequences();
```

```text
┌───────────────┬─────────────┬──────────────┬────────────┐
│ sequence_name │ start_value │ increment_by │ last_value │
│    varchar    │    int64    │    int64     │   int64    │
├───────────────┼─────────────┼──────────────┼────────────┤
│ odd           │           5 │            2 │          1 │
│ serial        │           1 │            1 │          2 │
│ ticket_ids    │         100 │           10 │        110 │
└───────────────┴─────────────┴──────────────┴────────────┘
```

```sql
SELECT index_name, table_name, is_unique, expressions FROM pintaildb_indexes();
```

```text
┌───────────────────┬────────────┬───────────┬────────────────────┐
│    index_name     │ table_name │ is_unique │    expressions     │
│      varchar      │  varchar   │  boolean  │      varchar       │
├───────────────────┼────────────┼───────────┼────────────────────┤
│ users_city        │ users      │ false     │ [city]             │
│ users_city_id     │ users      │ false     │ [city, id]         │
│ users_lower_email │ users      │ false     │ ['(lower(email))'] │
│ users_email       │ users      │ true      │ [email]            │
└───────────────────┴────────────┴───────────┴────────────────────┘
```

`SHOW TABLES` lists the tables and views of the current schema, `SHOW ALL TABLES` those of every schema, and
`DESCRIBE name` the columns of one table.

### information_schema

For compatibility with PostgreSQL and other tools, the views of the SQL standard `information_schema`
are there too: `information_schema.tables`, `columns`, `schemata`, `views`, `table_constraints`,
`key_column_usage`, `referential_constraints`, `check_constraints`, `constraint_column_usage` and
`constraint_table_usage`.

```sql
SELECT column_name, data_type, is_nullable
FROM information_schema.columns
WHERE table_name = 'users';
```

```text
┌─────────────┬───────────┬─────────────┐
│ column_name │ data_type │ is_nullable │
│   varchar   │  varchar  │   varchar   │
├─────────────┼───────────┼─────────────┤
│ id          │ INTEGER   │ YES         │
│ email       │ VARCHAR   │ YES         │
│ city        │ VARCHAR   │ YES         │
└─────────────┴───────────┴─────────────┘
```
