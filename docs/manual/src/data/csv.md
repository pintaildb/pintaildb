# CSV

PintailDB reads and writes CSV files directly: you query a file as if it were a table, load it into a table, or
write a query result to a file. This page covers reading, the automatic detection of the file's format, the options of
`read_csv`, loading, writing, and what to do with rows that do not parse.

## Read a CSV file

Here is a small file:

```bash,run
cat > items.csv <<'EOF'
id,name,price,sold
1,pen,1.50,2024-01-05
2,notebook,4.25,2024-02-10
3,"bag, large",19.99,2024-03-15
EOF
cat items.csv
```

```text
id,name,price,sold
1,pen,1.50,2024-01-05
2,notebook,4.25,2024-02-10
3,"bag, large",19.99,2024-03-15
```

Put the file name in the `FROM` clause. A name that ends in `.csv` (or `.csv.gz`, `.csv.zst`, `.tsv`) is read as a CSV
file:

```sql
SELECT * FROM 'items.csv';
```

```text
┌───────┬────────────┬────────┬────────────┐
│  id   │    name    │ price  │    sold    │
│ int64 │  varchar   │ double │    date    │
├───────┼────────────┼────────┼────────────┤
│     1 │ pen        │    1.5 │ 2024-01-05 │
│     2 │ notebook   │   4.25 │ 2024-02-10 │
│     3 │ bag, large │  19.99 │ 2024-03-15 │
└───────┴────────────┴────────┴────────────┘
```

