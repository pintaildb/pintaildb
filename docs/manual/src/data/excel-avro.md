# Excel and Avro

This page covers two more file formats: Excel workbooks (`.xlsx`), read with `read_xlsx` and written with
`COPY ... (FORMAT xlsx)`, and Apache Avro files, read with `read_avro` and written with `COPY ... (FORMAT avro)`.

## Excel

The examples write a small workbook first:

```sql
CREATE TABLE products AS
SELECT * FROM (VALUES
    (1, 'pen',       1.50, DATE '2024-03-01', true),
    (2, 'notebook',  4.25, DATE '2024-03-02', false),
    (3, 'bag',      19.99, DATE '2024-03-05', true)
) t(id, name, price, added, in_stock);
COPY products TO 'products.xlsx' (FORMAT xlsx, HEADER true);
```

### Read a workbook

Name the file in `FROM`. A file name that ends in `.xlsx` is read as a workbook, from its first sheet:

```sql
SELECT * FROM 'products.xlsx';
```

```text
┌────────┬──────────┬────────┬────────────┬──────────┐
│   id   │   name   │ price  │   added    │ in_stock │
│ double │ varchar  │ double │    date    │ boolean  │
├────────┼──────────┼────────┼────────────┼──────────┤
│    1.0 │ pen      │    1.5 │ 2024-03-01 │ true     │
│    2.0 │ notebook │   4.25 │ 2024-03-02 │ false    │
│    3.0 │ bag      │  19.99 │ 2024-03-05 │ true     │
└────────┴──────────┴────────┴────────────┴──────────┘
```

The table function `read_xlsx` does the same and takes options:

```sql
SELECT * FROM read_xlsx('products.xlsx', sheet = 'Sheet1');
```

```text
┌────────┬──────────┬────────┬────────────┬──────────┐
│   id   │   name   │ price  │   added    │ in_stock │
│ double │ varchar  │ double │    date    │ boolean  │
├────────┼──────────┼────────┼────────────┼──────────┤
│    1.0 │ pen      │    1.5 │ 2024-03-01 │ true     │
│    2.0 │ notebook │   4.25 │ 2024-03-02 │ false    │
│    3.0 │ bag      │  19.99 │ 2024-03-05 │ true     │
└────────┴──────────┴────────┴────────────┴──────────┘
```

A column's type comes from its first data cell. Excel stores every number as a floating point number, so a
number cell is a DOUBLE. A number cell with a date or time format is a DATE, TIME or TIMESTAMP, a boolean cell is
a BOOLEAN, and a text cell is a VARCHAR. Cast the columns in the query, or insert into a table with the types you
want, to get other types.

Whether the first row is a header is detected: it is a header when all its cells hold text and none is empty.
When there is no header, the columns are named after the cells of the first row (`A1`, `B1`, ...). Set
`header` to decide yourself.

### Read options

| Option | Type | Default | Meaning |
|---|---|---|---|
| `sheet` | VARCHAR | the first sheet | The sheet to read |
| `range` | VARCHAR | the used part of the sheet | The cells to read, such as `'A1:C10'` |
| `header` | BOOLEAN | detected | Whether the first row of the range holds the column names |
| `all_varchar` | BOOLEAN | `false` | Read every column as VARCHAR |
| `ignore_errors` | BOOLEAN | `false` | Read a cell that does not convert to its column's type as NULL instead of failing |
| `stop_at_empty` | BOOLEAN | `true`, or `false` with `range` | Stop at the first empty row |
| `empty_as_varchar` | BOOLEAN | `false` | Make a column whose first data cell is empty VARCHAR instead of DOUBLE |
| `normalize_names` | BOOLEAN | `false` | Turn the column names into lower-case identifiers (`Unit Price` becomes `unit_price`) |

`range` reads part of a sheet. With `header = false` the columns are named after the column letters:

```sql
SELECT * FROM read_xlsx('products.xlsx', range = 'B2:C3', header = false);
```

