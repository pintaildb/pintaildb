# Quick start

This page takes you from nothing to query results in about five minutes. You need the `pintaildb` shell; see
[Install](install.md) if you do not have it yet.

## Open the shell

Run `pintaildb` with no arguments to open a database in memory:

```bash
pintaildb
```

```text
v0.4.4 (pintaildb)
Enter ".help" for usage hints.
D
```

`D` is the prompt; a later version shows `memory>` instead. Type a SQL statement, end it with `;` and press Enter.
Type `.quit` to leave. A database in memory is gone when you quit.

To keep your data, give the shell a file name. The file is created if it does not exist:

```bash
pintaildb birds.db
```

You can also run one command and exit with `-c`, which is handy in scripts:

```bash,run
pintaildb -c "SELECT 42 AS answer"
```

```text
┌────────┐
│ answer │
│ int32  │
├────────┤
│     42 │
└────────┘
```

The rest of this page assumes you opened `pintaildb birds.db`.

## Create a table and insert rows

<!-- doccheck: db birds.db -->
```sql
CREATE TABLE birds (id INTEGER, name VARCHAR, weight DOUBLE);
INSERT INTO birds VALUES
    (1, 'Mallard', 1.1), (2, 'Pintail', 0.9), (3, 'Teal', 0.35),
    (4, 'Eider', 2.2);
SELECT * FROM birds;
```

```text
┌───────┬─────────┬────────┐
│  id   │  name   │ weight │
│ int32 │ varchar │ double │
├───────┼─────────┼────────┤
│     1 │ Mallard │    1.1 │
│     2 │ Pintail │    0.9 │
│     3 │ Teal    │   0.35 │
│     4 │ Eider   │    2.2 │
└───────┴─────────┴────────┘
```

Each result shows the column names and, under them, the column types.

## Query

Filter and sort:

```sql
SELECT name, weight FROM birds WHERE weight > 0.5 ORDER BY weight DESC;
```

```text
┌─────────┬────────┐
│  name   │ weight │
│ varchar │ double │
├─────────┼────────┤
│ Eider   │    2.2 │
│ Mallard │    1.1 │
│ Pintail │    0.9 │
└─────────┴────────┘
```

Aggregate:

```sql
SELECT count(*) AS birds, round(avg(weight), 2) AS avg_weight FROM birds;
```

```text
┌───────┬────────────┐
│ birds │ avg_weight │
│ int64 │   double   │
├───────┼────────────┤
│     4 │       1.14 │
└───────┴────────────┘
```

The table is stored in `birds.db`. Quit, open the file again, and it is still there:

```bash,run
pintaildb birds.db -c "SELECT count(*) AS birds FROM birds;"
```

```text
┌───────┐
│ birds │
│ int64 │
├───────┤
│     4 │
└───────┘
```

## Read a CSV file

Create a small CSV file in the directory where you started the shell:

```bash,run
cat > sightings.csv <<'EOF'
date,place,species,count
2026-03-01,North Lake,Pintail,12
2026-03-01,North Lake,Mallard,40
2026-03-02,River Bend,Teal,7
2026-03-02,North Lake,Pintail,9
2026-03-03,River Bend,Mallard,22
2026-03-03,River Bend,Pintail,3
EOF
```

You do not need to load a file before you query it. Put its name where a table name goes:

```sql
SELECT * FROM 'sightings.csv';
```

```text
┌────────────┬────────────┬─────────┬───────┐
│    date    │   place    │ species │ count │
│    date    │  varchar   │ varchar │ int64 │
├────────────┼────────────┼─────────┼───────┤
│ 2026-03-01 │ North Lake │ Pintail │    12 │
│ 2026-03-01 │ North Lake │ Mallard │    40 │
│ 2026-03-02 │ River Bend │ Teal    │     7 │
│ 2026-03-02 │ North Lake │ Pintail │     9 │
│ 2026-03-03 │ River Bend │ Mallard │    22 │
│ 2026-03-03 │ River Bend │ Pintail │     3 │
└────────────┴────────────┴─────────┴───────┘
```

