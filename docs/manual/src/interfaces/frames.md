# Frames

A frame is a query written as a chain of method calls over expressions, the way you write one in Polars or Spark,
instead of as SQL text. You get it from Python and from Rust.

```python
import pintaildb
from pintaildb import col

con = pintaildb.connect()
revenue = (
    con.scan_parquet("orders.parquet")
    .filter(col("status") == "shipped")
    .with_columns(total=col("price") * col("qty"))
    .group_by("region")
    .agg(revenue=col("total").sum(), orders=col("id").count())
    .sort("revenue", descending=True)
)
revenue.to_polars()
```

Building a frame reads no data. The query runs when you ask for its rows. Then the frame becomes the same SQL you
would have written, and the optimizer plans it as it plans that SQL: filters are pushed into the scan, only the
columns used are read, and so on. `sql()` shows that SQL and `explain()` the plan.

## Starting a frame

| Python | Rust | Reads |
|---|---|---|
| `con.frame("orders")` | `Frame::table("orders")` | a table or view (`"schema.name"` in Python, `Frame::table_in` in Rust) |
| `con.frame(df)` | | a pandas or Polars DataFrame, a pyarrow Table, anything Arrow can read |
| `con.frame(con.sql("..."))` | `Frame::sql("...")?` | a query |
| `con.scan_parquet(path, **options)` | `Frame::scan_parquet(path)` | Parquet files; `scan_csv` and `scan_json` too, with `read_csv` / `read_json` options |
| | `Frame::values(rows, names)` | constant rows |

`pintaildb.frame(...)`, `pintaildb.scan_parquet(...)` and the others run on the default connection.

## Steps

| Step | Does |
|---|---|
| `filter(pred, ...)` | keeps the rows where every predicate holds |
| `select(expr, ..., name=expr)` | these columns or expressions, in this order |
| `with_columns(expr, ..., name=expr)` | adds columns; one with the name of an existing column replaces it in place |
| `drop(name, ...)` | every column but these |
| `rename({old: new})` | renames, keeping the column's place |
| `group_by(key, ..., maintain_order=False).agg(expr, ..., name=expr)` | one row per group: the keys, then the aggregates; with `maintain_order=True` the groups come in the order their first rows do |
| `sort(key, ..., descending=..., nulls_last=...)` | orders the rows; `descending` is one flag or one per key |
| `limit(n)`, `head(n)`, `slice(offset, length)` | some of the rows |
| `unique(subset=None)` | distinct rows, or one row per distinct value of `subset` |
| `join(other, on=..., how=...)` | `how` is `inner`, `left`, `right`, `full`, `semi`, `anti` or `cross`; `left_on` / `right_on` for keys of different names, or expressions (`left_on=col("name").str.to_lowercase()`) |
| `union(other)`, `intersect(other)`, `except_(other)` | the distinct rows in either, in both, or in this one only (`UNION`, `INTERSECT`, `EXCEPT`; Rust: `except`) |
| `concat([frames], how=...)` | rows one after the other: `vertical` matches columns by position, `diagonal` by name |
| `join_asof(other, on=..., by=..., strategy=...)` | each row with the row of `other` whose key is nearest at or before it (`backward`) or at or after it (`forward`), among rows of the same `by` values |
| `pivot(on, index=..., values=..., aggregate_function=...)` | one row per `index`, one column per distinct value of `on` |
| `unpivot(on=None, index=..., variable_name=..., value_name=...)` | wide to long: a row per row and column of `on` (every column but `index` when not given) |
| `explode(column, ...)` | a row per element of these list columns; lists of one row read side by side must have the same length |
| `fill_null(value, subset=None)` | nulls replaced by `value`, in `subset` or in every column whose type the value fits |
| `drop_nulls(subset=None)` | the rows with no null in `subset`, or in any column |
| `with_row_index(name="index", offset=0)` | a first column numbering the rows |
| `tail(n)` | the last rows |
| `sample(n)`, `sample(fraction=...)`, `seed=` | a random sample of the rows |
| `cache()` | runs the query once into a temporary table; frames built on the result read that table |

A join keeps the left side's columns, then the right side's without its keys (`full` keeps them, and so does a key that is an expression). A right column
whose name the left has gets the suffix `_right` (`suffix=` changes it).

`pivot` reads the distinct values of `on` when the frame becomes SQL, as Polars' pivot does: its columns are those
values (`{value}_{column}` with more than one `values` column), and the query is `agg(v) FILTER (WHERE on = value)`
for each.

## Expressions