```text
┌──────────┬────────┐
│    B     │   C    │
│ varchar  │ double │
├──────────┼────────┤
│ pen      │    1.5 │
│ notebook │   4.25 │
└──────────┴────────┘
```

`all_varchar` reads the cells as they are stored. Dates are stored as day numbers and booleans as 1 and 0:

```sql
SELECT * FROM read_xlsx('products.xlsx', all_varchar = true);
```

```text
┌─────────┬──────────┬─────────┬─────────┬──────────┐
│   id    │   name   │  price  │  added  │ in_stock │
│ varchar │ varchar  │ varchar │ varchar │ varchar  │
├─────────┼──────────┼─────────┼─────────┼──────────┤
│ 1       │ pen      │ 1.50    │ 45352.0 │ 1        │
│ 2       │ notebook │ 4.25    │ 45353.0 │ 0        │
│ 3       │ bag      │ 19.99   │ 45356.0 │ 1        │
└─────────┴──────────┴─────────┴─────────┴──────────┘
```

Reading stops at the first empty row, unless `stop_at_empty = false`:

```sql
COPY (SELECT * FROM (VALUES (1, 'a'), (NULL, NULL), (3, 'c')) t(n, s))
TO 'gap.xlsx' (FORMAT xlsx, HEADER true);
SELECT * FROM read_xlsx('gap.xlsx', stop_at_empty = false);
```

```text
┌────────┬─────────┐
│   n    │    s    │
│ double │ varchar │
├────────┼─────────┤
│    1.0 │ a       │
│   NULL │ NULL    │
│    3.0 │ c       │
└────────┴─────────┘
```

A sheet that does not exist is an error, with the closest name:

```sql
SELECT * FROM read_xlsx('products.xlsx', sheet = 'Sheet2');
```

```text
Binder Error: Sheet "Sheet2" not found in xlsx file "products.xlsx"
Did you mean: "Sheet1"
```

### Load a workbook into a table

`COPY ... FROM` appends the rows of a sheet to an existing table, converting each column to the table's type.
It takes the read options above:

```sql
CREATE TABLE stock (
    id INTEGER,
    name VARCHAR,
    price DECIMAL(6,2),
    added DATE,
    in_stock BOOLEAN
);
COPY stock FROM 'products.xlsx';
SELECT * FROM stock;
```

```text
┌───────┬──────────┬──────────────┬────────────┬──────────┐
│  id   │   name   │    price     │   added    │ in_stock │
│ int32 │ varchar  │ decimal(6,2) │    date    │ boolean  │
├───────┼──────────┼──────────────┼────────────┼──────────┤
│     1 │ pen      │         1.50 │ 2024-03-01 │ true     │
│     2 │ notebook │         4.25 │ 2024-03-02 │ false    │
│     3 │ bag      │        19.99 │ 2024-03-05 │ true     │
└───────┴──────────┴──────────────┴────────────┴──────────┘
```

### Write a workbook

`COPY ... TO` writes a workbook when the file name ends in `.xlsx` or `FORMAT xlsx` is given. The header row is
written only with `HEADER true`:

```sql
COPY (SELECT * FROM range(3) t(n)) TO 'numbers.xlsx' (FORMAT xlsx);
SELECT * FROM 'numbers.xlsx';
```

```text
┌────────┐
│   A1   │
│ double │
├────────┤
│    0.0 │
│    1.0 │
│    2.0 │
└────────┘
```

Numbers are written as number cells, BOOLEAN as 1 and 0, DATE, TIME and TIMESTAMP as number cells with a date or
time format (so they read back with their type), and every other type as text.

| Option | Default | Meaning |
|---|---|---|
| `HEADER` | `false` | Write the column names as the first row |
| `SHEET` | `'Sheet1'` | The name of the sheet to write |
| `SHEET_ROW_LIMIT` | 1048576 | Fail when the result has more rows than this |
| `MODE` | `'create'` | `'create'` writes a new file; `'append'` adds a sheet to an existing file; `'replace'` rewrites one sheet of an existing file |