The same with the `read_csv` table function, which takes the [options](#options) below. `read_csv_auto` is another
name for it.

```sql
SELECT name, price FROM read_csv('items.csv') WHERE price > 2;
```

```text
┌────────────┬────────┐
│    name    │ price  │
│  varchar   │ double │
├────────────┼────────┤
│ notebook   │   4.25 │
│ bag, large │  19.99 │
└────────────┴────────┘
```

A file read this way works anywhere a table does: in joins, subqueries, `CREATE TABLE ... AS` and so on (see
[SELECT](../sql/select.md)). `DESCRIBE` shows the columns and types it gets:

```sql
DESCRIBE SELECT * FROM 'items.csv';
```

```text
┌───────────────┐
│   items.csv   │
│               │
│ id    bigint  │
│ name  varchar │
│ price double  │
│ sold  date    │
└───────────────┘
```

## Read several files

A glob pattern reads every file that matches it, as one table. `*` matches any part of a name, `?` one character, and
`**` any number of folders. A list of names reads those files.

```sql
COPY (SELECT 1 AS id, 'a' AS x) TO 'part1.csv';
COPY (SELECT 2 AS id, 'b' AS x) TO 'part2.csv';
SELECT * FROM 'part*.csv' ORDER BY id;
```

```text
┌───────┬─────────┐
│  id   │    x    │
│ int64 │ varchar │
├───────┼─────────┤
│     1 │ a       │
│     2 │ b       │
└───────┴─────────┘
```

`filename = true` adds a column with the file each row came from:

```sql
SELECT * FROM read_csv(['part1.csv', 'part2.csv'], filename = true);
```

```text
┌───────┬─────────┬───────────┐
│  id   │    x    │ filename  │
│ int64 │ varchar │  varchar  │
├───────┼─────────┼───────────┤
│     1 │ a       │ part1.csv │
│     2 │ b       │ part2.csv │
└───────┴─────────┴───────────┘
```

### Files with different columns

By default the files must have the same columns, in the same order. With `union_by_name = true` the columns are
matched by name; a column that a file does not have is NULL for its rows.

```sql
COPY (SELECT 3 AS id, 4.5 AS y) TO 'other.csv';
SELECT * FROM read_csv(['part1.csv', 'other.csv'], union_by_name = true);
```

```text
┌───────┬─────────┬────────┐
│  id   │    x    │   y    │
│ int64 │ varchar │ double │
├───────┼─────────┼────────┤
│     1 │ a       │   NULL │
│     3 │ NULL    │    4.5 │
└───────┴─────────┴────────┘
```

### Partitioned folders

Folders named `key=value` (as `COPY ... (PARTITION_BY ...)` writes them, see [COPY](copy.md)) become columns:

```sql
COPY (SELECT * FROM (VALUES (1, 2023), (2, 2024)) t(x, year))
TO 'sales' (FORMAT csv, PARTITION_BY (year));
SELECT * FROM read_csv('sales/*/*.csv', hive_partitioning = true) ORDER BY x;
```

```text
┌───────┬───────┐
│   x   │ year  │
│ int64 │ int64 │
├───────┼───────┤
│     1 │  2023 │
│     2 │  2024 │
└───────┴───────┘
```

A pattern that matches no file is an error; with `allow_empty = true` it reads no rows instead.

## Automatic detection

Unless you set them, `read_csv` works out the format of the file from a sample of its rows (the first 20480 by
default):

- the delimiter (`,`, `|`, `;` or tab), the quote character, and the escape character;
- whether the first line is a header;
- lines to skip at the top, and comment lines;
- the type of each column: BOOLEAN, BIGINT, DOUBLE, TIME, DATE, TIMESTAMP, or else VARCHAR;
- the format of dates and timestamps, such as `%d/%m/%Y`.

```bash,run
cat > weather.csv <<'EOF'
city;temp;day
Oslo;-3.5;05/01/2024
Rome;12.0;06/01/2024
EOF
```

```sql
SELECT * FROM 'weather.csv';
```

```text
┌─────────┬────────┬────────────┐
│  city   │  temp  │    day     │
│ varchar │ double │    date    │
├─────────┼────────┼────────────┤
│ Oslo    │   -3.5 │ 2024-01-05 │
│ Rome    │   12.0 │ 2024-01-06 │
└─────────┴────────┴────────────┘
```

### See what was detected

`sniff_csv` returns what the detection found, as one row. Its `Prompt` column is a `read_csv` call with every
setting spelled out, which you can copy and change.

```sql
SELECT Delimiter, Quote, HasHeader, DateFormat, Columns
FROM sniff_csv('weather.csv');
```

```text
┌───────────┬─────────┬───────────┬────────────┬────────────────────────────────────────────────────────────────────────────────────────────────┐
│ Delimiter │  Quote  │ HasHeader │ DateFormat │                                            Columns                                             │
│  varchar  │ varchar │  boolean  │  varchar   │                            struct("name" varchar, "type" varchar)[]                            │
├───────────┼─────────┼───────────┼────────────┼────────────────────────────────────────────────────────────────────────────────────────────────┤
│ ;         │ (empty) │ true      │ %d/%m/%Y   │ [{'name': city, 'type': VARCHAR}, {'name': temp, 'type': DOUBLE}, {'name': day, 'type': DATE}] │
└───────────┴─────────┴───────────┴────────────┴────────────────────────────────────────────────────────────────────────────────────────────────┘
```

```sql
.mode line
SELECT Prompt FROM sniff_csv('weather.csv');
.mode duckbox
```

```text
Prompt = FROM read_csv('weather.csv', auto_detect=false, delim=';', quote='', escape='', new_line='\n', skip=0, comment='', header=true, columns={'city': 'VARCHAR', 'temp': 'DOUBLE', 'day': 'DATE'}, dateformat='%d/%m/%Y');
```

`sniff_csv` takes the same options as `read_csv`, so you can check what a setting changes before you read the file.

## Options

Options are named arguments of `read_csv`: `read_csv('file.csv', delim = ';', header = true)`. Any option you
give is used as it is; the rest are still detected.

| Option | Type | Default | Meaning |
|---|---|---|---|
| `delim`, `sep` | VARCHAR | detected | the character (or string) between values |
| `quote` | VARCHAR | detected | the quote character |
| `escape` | VARCHAR | detected | the character that escapes a quote inside a quoted value |
| `new_line` | VARCHAR | detected | the line ending: `'\n'`, `'\r'` or `'\r\n'` |
| `header` | BOOLEAN | detected | whether the first line holds the column names |
| `skip` | BIGINT | detected | lines to skip at the top of the file |
| `comment` | VARCHAR | detected | lines that start with this character are skipped |
| `columns` | STRUCT | detected | the names and types of all columns: `{'id': 'INTEGER', 'name': 'VARCHAR'}` |
| `names`, `column_names` | VARCHAR[] | from the header | the column names, in order |
| `types`, `dtypes`, `column_types` | STRUCT or VARCHAR[] | detected | the types of some columns, by name (a struct) or by position (a list) |
| `auto_detect` | BOOLEAN | true | detect what is not set; give `false` with `columns` to skip detection |
| `all_varchar` | BOOLEAN | false | read every column as VARCHAR |
| `auto_type_candidates` | VARCHAR[] | | the types detection may choose from |
| `sample_size` | BIGINT | 20480 | rows read to detect the format; `-1` reads the whole file |
| `nullstr`, `null` | VARCHAR or VARCHAR[] | empty value | the text (or texts) that mean NULL |
| `allow_quoted_nulls` | BOOLEAN | true | a quoted empty value `""` is NULL too |
| `force_not_null` | VARCHAR[] | | columns whose empty values are empty strings, not NULL |
| `dateformat` | VARCHAR | detected | the format of DATE values, such as `'%d/%m/%Y'` |
| `timestampformat` | VARCHAR | detected | the format of TIMESTAMP values |
| `decimal_separator` | VARCHAR | `.` | `'.'` or `','`, for numbers such as `3,5` |
| `thousands` | VARCHAR | | a thousands separator to drop from numbers, such as `','` |
| `normalize_names` | BOOLEAN | false | make column names lower case and turn other characters into `_` |
| `null_padding` | BOOLEAN | false | rows with too few values get NULL for the rest |
| `ignore_errors` | BOOLEAN | false | skip rows that do not parse |
| `store_rejects` | BOOLEAN | false | skip rows that do not parse and record them (see [Bad rows](#bad-rows)) |
| `rejects_table`, `rejects_scan` | VARCHAR | `reject_errors`, `reject_scans` | the tables `store_rejects` writes to |
| `rejects_limit` | BIGINT | 0 (no limit) | the most rejected rows to record per file |
| `max_line_size` | BIGINT | 2000000 | the longest line, in bytes |
| `compression` | VARCHAR | from the file name | `'gzip'`, `'zstd'` or `'none'` |
| `encoding` | VARCHAR | `'utf-8'` | the file's encoding |
| `filename` | BOOLEAN | false | add a `filename` column |
| `union_by_name` | BOOLEAN | false | match the columns of several files by name |
| `hive_partitioning` | BOOLEAN | detected | read `key=value` folder names as columns |
| `allow_empty` | BOOLEAN | false | a pattern that matches no file reads no rows |

The rest of this section shows the options at work.

### Delimiter, quote and escape

```bash,run
cat > quotes.csv <<'EOF'
id|txt
1|'it\'s here'
2|'a| b'
EOF
```

```sql
SELECT * FROM read_csv('quotes.csv', delim = '|', quote = '''', escape = '\');
```

```text
┌───────┬───────────┐
│  id   │    txt    │
│ int64 │  varchar  │
├───────┼───────────┤
│     1 │ it's here │
│     2 │ a| b      │
└───────┴───────────┘
```

### Header, names and skipped lines

`header = false` reads the first line as data; the columns are then named `column0`, `column1`, ... unless you give
`names`. `skip` drops lines at the top, and `comment` drops lines that start with a character.

```bash,run
cat > report.csv <<'EOF'
# exported 2024-03-01
First Name,Total $
Ann,12
# a note
Bob,7
EOF
```

```sql
SELECT * FROM read_csv('report.csv', comment = '#');
```

```text
┌────────────┬─────────┐
│ First Name │ Total $ │
│  varchar   │  int64  │
├────────────┼─────────┤
│ Ann        │      12 │
│ Bob        │       7 │
└────────────┴─────────┘
```

```sql
SELECT * FROM read_csv('report.csv', comment = '#', normalize_names = true);
```

```text
┌────────────┬───────┐
│ first_name │ total │
│  varchar   │ int64 │
├────────────┼───────┤
│ Ann        │    12 │
│ Bob        │     7 │
└────────────┴───────┘
```

```sql
SELECT *
FROM read_csv(
    'items.csv', skip = 1, header = false, names = ['a', 'b', 'c', 'd']
);
```

```text
┌───────┬────────────┬────────┬────────────┐
│   a   │     b      │   c    │     d      │
│ int64 │  varchar   │ double │    date    │
├───────┼────────────┼────────┼────────────┤
│     1 │ pen        │    1.5 │ 2024-01-05 │
│     2 │ notebook   │   4.25 │ 2024-02-10 │
│     3 │ bag, large │  19.99 │ 2024-03-15 │
└───────┴────────────┴────────┴────────────┘
```

### Column types

`types` sets the type of some columns and lets detection find the rest. Give a struct to name the columns, or a list
for the first columns in order:

```sql
SELECT *
FROM read_csv('items.csv', types = {'id': 'VARCHAR', 'price': 'DECIMAL(6,2)'});
```

```text
┌─────────┬────────────┬──────────────┬────────────┐
│   id    │    name    │    price     │    sold    │
│ varchar │  varchar   │ decimal(6,2) │    date    │
├─────────┼────────────┼──────────────┼────────────┤
│ 1       │ pen        │         1.50 │ 2024-01-05 │
│ 2       │ notebook   │         4.25 │ 2024-02-10 │
│ 3       │ bag, large │        19.99 │ 2024-03-15 │
└─────────┴────────────┴──────────────┴────────────┘
```

`columns` gives every column a name and a type; the file must have that many columns. With `auto_detect = false`
nothing is detected, so give the delimiter and header too:

```sql
SELECT *
FROM read_csv(
    'items.csv', auto_detect = false, delim = ',', header = true,
    columns = {
        'item': 'INTEGER', 'label': 'VARCHAR', 'cost': 'DOUBLE', 'day': 'DATE'
    }
);
```

```text
┌───────┬────────────┬────────┬────────────┐
│ item  │   label    │  cost  │    day     │
│ int32 │  varchar   │ double │    date    │
├───────┼────────────┼────────┼────────────┤
│     1 │ pen        │    1.5 │ 2024-01-05 │
│     2 │ notebook   │   4.25 │ 2024-02-10 │
│     3 │ bag, large │  19.99 │ 2024-03-15 │
└───────┴────────────┴────────┴────────────┘
```

`all_varchar = true` reads every column as text, which you can then convert yourself with casts
(see [Casting](../sql/types/casting.md)):

```sql
SELECT * FROM read_csv('items.csv', all_varchar = true) LIMIT 1;
```

```text
┌─────────┬─────────┬─────────┬────────────┐
│   id    │  name   │  price  │    sold    │
│ varchar │ varchar │ varchar │  varchar   │
├─────────┼─────────┼─────────┼────────────┤
│ 1       │ pen     │ 1.50    │ 2024-01-05 │
└─────────┴─────────┴─────────┴────────────┘
```

### NULL values

An empty value is NULL. `nullstr` sets the text that means NULL instead (or a list of texts); an empty value is then an
empty string.

```bash,run
cat > notes.csv <<'EOF'
id,note
1,N/A
2,
3,ok
EOF
```

```sql
SELECT id, note, note IS NULL AS is_null
FROM read_csv('notes.csv', nullstr = 'N/A');
```

```text
┌───────┬─────────┬─────────┐
│  id   │  note   │ is_null │
│ int64 │ varchar │ boolean │
├───────┼─────────┼─────────┤
│     1 │ NULL    │ true    │
│     2 │         │ false   │
│     3 │ ok      │ false   │
└───────┴─────────┴─────────┘
```

`force_not_null` keeps the empty values of the columns it names as empty strings:

```sql
SELECT id, note IS NULL AS is_null
FROM read_csv('notes.csv', force_not_null = ['note']);
```

```text
┌───────┬─────────┐
│  id   │ is_null │
│ int64 │ boolean │
├───────┼─────────┤
│     1 │ false   │
│     2 │ false   │
│     3 │ false   │
└───────┴─────────┘
```

### Dates, timestamps and numbers

`dateformat` and `timestampformat` take the format strings of `strptime` (see
[Date and time functions](../functions/date.md)). `thousands` and `decimal_separator` read numbers written with
other separators.

```bash,run
cat > orders.csv <<'EOF'
at;amount
2024/01/05 10:30;1.200,50
2024/02/01 08:00;35,00
EOF
```

```sql
SELECT * FROM read_csv('orders.csv', timestampformat = '%Y/%m/%d %H:%M',
                       decimal_separator = ',', thousands = '.');
```

```text
┌─────────────────────┬────────┐
│         at          │ amount │
│      timestamp      │ double │
├─────────────────────┼────────┤
│ 2024-01-05 10:30:00 │ 1200.5 │
│ 2024-02-01 08:00:00 │   35.0 │
└─────────────────────┴────────┘
```

### Short rows

A row with fewer values than the header is an error, unless `null_padding = true` fills the missing values with NULL:

```bash,run
printf 'a,b,c\n1,2,3\n4,5\n6,7,8\n' > short.csv
```

```sql
SELECT * FROM read_csv('short.csv', null_padding = true);
```

```text
┌───────┬───────┬───────┐
│   a   │   b   │   c   │
│ int64 │ int64 │ int64 │
├───────┼───────┼───────┤
│     1 │     2 │     3 │
│     4 │     5 │  NULL │
│     6 │     7 │     8 │
└───────┴───────┴───────┘
```

### Compressed files

A file whose name ends in `.gz` or `.zst` is decompressed as it is read. For other names, set `compression`:

```sql
COPY (SELECT * FROM range(3) t(n))
TO 'numbers.dat' (FORMAT csv, COMPRESSION gzip);
SELECT sum(n) FROM read_csv('numbers.dat', compression = 'gzip');
```

```text
┌────────┐
│ sum(n) │
│ int128 │
├────────┤
│      3 │
└────────┘
```

### Line size

`max_line_size` is the longest line the reader accepts, in bytes:

```sql
SELECT * FROM read_csv('items.csv', max_line_size = 25);
```

```text
Invalid Input Error: Maximum line size of 25 bytes exceeded. Actual Size:27 bytes.
Possible Solution: Change the maximum length size, e.g., max_line_size=29
```

## Bad rows

A value that does not convert to its column's type stops the query with an error that names the line:

```bash,run
cat > readings.csv <<'EOF'
sensor,value
1,20
x,21
3,22
EOF
```

```sql
SELECT * FROM read_csv('readings.csv', types = {'sensor': 'INTEGER'});
```

```text
Conversion Error: CSV Error on Line: 3
Original Line: x,21
Error when converting column "sensor". Could not convert string "x" to 'INTEGER'
Column sensor is being converted as type INTEGER
This type was either manually set or derived from an existing table. Select a different type to correctly parse this column.
* Check whether the null string value is set correctly (e.g., nullstr = 'N/A')

  file = readings.csv
  delimiter = , (Auto-Detected)
  quote = (empty) (Auto-Detected)
  escape = (empty) (Auto-Detected)
  new_line = \n (Auto-Detected)
  header = true (Auto-Detected)
  skip_rows = 0 (Auto-Detected)
  comment = (empty) (Auto-Detected)
  strict_mode = true (Auto-Detected)
  date_format =  (Auto-Detected)
  timestamp_format =  (Auto-Detected)
  null_padding = 0
  sample_size = 20480
  ignore_errors = false
  all_varchar = 0
```

`ignore_errors = true` skips such rows:

```sql
SELECT *
FROM read_csv(
    'readings.csv', types = {'sensor': 'INTEGER'}, ignore_errors = true
);
```

```text
┌────────┬───────┐
│ sensor │ value │
│ int32  │ int64 │
├────────┼───────┤
│      1 │    20 │
│      3 │    22 │
└────────┴───────┘
```

`store_rejects = true` skips them too, and records each one in the temporary table `reject_errors` (and the settings of
the read in `reject_scans`). `rejects_table` and `rejects_scan` choose other names.

```sql
SELECT *
FROM read_csv(
    'readings.csv', types = {'sensor': 'INTEGER'}, store_rejects = true
);
SELECT line, column_name, error_type::VARCHAR AS error_type, csv_line,
       error_message
FROM reject_errors;
```

```text
┌────────┬───────┐
│ sensor │ value │
│ int32  │ int64 │
├────────┼───────┤
│      1 │    20 │
│      3 │    22 │
└────────┴───────┘
┌────────┬─────────────┬────────────┬──────────┬──────────────────────────────────────────────────────────────────────────────────┐
│  line  │ column_name │ error_type │ csv_line │                                  error_message                                   │
│ uint64 │   varchar   │  varchar   │ varchar  │                                     varchar                                      │
├────────┼─────────────┼────────────┼──────────┼──────────────────────────────────────────────────────────────────────────────────┤
│      3 │ sensor      │ CAST       │ x,21     │ Error when converting column "sensor". Could not convert string "x" to 'INTEGER' │
└────────┴─────────────┴────────────┴──────────┴──────────────────────────────────────────────────────────────────────────────────┘
```

The error types are `CAST`, `MISSING COLUMNS`, `TOO MANY COLUMNS`, `UNQUOTED VALUE`, `LINE SIZE OVER MAXIMUM`,
`INVALID ENCODING` and `INVALID STATE`.

## Load into a table

`CREATE TABLE ... AS` makes a table with the file's columns and types:

```sql
CREATE TABLE items AS SELECT * FROM 'items.csv';
SELECT * FROM items;
```

```text
┌───────┬────────────┬────────┬────────────┐
│  id   │    name    │ price  │    sold    │
│ int64 │  varchar   │ double │    date    │
├───────┼────────────┼────────┼────────────┤
│     1 │ pen        │    1.5 │ 2024-01-05 │
│     2 │ notebook   │   4.25 │ 2024-02-10 │
│     3 │ bag, large │  19.99 │ 2024-03-15 │
└───────┴────────────┴────────┴────────────┘
```

To load into a table that already exists, use `INSERT INTO ... SELECT` or `COPY ... FROM`. `COPY` reads the
file with the table's column types, and takes the options of `read_csv` in parentheses (`DELIMITER` is another name
for `delim`):

```sql
CREATE TABLE stock (id INTEGER, name VARCHAR, price DECIMAL(6,2), sold DATE);
INSERT INTO stock SELECT * FROM read_csv('items.csv');
COPY stock FROM 'items.csv' (HEADER, DELIMITER ',');
SELECT count(*) FROM stock;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            6 │
└──────────────┘
```

`COPY ... FROM` takes `IGNORE_ERRORS` and `STORE_REJECTS` too:

```sql
CREATE TABLE readings (sensor INTEGER, value INTEGER);
COPY readings FROM 'readings.csv' (IGNORE_ERRORS);
SELECT * FROM readings;
```

```text
┌────────┬───────┐
│ sensor │ value │
│ int32  │ int32 │
├────────┼───────┤
│      1 │    20 │
│      3 │    22 │
└────────┴───────┘
```

See [COPY](copy.md) for the statement itself.

## Write a CSV file

`COPY table TO 'file.csv'` or `COPY (query) TO 'file.csv'` writes a CSV file, with a header line by default. The
examples here write to `/dev/stdout`, which prints the file in the shell:

```sql
COPY items TO '/dev/stdout';
```

```text
id,name,price,sold
1,pen,1.5,2024-01-05
2,notebook,4.25,2024-02-10
3,"bag, large",19.99,2024-03-15
```

Options of `COPY ... TO` for CSV:

| Option | Default | Meaning |
|---|---|---|
| `HEADER` | true | write the column names on the first line |
| `DELIMITER`, `DELIM`, `SEP` | `,` | the character between values |
| `QUOTE` | `"` | the quote character |
| `ESCAPE` | the quote | the character written before a quote inside a quoted value |
| `FORCE_QUOTE` | | columns to quote always: a list of names, or `*` for all |
| `NULL`, `NULLSTR` | empty | the text written for NULL |
| `DATEFORMAT` | ISO 8601 | the format of DATE values |
| `TIMESTAMPFORMAT` | ISO 8601 | the format of TIMESTAMP values |
| `NEW_LINE` | `'\n'` | the line ending |
| `COMPRESSION` | from the file name | `gzip`, `zstd` or `none` |

```sql
COPY (SELECT id, name, NULLIF(id, 2) AS maybe, sold FROM items)
TO '/dev/stdout' (
    HEADER false, DELIMITER ';', FORCE_QUOTE (name), NULL 'NA',
    DATEFORMAT '%d.%m.%Y'
);
```

```text
1;"pen";1;05.01.2024
2;"notebook";NA;10.02.2024
3;"bag, large";3;15.03.2024
```

```sql
COPY (SELECT TIMESTAMP '2024-01-02 03:04:05' AS at, 'say "hi"' AS txt)
  TO '/dev/stdout' (TIMESTAMPFORMAT '%Y%m%d %H%M', QUOTE '''', FORCE_QUOTE *);
```

```text
'at','txt'
'20240102 0304','say "hi"'
```

A name that ends in `.gz` or `.zst` is compressed; `COMPRESSION` sets it for other names.

```sql
COPY items TO 'items.csv.gz';
COPY items TO 'items.dat' (FORMAT csv, COMPRESSION zstd);
SELECT count(*) FROM 'items.csv.gz';
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            3 │
└──────────────┘
```
