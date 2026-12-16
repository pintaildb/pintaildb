# df and arrow

`arrow()` and `df()` read rows like `fetchall()`: they run the query (or continue a result you're partway through)
and take every remaining row. `fetchall()` builds one Python tuple per row. `arrow()` passes the column data straight
to pyarrow without making Python objects per row, and `df()` builds a pyarrow table and calls `to_pandas()` on it.

## Step 1: The result is already stored as Arrow

When a relation's query runs (`run` → `ResultSet::new` in [lib.rs](../../crates/pintaildb-python/src/lib.rs)),
`record_batches` (in [arrow_export.rs](../../crates/pintaildb/src/arrow_export.rs)) converts every chunk of the
engine's result into an Arrow `RecordBatch` of up to 2,048 rows. So every reading method starts from the same queue
of Arrow batches:

- **`fetchone`/`fetchmany`/`fetchall`** turn them into Python tuples, one column at a time.
- **`arrow()` and `df()`** keep them as Arrow.

## Step 2: `arrow()` — joined into large batches, then handed over

`arrow(rows_per_batch=1_000_000)` calls `take_arrow` in [relation.rs](../../crates/pintaildb-python/src/relation.rs):

1. **`take`** gets the stored result, running the query if there isn't one.
2. **`take_remaining`** takes every batch not yet fetched.
3. **`rechunk`** in [arrow_io.rs](../../crates/pintaildb-python/src/arrow_io.rs) joins the 2,048-row batches into
   batches of `rows_per_batch` rows (Arrow readers work faster with a few large batches). This runs without the GIL.
4. **`PyTable::try_new(...).into_pyarrow(py)`** passes the batches to pyarrow through Arrow's C data interface: only
   pointers to the column buffers are handed over, not copies.

With 5 million rows, `rel.arrow()` gives 5 batches of 1,000,000; `rel.arrow(rows_per_batch=2_000_000)` gives
2,000,000 + 2,000,000 + 1,000,000.

| Method | What it gives you |
|---|---|
| `fetch_arrow_table()`, `to_arrow_table()` | Other names for `arrow()` |
| `fetch_record_batch(n)`, `to_arrow_reader(n)` | The same batches as a `pyarrow.RecordBatchReader`. A relation's rows are still all computed up front. |
| `pl()` | Those batches given to `polars.DataFrame` as a stream |
| `__arrow_c_stream__` | Lets `pyarrow.table(rel)` or `polars.DataFrame(rel)` take a relation directly |

## Step 3: `df()` — the same table, then pandas

`df()` (`data_frame` in [arrow_io.rs](../../crates/pintaildb-python/src/arrow_io.rs)) takes the same batches and:

1. **`huge_as_double`** turns HUGEINT and UHUGEINT columns into float64. NumPy has no 128-bit integer, and a
   DECIMAL(38,0) column would become one Python `Decimal` per value. Values above 2^53 are rounded (Phase 469).
2. **`rechunk`** into batches of 1 million rows.
3. **Builds a pyarrow table and calls `to_pandas()`.**

So the dtypes are pyarrow's usual conversions. With one row of values and one row of NULLs:

| SQL type | Arrow type (`arrow()`) | pandas dtype (`df()`) | NULL becomes |
|---|---|---|---|
| INTEGER, no NULLs | `int32` | `int32` | — |
| INTEGER with a NULL | `int32` | **`float64`** | `NaN` |
| VARCHAR | `string` | `str` | `NaN` |
| DATE | `date32` | `object` (Python dates) | `None` |
| TIMESTAMP | `timestamp[us]` | `datetime64[us]` | `NaT` |
| DECIMAL(10,2) | `decimal128(10,2)` | `object` (`Decimal`) | `None` |
| HUGEINT | `decimal128(38,0)` | `float64` (step 1) | — |
| LIST | `list<int32>` | `object` (arrays) | — |
| BOOLEAN with a NULL | `bool` | `object` | `None` |

In `df()`, an integer column containing a NULL turns into floats, because NumPy integers have no missing value.

## Step 4: They share the fetch position

Like `fetchall`, they take only what hasn't been fetched yet:

```python
p = con.sql("SELECT * FROM range(5) t(i)")
p.fetchmany(2)
p.arrow().num_rows    # 3  ← only the rest
p.arrow().num_rows    # 5  ← query ran again
```

## Step 5: Why they're faster than fetchall

5 million rows of `(BIGINT, BIGINT, VARCHAR)`, timed four times each:

| Call | Time per run |
|---|---|
| Counting the rows only | about 0.01 s |
| `arrow()` | 0.40–0.68 s (1.51 s on the first run) |
| `df()` | 0.38–0.50 s |
| `fetchall()` | 1.2–2.5 s |

- **The query is cheap;** almost all the time is building the result and handing it to Python.
- **`fetchall` is about 3× slower:** 5 million tuples and 15 million Python values.
- **`df()` costs about the same as `arrow()`,** because recent pandas keeps strings in Arrow form.

For large results use `arrow()`, `df()` or `pl()`. Add `limit()` first if you want only some rows.