`MODE 'append'` adds a sheet and keeps the others:

```sql
COPY (SELECT 'restock bags' AS note)
TO 'products.xlsx' (FORMAT xlsx, HEADER true, SHEET 'notes', MODE 'append');
SELECT * FROM read_xlsx('products.xlsx', sheet = 'notes');
```

```text
┌──────────────┐
│     note     │
│   varchar    │
├──────────────┤
│ restock bags │
└──────────────┘
```

Appending a sheet that already exists is an error; `MODE 'replace'` rewrites it:

```sql
COPY (SELECT 'order more pens' AS note)
TO 'products.xlsx' (FORMAT xlsx, HEADER true, SHEET 'notes', MODE 'append');
```

```text
Invalid Input Error: Sheet 'notes' already exists in 'products.xlsx' (use REPLACE to overwrite)
```

```sql
COPY (SELECT 'order more pens' AS note)
TO 'products.xlsx' (FORMAT xlsx, HEADER true, SHEET 'notes', MODE 'replace');
SELECT * FROM read_xlsx('products.xlsx', sheet = 'notes');
```

```text
┌─────────────────┐
│      note       │
│     varchar     │
├─────────────────┤
│ order more pens │
└─────────────────┘
```

### Format numbers like Excel

The scalar function `text(number, format)`, also called `excel_text`, formats a number with an Excel number
format and returns VARCHAR:

```sql
SELECT text(1234.5, '#,##0.00') AS amount, excel_text(0.25, '0%') AS share,
       text(45352, 'yyyy-mm-dd') AS day;
```

```text
┌──────────┬─────────┬────────────┐
│  amount  │  share  │    day     │
│ varchar  │ varchar │  varchar   │
├──────────┼─────────┼────────────┤
│ 1,234.50 │ 25%     │ 2024-03-01 │
└──────────┴─────────┴────────────┘
```

## Avro

Avro stores rows with a schema in the file. The examples write a small file first:

```sql
CREATE TABLE events AS
SELECT * FROM (VALUES
    (1, 'login',  TIMESTAMP '2024-05-01 09:00:00', [1, 2]),
    (2, 'logout', TIMESTAMP '2024-05-01 17:30:00', [3])
) t(id, kind, ts, tags);
COPY events TO 'events.avro';
```

### Read Avro files

Name the file in `FROM`. A file name that ends in `.avro` is read as Avro:

```sql
SELECT * FROM 'events.avro';
```

```text
┌───────┬─────────┬─────────────────────┬─────────┐
│  id   │  kind   │         ts          │  tags   │
│ int32 │ varchar │      timestamp      │ int32[] │
├───────┼─────────┼─────────────────────┼─────────┤
│     1 │ login   │ 2024-05-01 09:00:00 │ [1, 2]  │
│     2 │ logout  │ 2024-05-01 17:30:00 │ [3]     │
└───────┴─────────┴─────────────────────┴─────────┘
```

The table function `read_avro` does the same, and takes a file, a glob pattern or a list of files. Only the
columns the query uses are decoded. Avro records become STRUCT, arrays LIST and maps MAP, and a union of NULL
and one type (the usual way to write a nullable field) becomes that type with NULLs.

| Option | Type | Default | Meaning |
|---|---|---|---|
| `filename` | BOOLEAN or VARCHAR | `false` | Add a column with the file name; a string names the column |
| `union_by_name` | BOOLEAN | `false` | Match the columns of several files by name |
| `hive_partitioning` | BOOLEAN | detected | Read `column=value` folder names as columns |
| `hive_types_autocast` | BOOLEAN | `true` | Detect the partition columns' types; `false` keeps them VARCHAR |

