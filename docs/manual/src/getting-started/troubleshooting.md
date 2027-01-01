# Troubleshooting

This page lists the errors and surprises people meet most, with the cause and what to do. Search it for a few words of the
message you got.

## Files and databases

### Could not set lock on file

```text,no-check
IO Error: Could not set lock on file "shop.db": Conflicting lock is held by another process.
```

Another program has the database open: a second shell, a Python session or notebook that is still running, or a server. One
process at a time can have a file open for writing, and meanwhile no other can even read it.

- Close the other program, or its connection (`con.close()` in Python). On macOS and Linux, `lsof shop.db` shows which
  program it is.
- If all of them only read, open the file read-only in each: `pintaildb -readonly shop.db`, or
  `pintaildb.connect("shop.db", read_only=True)`.
- If several programs have to write, let one own the file, such as the [server](../interfaces/server.md). Dashboards and SQL
  tools [connect to it](../interfaces/connect-tools.md) too.

Within one process, any number of connections can read and write. See
[Several processes](../storage/file.md#several-processes).

### It is not a valid PintailDB database file

```text,no-check
IO Error: The file "notes.db" exists, but it is not a valid PintailDB database file!
```

The file is something else, or its beginning was overwritten. Many programs use the ending `.db`. For a file of SQLite, see
[SQLite databases](../data/sqlite.md). A CSV or Parquet file isn't opened as a database, but read in a query:
`FROM 'sales.parquet'`.

### Corrupt database file

A message with `Corrupt database file` or `does not match stored checksum` means that a part of the file is damaged. Copy the
file and the `.wal` file beside it before you try anything, then follow
[A database file that doesn't open](../storage/damaged.md).

### My tables are gone

Without a file name, the shell and `pintaildb.connect()` open a database in memory, which is lost when the program ends.
Give a name to keep it: `pintaildb shop.db`, or `pintaildb.connect("shop.db")`.

A name without a folder means the folder you are in, and a file that doesn't exist is created. So the same command in
another folder opens a new, empty database. Give the whole path to be sure which file you open.

### Table with name sales.csv does not exist

```sql
FROM 'sales.csv';
```

```text
Catalog Error: Table with name sales.csv does not exist!
Did you mean "pg_tablespace or sqlite_schema"?

LINE 1: FROM 'sales.csv';
             ^^^^^^^^^^^
```

The file isn't there, so the name was looked up as a table. A relative path starts at the folder in which the program was
started, which for a notebook or a service may not be the one you expect. List what PintailDB sees with
`FROM glob('*')`, or give the whole path.

## Memory and disk

### Out of Memory Error

```text,no-check
Out of Memory Error: could not allocate block of size 192.0 KiB (18.9 MiB/19.0 MiB used)
```

The query needs more than `memory_limit` allows. Sorts, joins and `GROUP BY` write to temporary files when memory runs out,
but some work has to stay in memory: window functions, for example, or `string_agg` and `median` over one large group.

- If the machine has memory to spare, raise the limit: `SET memory_limit = '12GB'`.
- Use fewer threads, as each has its own working memory: `SET threads = 4`.
- Work on less at a time: select only the columns you need, and filter before you join or sort.

See [When the limit is reached](../config/resources.md#when-the-limit-is-reached).

### Could not spill data to disk, or failed to offload data block

These are also an `Out of Memory Error`, but about the temporary files. The first says that there is no folder for them, so set
one: `SET temp_directory = '/path/with/room'`. The second says that they reached `max_temp_directory_size`. Raise that, or
choose a folder on a larger disk. See [Temporary files](../config/resources.md#temporary-files).

### The file doesn't get smaller after a DELETE

The free space is used again for new rows, but the file keeps its size. To get a smaller file, copy the database into a new
one, as in [Reclaim space](../storage/file.md#reclaim-space).

## CSV files

Types, delimiter and header are detected from the first 20,480 rows. Most trouble comes from a file that looks different
further down, or that can be read in two ways. `DESCRIBE FROM 'file.csv'` shows what was detected.

### Could not convert string

```text,no-check
Conversion Error: CSV Error on Line: 30002
Original Line: 30000,A7
Error when converting column "code". Could not convert string "A7" to 'BIGINT'
```

The first rows had only numbers, and then came a text. Name the type of the column, or look at the whole file first:

```sql,no-run
FROM read_csv('codes.csv', types = {'code': 'VARCHAR'});
FROM read_csv('codes.csv', sample_size = -1);
```

If the value is a mistake in the file, `ignore_errors = true` leaves out such rows, and `store_rejects = true` also keeps a
list of them. See [Bad rows](../data/csv.md#bad-rows). If it stands for a missing value, such as `N/A`, use
`nullstr = 'N/A'`.

### All in one column

```bash,run
printf 'a,b,c\n1,2,3\n4,5\n6,7,8\n' > short.csv
```

```sql
FROM 'short.csv';
```

```text
┌─────────┐
│  a,b,c  │
│ varchar │
├─────────┤
│ 1,2,3   │
│ 4,5     │
│ 6,7,8   │
└─────────┘
```

A row has fewer values than the others, so the comma didn't look like the delimiter. Say what the file is like, and fill short
rows with `NULL`:

```sql
FROM read_csv('short.csv', header = true, null_padding = true);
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

### Day and month are swapped

`03/04/2026` can be March 4 or April 3. When every date of the file can be read both ways, the day is taken to come first. Give
the format if the month does:

```bash,run
printf 'id,born\n1,03/04/2026\n2,05/04/2026\n' > born.csv
```

```sql
SELECT a.id, a.born AS detected, b.born AS month_first
FROM 'born.csv' a
JOIN read_csv('born.csv', dateformat = '%m/%d/%Y') b USING (id)
ORDER BY id;
```

```text
┌───────┬────────────┬─────────────┐
│  id   │  detected  │ month_first │
│ int64 │    date    │    date     │
├───────┼────────────┼─────────────┤
│     1 │ 2026-04-03 │ 2026-03-04  │
│     2 │ 2026-04-05 │ 2026-05-04  │
└───────┴────────────┴─────────────┘
```

### Numbers with a comma are text

Numbers such as `3,50` need `decimal_separator = ','`:

```bash,run
printf 'name;amount\nAnn;3,50\nBen;4,20\n' > euro.csv
```

```sql
FROM read_csv('euro.csv', decimal_separator = ',');
```

```text
┌─────────┬────────┐
│  name   │ amount │
│ varchar │ double │
├─────────┼────────┤
│ Ann     │    3.5 │
│ Ben     │    4.2 │
└─────────┴────────┘
```

### The first row became the header

If every column of a file is text, its first row can't be told from a header. Name the columns:
`read_csv('people.csv', header = false, names = ['name', 'city'])`.

### This file is not utf-8 encoded

Files from older programs are often in another encoding: `read_csv('old.csv', encoding = 'latin-1')`.

## Remote files

| The message has | Cause | What to do |
|---|---|---|
| `HTTP 404 Not Found` | There is no such file | Check the address; upper and lower case count |
| `HTTP 403 Forbidden` | The server refuses: no credentials, wrong ones, or no right to this file | For S3 and the like, [create a secret](../data/remote.md#create-secret) |
| `Could not establish connection` | The name of the server is wrong, or a network, proxy or firewall is in the way | Open the address in a browser on the same machine; for a proxy, see the [HTTP settings](../data/remote.md#http-settings) |
| `Invalid Parquet file` | The server sent something else, often a web page | Use the link to the file itself, not to the page that shows it |

`FROM which_secret('s3://my-bucket/sales.parquet', 's3')` shows which secret is used for an address, if any. See
[Scope](../data/remote.md#scope-which-secret-a-url-uses).

## SQL

### Referenced column not found, with a text in double quotes

Double quotes are for names, single quotes for text:

```sql
CREATE TABLE people (name VARCHAR, age VARCHAR);
INSERT INTO people VALUES ('Ann', '31'), ('Ben', 'unknown');
SELECT age FROM people WHERE name = "Ann";
```

```text
Binder Error: Referenced column "Ann" not found in FROM clause!
Candidate bindings: "name"

LINE 1: SELECT age FROM people WHERE name = "Ann";
                                            ^^^^^
```

Write `WHERE name = 'Ann'`.

### Must appear in the GROUP BY clause

Each column in the result of a `GROUP BY` has to be grouped by, or be inside an aggregate such as `sum` or `max`.
`GROUP BY ALL` groups by every column that isn't in an aggregate. If any value of the group will do, use `any_value(name)`.

### No function matches the given name and argument types

Often a number is stored as text, as in `sum(age)` here. Cast it. `try_cast` gives `NULL` where a plain cast would stop with
an error, which also finds the values that are in the way:

```sql
SELECT age FROM people WHERE try_cast(age AS INTEGER) IS NULL;
SELECT sum(try_cast(age AS INTEGER)) AS total FROM people;
```

```text
┌─────────┐
│   age   │
│ varchar │
├─────────┤
│ unknown │
└─────────┘
┌────────┐
│ total  │
│ int128 │
├────────┤
│     31 │
└────────┘
```

### Current transaction is aborted

An earlier statement since `BEGIN` failed, and all that follow are refused. Run `ROLLBACK`, then start the transaction again.
See [Errors inside a transaction](../sql/databases.md#errors-inside-a-transaction).

### NOT IN returns no rows

If the list or subquery has a `NULL`, `NOT IN` is never true, as the unknown value might be the one you look for. Use
`NOT EXISTS`, or leave the `NULL`s out of the subquery. See [Expressions and NULL](../sql/expressions.md).

## A slow query

Put `EXPLAIN ANALYZE` in front of it: it runs the query and shows the time and the number of rows of each step. Look for
the step with the most time, and for a join that returns far more rows than it reads, which usually lacks a condition.

- A CSV file that is read again and again is worth loading into a table or writing as Parquet.
- Select only the columns you need: the others aren't read at all from tables and Parquet files.
- Insert many rows with one statement or in one transaction, not each on its own.

[Performance tips](../storage/performance.md) has more.

## Common questions

**How many programs can use a database file?** One that writes, or any number that only read. See
[Could not set lock on file](#could-not-set-lock-on-file).

**How do I move a database to another machine?** Close every program that has it open, then copy the file. If there is a
`.wal` file beside it, copy that too: it has the latest changes. To take the data to another program, write it as Parquet or
CSV with [EXPORT DATABASE](../data/copy.md).

**How do I make a backup while it is in use?** From the program that has it open, copy the database into a new file with
[COPY FROM DATABASE](../sql/databases.md#copy-from-database). Don't copy the file itself while something writes to it.

**Which version do I have?** `SELECT version();`, or `pintaildb --version`.

## Still stuck?

Search the [issues](https://github.com/pintaildb/pintaildb/issues), or open a new one with the version, the whole message and,
if you can, a few lines of SQL that show it. An `Internal Error` is always a fault in PintailDB, so please report it.
Issues are public: leave out passwords, keys and private data.