| Expression | SQL |
|---|---|
| `col("price")` | the column `price` |
| `lit(3)`, `lit("x")` | a constant |
| `+ - * / // %`, `-e` | arithmetic |
| `== != < <= > >=` | comparisons |
| `&`, `\|`, `~` | AND, OR, NOT |
| `e.is_null()`, `e.is_not_null()`, `e.is_in([...])`, `e.is_between(a, b)`, `e.fill_null(v)` | tests and `coalesce` |
| `e.cast("DECIMAL(10, 2)")` | `CAST` |
| `when(c).then(v).when(c2).then(v2).otherwise(v3)` | `CASE WHEN` |
| `e.sum()`, `mean`, `median`, `min`, `max`, `count`, `n_unique`, `first`, `last`, `std`, `var`, `implode` | aggregates |
| `len()` | `count(*)` |
| `all()`, `exclude("a", ...)` | `*`, `* EXCLUDE (...)` |
| `call("levenshtein", col("a"), col("b"))` | any function by name, including extension functions and your own |
| `sql_expr("price * qty")` | an expression written as SQL |
| `e.over("region")`, `e.over("region", order_by="day")` | the aggregate or window function per partition, every row kept (`OVER (PARTITION BY ... ORDER BY ...)`) |
| `e.rank("min" \| "dense" \| "ordinal", descending=...)`, `row_number()` | ranks (`rank()`, `dense_rank()`, `row_number()`) |
| `e.shift(n)`, `e.diff(n)` | the value `n` rows before (`lag`; `lead` when `n` is negative), and the change from it |
| `e.cum_sum()`, `cum_count`, `cum_min`, `cum_max` | running totals (`... OVER (ROWS UNBOUNDED PRECEDING)`) |
| `e.forward_fill()`, `e.backward_fill()` | the last (next) value that isn't null (`last_value(... IGNORE NULLS)`) |
| `e.str.to_uppercase()`, `len_chars`, `contains`, `replace_all`, `slice`, `split`, `strip_chars`, `to_date`, ... | string functions |
| `e.dt.year()`, `month`, `day`, `weekday`, `hour`, `truncate("month")`, `strftime(...)`, `date`, ... | date and time functions |
| `e.list.len()`, `get(i)`, `first`, `last`, `contains(x)`, `sum`, `sort`, `unique`, `join(sep)`, ... | list functions |

The window functions (`shift`, the cumulative ones, the fills) follow the row order of `over(order_by=...)`: give
one, as rows have no order of their own. In Rust, `over_ordered(partition_by, order_by)` takes it, and the
namespaces are methods: `col("s").str().to_uppercase()`.

### Selectors

A selector picks columns by name or type when the frame runs, as `polars.selectors` does. It stands where
columns are listed: in `select`, `with_columns` and `agg`.

```python
import pintaildb.selectors as cs

frame.select(cs.numeric())                         # the numeric columns
frame.group_by("region").agg(cs.numeric().sum())   # each summed, named after its column
frame.with_columns(cs.string().str.to_uppercase())
frame.select(cs.all() - cs.by_name("id"))
```

The selectors are `all`, `by_name`, `matches` (a regular expression), `starts_with`, `ends_with`, `contains`,
`numeric`, `integer`, `float`, `string`, `temporal` and `boolean`. `|`, `&`, `-` and `~` combine them; with an
expression or a value, those operators and the others act on each picked column. In Rust they are in
`pintaildb::frame::selectors`, and `numeric().expr().sum()` gives the expression.

In Python a plain value next to an expression is a constant: `col("a") == "x"` compares with the text `x`, and
`2 * col("a")` works. Where a column goes (`select`, `sort`, `group_by`), a string is a column name.

Combine conditions with `&`, `|` and `~`, not `and`, `or` and `not`. Python can't overload those, so
`col("a") == 1 and col("b") == 2` raises a `TypeError` instead of silently using one side.

`col`, `lit`, `when` and `concat` are in the `pintaildb` package itself. All of them, `len`, `all`, `exclude`,
`call` and `sql_expr` included, are in `pintaildb.frames`.

### Column names

An expression is named after the column it starts from, as in Polars: `col("price").sum()` is `price`,
`col("a") + col("b")` is `a`, a constant is `literal` and `len()` is `len`. `alias("name")`, or `name=expr` in
`select`, `with_columns` and `agg`, gives another name.

## Results

| Python | Gives |
|---|---|
| `collect()`, `to_arrow()` | a pyarrow Table |
| `to_pandas()`, `to_polars()` | a pandas or Polars DataFrame |
| `fetchall()` | a list of tuples |
| `show()` | prints the first rows |
| `write_parquet(path, ...)`, `write_csv(path, ...)` | writes a file, with the options of `Relation.write_parquet` / `write_csv` |
| `relation()` | a [Relation](python.md#relations) of the frame's query, for everything else a relation does |
| `columns`, `schema` | the names and types of the columns, found without running the query |
| `sql()`, `explain()` | the SQL and the plan |

A frame also hands its rows to anything that reads the Arrow stream interface: `pl.DataFrame(frame)` and
`pa.table(frame)` work.

In Rust, `write_parquet`, `write_csv` and `create_table` write the rows out too.

In Rust the frame holds no connection: pass one to `collect(&mut conn)`, `to_arrow`, `stream_arrow`, `schema`,
`explain` and `to_sql`.

```rust
use pintaildb::frame::{col, lit, Frame};

let db = pintaildb::Database::open_in_memory()?;
let mut conn = db.connect()?;
let result = Frame::table("orders")
    .filter(col("region").eq(lit(1)))
    .group_by(["name"])
    .agg([col("price").sum().alias("revenue")])
    .sort([col("revenue").desc()])
    .collect(&mut conn)?;
```

Rust comparisons are methods (`eq`, `neq`, `lt`, `lt_eq`, `gt`, `gt_eq`), because Rust's `==` must give a `bool`.
Arithmetic and `!`, `&`, `|` are operators.

## Errors

An error a step causes names that step, numbered in the order the steps were written:

```text
Binder Error: in `select` (step 3): Referenced column "pricee" not found in FROM clause!
Candidate bindings: "price", "id"
```

The frame finds the step by binding its steps from the source on, which it does only after an error. The steps of
a joined or concatenated frame come before the join. An error found only while reading rows (a value that won't
cast, say) belongs to no one step and is reported as the engine gives it. In Rust, `Frame::diagnose(&mut conn)`
gives the first step that doesn't bind, if any.