```sql
COPY (SELECT 3 AS id, 'login' AS kind) TO 'more_events.avro';
SELECT id, kind, filename
FROM read_avro(
    ['events.avro', 'more_events.avro'], union_by_name = true, filename = true
);
```

```text
┌───────┬─────────┬──────────────────┐
│  id   │  kind   │     filename     │
│ int32 │ varchar │     varchar      │
├───────┼─────────┼──────────────────┤
│     1 │ login   │ events.avro      │
│     2 │ logout  │ events.avro      │
│     3 │ login   │ more_events.avro │
└───────┴─────────┴──────────────────┘
```

`avro_metadata` returns the key–value metadata of a file's header, including its schema (`avro.schema`) and
codec (`avro.codec`):

```sql
SELECT * FROM avro_metadata('events.avro') WHERE key = 'avro.codec';
```

```text
┌────────────┬─────────┐
│    key     │  value  │
│  varchar   │ varchar │
├────────────┼─────────┤
│ avro.codec │ null    │
└────────────┴─────────┘
```

`COPY ... FROM` loads an Avro file into an existing table with the same columns:

```sql
CREATE TABLE events_copy (
    id INTEGER,
    kind VARCHAR,
    ts TIMESTAMP,
    tags INTEGER[]
);
COPY events_copy FROM 'events.avro';
SELECT count(*) FROM events_copy;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            2 │
└──────────────┘
```

### Write Avro files

`COPY ... TO` writes Avro when the file name ends in `.avro` or `FORMAT avro` is given. Every column is written
as a nullable Avro field.

| Option | Default | Meaning |
|---|---|---|
| `CODEC` | `'null'` | Block compression: `'null'` (none), `'deflate'`, `'snappy'`, `'zstandard'` or `'bzip2'` |
| `ROOT_NAME` | `'root'` | The name of the top-level record in the schema |
| `METADATA` | | A struct of extra key–value pairs for the file header |
| `FIELD_IDS` | | A struct of column names to field ids, stored as `field-id` in the schema |
| `SANITIZE_FIELD_NAMES` | `false` | Replace characters that Avro names cannot hold, instead of failing |

```sql
COPY events
TO 'events_snappy.avro' (FORMAT avro, CODEC 'snappy', METADATA {owner: 'ops'});
SELECT * FROM avro_metadata('events_snappy.avro') WHERE key <> 'avro.schema';
```

```text
┌────────────┬─────────┐
│    key     │  value  │
│  varchar   │ varchar │
├────────────┼─────────┤
│ avro.codec │ snappy  │
│ owner      │ ops     │
└────────────┴─────────┘
```

A column name must be a valid Avro name (letters, digits and `_`, not starting with a digit).
`SANITIZE_FIELD_NAMES` rewrites the other characters:

```sql
COPY (SELECT 1 AS "order id") TO 'names.avro' (FORMAT avro);
```

```text
Invalid Input Error: Invalid Avro identifier
```

```sql
COPY (SELECT 1 AS "order id")
TO 'names.avro' (FORMAT avro, SANITIZE_FIELD_NAMES true);
SELECT * FROM 'names.avro';
```

```text
┌─────────────┐
│ order_x20id │
│    int32    │
├─────────────┤
│           1 │
└─────────────┘
```

The writer takes BOOLEAN, INTEGER, BIGINT, FLOAT, DOUBLE, DECIMAL, VARCHAR, BLOB, UUID, DATE, TIME, TIMESTAMP
(with or without time zone, and TIMESTAMP_NS), and LIST, STRUCT and MAP of those. Cast other columns first:
TINYINT, SMALLINT, the unsigned types, HUGEINT, INTERVAL, ENUM and UNION are errors.

```sql
COPY (SELECT 1::SMALLINT AS n) TO 'small.avro';
```

```text
Not implemented Error: Can't convert logical type 'SMALLINT' to Avro type
```

```sql
COPY (SELECT 1::SMALLINT::INTEGER AS n) TO 'small.avro';
```
