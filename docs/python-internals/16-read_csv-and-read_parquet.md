# read_csv and read_parquet

They don't read the file into Python. Each builds a SQL query calling the engine's own table function
(`read_csv(...)` or `read_parquet(...)`) and returns a relation over it. The engine reads the file itself, and for
Parquet it can skip most of it.

## Step 1: Your arguments become SQL

Both call `read_file` in [lib.rs](../../crates/pintaildb-python/src/lib.rs), as does `read_json`. It turns each Python
argument into a SQL value with `sql_literal` and writes the call:

```python
con.read_csv([path_a, Path(path_b)], delim="|", header=True,
             columns={"id": "INTEGER", "city": "VARCHAR", "amount": "DOUBLE"})
```
```sql
SELECT * FROM read_csv(['/…/a.csv', '/…/b.csv'], delim := '|', header := true,
                       columns := {'id': 'INTEGER', 'city': 'VARCHAR', 'amount': 'DOUBLE'})
```

| Python | SQL |
|---|---|
| `str`, `pathlib.Path` | `'text'`, with `'` doubled |
| `int`, `float`, `bool`, `None` | `5`, `2.5`, `true`, `NULL` |
| `list`, `tuple` | `[ … ]` |
| `dict` | `{'key': value, …}` (a struct) |

Each keyword argument becomes `name := value`, so **any option of the SQL function works** with the same name
(`header`, `delim`, `columns`, `skip`, `hive_partitioning`, `union_by_name`, …). Python doesn't check them.

A path can be one file, a list, or a glob (`".../*.csv"`).

## Step 2: Checking means looking at the file

The relation is bound like every other, and binding a table function needs its columns, so the engine looks at the
file right away:

- **CSV:** samples the file to detect delimiter, header and column types. Passing `columns=` (or `types=`) fixes them.
- **Parquet:** reads the schema in the file's footer.

So these errors appear at the `read_csv(...)` line:

```
con.read_csv(".../missing.csv")      → IOException: No files found that match the pattern "…"
con.read_csv(path, nonsense=1)       → BinderException: Invalid named parameter "nonsense" for function read_csv
```

## Step 3: The file is read again on every run

The relation stores only its SQL. Every `fetchall`, `df`, `arrow`, `show` or `len` reads the file again, as it is then
(an appended line shows up on the next read). To read a file many times, load it once:
`con.read_csv(path).create("t")`, or keep `rel.arrow()`.

## Step 4: What the optimizer does

**Parquet:** `con.read_parquet("big.parquet").filter("id > 950000").project("k")`, on 1,000,000 rows in row groups of
100,000:

```
Read Parquet
  Projections: k
  Filters: id > 950000
```

- **Only the needed columns are read** (`k`, plus `id` for the filter); Parquet stores each column separately.
- **The filter goes into the scan.** Parquet keeps each column's min and max per row group; a group whose largest
  `id` is 950,000 or less is skipped without being read (9 of 10 here).
- 49,999 rows in 13 ms.

**CSV:** `con.read_csv("a.csv").filter("amount > 10").project("city")`:

```
Projection   city
  └ Filter   amount > 10
      └ Read Csv   Projections: city, amount
```

- **Only the needed columns are converted,** but every line is still read and split.
- **The filter stays above the scan,** as a separate step: a CSV has no statistics to skip by.

## In short

| | `read_csv` | `read_parquet` |
|---|---|---|
| SQL it builds | `SELECT * FROM read_csv(...)` | `SELECT * FROM read_parquet(...)` |
| When the relation is made | Samples the file (delimiter, header, types) | Reads the footer schema |
| Columns you don't use | Not converted, but every line is read | Never read from disk |
| Filters | After reading, as a separate step | In the scan; row groups that can't match are skipped |
| Each run | Reads the file again | Reads the file again |

For data you query more than once, convert to Parquet once: `con.read_csv(path).to_parquet("x.parquet")`.
