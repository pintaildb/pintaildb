# Python functions in SQL (create_function)

`create_function` makes a Python function callable from SQL like a built-in function. Each time the engine evaluates
it, it hands over a chunk of up to 2,048 rows **as Arrow**. A `native` function is called once per row with Python
values; an `arrow` function once per chunk with `pyarrow` arrays. Results come back through Arrow, never one engine
`Value` at a time.

## Step 1: Working out the SQL types

`create_function(name, function, parameters=None, return_type=None, *, type="native", null_handling="default",
exception_handling="default", side_effects=False)` in [lib.rs](../../crates/pintaildb-python/src/lib.rs) checks the
options, then finds the SQL types:

- **Given explicitly:** `create_function("shout", f, ["VARCHAR"], "VARCHAR")`. Entries are SQL type names or Python
  types.
- **Left out:** read from the annotations, with `inspect.signature` and `typing.get_type_hints`:

  ```python
  def my_add(a: int, b: int) -> int: ...
  con.create_function("my_add", my_add)    # (BIGINT, BIGINT) → BIGINT
  ```

`type_text` in [udf.rs](../../crates/pintaildb-python/src/udf.rs) maps Python types to SQL:

| Python | SQL |
|---|---|
| `bool`, `int`, `float`, `str`, `bytes` | BOOLEAN, **BIGINT**, DOUBLE, VARCHAR, BLOB |
| `datetime`, `date`, `time`, `timedelta` | TIMESTAMP, DATE, TIME, INTERVAL |
| `uuid.UUID` | UUID |
| `list[int]` | BIGINT[] |
| a string such as `"DECIMAL(10,2)"` | used as written |

Refused: a parameter without an annotation (*parameter x has no annotation: give the parameters' types*), or a type
with no SQL equivalent (*\<class 'object'\> has no SQL type: give the type as a string, such as "INTEGER"*).

To turn the names into real types, it prepares `SELECT NULL::BIGINT, NULL::BIGINT, NULL::BIGINT`: the engine's own type
parser, so any SQL type works and a typo fails at once.

## Step 2: Registered for the whole database

The function is wrapped in a `ScalarUdfOverload` and passed to `register_scalar_functions`, which puts it in the
**database**:

| Where | Can call it? |
|---|---|
| The connection you called `create_function` on | yes |
| Its cursors (same database) | yes |
| Another `pintaildb.connect()` (a different database) | no: *Scalar Function with name my_add does not exist!* |

**Same name again:**
- **Same argument types:** **replaces** the old one (`my_add(2, 3)` went from 5 to 203).
- **Different argument types:** **added alongside** as an overload; SQL picks the best fit (`my_add(2.5, 1.0)` →
  `1.5`, `my_add(2, 3)` → `203`).
- **The name of a built-in function:** see Gotchas.

## Step 3: How a query calls it

`Udf::bind` returns an `Executor`; for every chunk, `Executor::execute` in
[udf.rs](../../crates/pintaildb-python/src/udf.rs):

1. **Converts the argument columns to one Arrow batch** (`chunk_batch`).
2. **Takes the GIL** (`Python::attach`). Worker threads run without it, so **only one thread runs Python at a time**,
   even when the query runs in parallel.
3. **Calls the function** (below).
4. **Writes the returned Arrow array into the result column** (`arrow_into_vector`).

### type="native" (the default): one call per row

`call_native`:

1. Converts each argument column to Python values, a whole column at a time.
2. For each row: if any argument is NULL, the result is `None` **without calling the function** (unless
   `null_handling="special"`); otherwise calls `function(*row)`.
3. Builds one `pyarrow.array(..., type=<return type>)`. A value that doesn't fit fails here: returning `'abc'` from an
   `-> int` function gives *ArrowInvalid: Could not convert 'abc'…*.

### type="arrow": one call per chunk

`call_arrow` passes each argument as a `pyarrow.Array` and calls the function **once** per chunk. It must return the
same number of values: otherwise *the function returned 1 values for 5 rows*.

```python
import pyarrow.compute as pc
con.create_function("sq_arrow", lambda x: pc.multiply(x, x), ["BIGINT"], "BIGINT", type="arrow")
```

NULLs arrive inside the arrays and the function handles them itself.

### Speed

`sum(f(range))` over 1,000,000 rows:

| Version | Time |
|---|---|
| Plain SQL `range * range` | 0.006 s |
| `type="arrow"` (`pc.multiply`) | 0.019 s |
| `type="native"` (`x * x`), 1,000,000 Python calls | 0.09–0.14 s |

There's **no caching**: `sq(range % 10)` still made 1,000,000 calls. If the function can be written with
`pyarrow.compute` or NumPy, use `type="arrow"`.

## Step 4: NULLs, errors and side_effects

| Option | Effect |
|---|---|
| `null_handling="default"` | A row with a NULL argument gives NULL; the function isn't called. |
| `null_handling="special"` | The function is called with `None` and decides itself. |
| `exception_handling="default"` | A raise fails the query: *Python exception occurred while executing the UDF 'boom': ValueError: no*. |
| `exception_handling="return_null"` | That row gives NULL and the query continues (native only). |

**`side_effects`** tells the optimizer whether the same input gives the same output. With
`SELECT count(DISTINCT rnd(1)) FROM range(1000)` and `rnd` returning a random number:

| | Result |
|---|---|
| `side_effects=False` (default) | 1 distinct value, **1 call**: constant arguments are evaluated once while planning. |
| `side_effects=True` | 1,000 distinct values, **1,000 calls**: marked volatile, called for every row. |

Set `side_effects=True` for anything random, time-based, counting, or writing somewhere.

## Gotchas

- **A function named like a built-in is silently never called.** The engine has a built-in `add`. After
  `con.create_function("add", lambda a, b: a * 100 + b, ...)` with BIGINT arguments, both `add(2, 3)` and
  `add(2::BIGINT, 3::BIGINT)` still return 5, and no error is raised. Pick names that aren't built-in functions.