PintailDB found the header, the delimiter and the column types on its own: `date` became a `DATE` and `count` a
`BIGINT`.

The same file through the `read_csv` function, which you can use anywhere a table can go:

```sql
SELECT species, sum(count) AS total
FROM read_csv('sightings.csv')
GROUP BY species
ORDER BY total DESC;
```

```text
┌─────────┬────────┐
│ species │ total  │
│ varchar │ int128 │
├─────────┼────────┤
│ Mallard │     62 │
│ Pintail │     24 │
│ Teal    │      7 │
└─────────┴────────┘
```

`read_csv` takes options when the guess is not what you want. Here `columns` sets the names and types
yourself:

```sql
SELECT *
FROM read_csv(
    'sightings.csv',
    columns = {
        'date': 'DATE', 'place': 'VARCHAR', 'species': 'VARCHAR',
        'count': 'INTEGER'
    }
)
WHERE place = 'River Bend';
```

```text
┌────────────┬────────────┬─────────┬───────┐
│    date    │   place    │ species │ count │
│    date    │  varchar   │ varchar │ int32 │
├────────────┼────────────┼─────────┼───────┤
│ 2026-03-02 │ River Bend │ Teal    │     7 │
│ 2026-03-03 │ River Bend │ Mallard │    22 │
│ 2026-03-03 │ River Bend │ Pintail │     3 │
└────────────┴────────────┴─────────┴───────┘
```

To keep the data in the database, create a table from the file. Then you can join it with your other tables:

```sql
CREATE TABLE sightings AS SELECT * FROM 'sightings.csv';

SELECT s.species, sum(s.count) AS seen, b.weight
FROM sightings s JOIN birds b ON b.name = s.species
GROUP BY s.species, b.weight
ORDER BY seen DESC;
```

```text
┌─────────┬────────┬────────┐
│ species │  seen  │ weight │
│ varchar │ int128 │ double │
├─────────┼────────┼────────┤
│ Mallard │     62 │    1.1 │
│ Pintail │     24 │    0.9 │
│ Teal    │      7 │   0.35 │
└─────────┴────────┴────────┘
```

## Write Parquet and read it back

`COPY ... TO` writes a table or the result of a query to a file. Parquet is a compressed, columnar format that
most data tools read:

```sql
COPY (SELECT * FROM sightings WHERE species = 'Pintail')
TO 'pintails.parquet' (FORMAT parquet);
```

Query the new file just as you queried the CSV file:

```sql
SELECT * FROM 'pintails.parquet';
```

```text
┌────────────┬────────────┬─────────┬───────┐
│    date    │   place    │ species │ count │
│    date    │  varchar   │ varchar │ int64 │
├────────────┼────────────┼─────────┼───────┤
│ 2026-03-01 │ North Lake │ Pintail │    12 │
│ 2026-03-02 │ North Lake │ Pintail │     9 │
│ 2026-03-03 │ River Bend │ Pintail │     3 │
└────────────┴────────────┴─────────┴───────┘
```

Or with the `read_parquet` function:

```sql
SELECT place, sum(count) AS pintails
FROM read_parquet('pintails.parquet')
GROUP BY place
ORDER BY place;
```

```text
┌────────────┬──────────┐
│   place    │ pintails │
│  varchar   │  int128  │
├────────────┼──────────┤
│ North Lake │       21 │
│ River Bend │        3 │
└────────────┴──────────┘
```

Parquet files keep the column types, so nothing has to be guessed when you read them back.

## Next steps

- [The pintaildb shell](../interfaces/shell.md): dot commands, output modes and options.
- [Python](../interfaces/python.md): the same SQL from Python, with pandas, Polars and pyarrow.
- [Tutorial: analyse a dataset](tutorial.md): a longer walk through joins, window functions and exports on a
  generated dataset.
