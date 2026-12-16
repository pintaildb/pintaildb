# Type conversion between Python and SQL

Values cross the Python/SQL boundary twice. On the way in, each query parameter (a Python object given to
`execute` or `con.sql(..., params=...)`) becomes one SQL `Value`, picked by its Python class. On the way out,
`fetchone` / `fetchmany` / `fetchall` turn each result column, which arrives as an Arrow array, into Python
objects, picked by the column's SQL type.

All outputs below are real, from `pintaildb` 0.1.2. The session `TimeZone` was `Asia/Kolkata` (the machine's
zone) unless a step says otherwise.

## Step 1: The parameter container is read

[`Parameters::from_py` in lib.rs](../../crates/pintaildb-python/src/lib.rs) looks at the second argument of
`execute(sql, params)`, `executemany`, and the `params=` keyword of `con.sql`:

| What you pass | What it becomes |
|---|---|
| `None` or nothing | no parameters |
| a `dict` | named parameters for `$name`; keys are folded to lower case |
| a `str` | error: `ProgrammingError: parameters must be a sequence or a dict, not a string` |
| anything else that can be iterated (list, tuple, generator) | positional parameters for `?` and `$1`, `$2`, ... |

```python
>>> con.execute("SELECT $x, $Y", {"x": 1, "y": 2}).fetchone()
(1, 2)
>>> con.execute("SELECT $x", {"x": 1, "X": 2})
InvalidInputException: The parameters x and X differ only in case, and parameter names ignore case
>>> con.execute("SELECT $1, $1 + 1", [10]).fetchone()
(10, 11)
>>> con.execute("SELECT ?, ?", (x for x in [1, 2])).fetchone()
(1, 2)
>>> con.sql("SELECT ?::INTEGER + 1, typeof(?)", params=[41, 1.0]).fetchall()
[(42, 'DOUBLE')]
```

Each item is then converted on its own by `to_value`. The same function also converts the row tuples given to
`con.append(table, rows)`.

## Step 2: Each Python value becomes a SQL value

[`to_value` in params.rs](../../crates/pintaildb-python/src/params.rs) checks the object's class in a fixed
order and returns a `Value` (the engine's single typed constant). The order matters: `bool` is tested before
`int` (since `True` is an `int`), and `datetime` before `date` (since a `datetime` is a `date`). Subclasses
match too, so an `IntEnum` member is a BIGINT and `numpy.float64` (a `float` subclass) is a DOUBLE.

The standard library classes it checks against (`date`, `Decimal`, `UUID`, ...) are looked up once per call by
[`PyTypes::new` in pytypes.rs](../../crates/pintaildb-python/src/pytypes.rs).

The table was made with `con.execute("SELECT ?, typeof(?)", [v, v]).fetchone()`:

| Python value | SQL type | Comes back as | Notes |
|---|---|---|---|
| `None` | `"NULL"` | `None` | the untyped NULL; the engine casts it where it is used |
| `True` | BOOLEAN | `True` | |
| `1` | BIGINT | `1` | every `int` that fits in 64 bits is a BIGINT |
| `2**63 - 1` | BIGINT | `9223372036854775807` | |
| `2**63` | HUGEINT | `9223372036854775808` | 128-bit signed, when it no longer fits in BIGINT |
| `-2**63 - 1` | HUGEINT | `-9223372036854775809` | |
| `2**127` | UHUGEINT | `170141183460469231731687303715884105728` | 128-bit unsigned, past HUGEINT's maximum |
| `2**128 - 1` | UHUGEINT | `340282366920938463463374607431768211455` | |
| `2**128` | error | | `OutOfRangeException: 340282366920938463463374607431768211456 does not fit in a UHUGEINT or HUGEINT` |
| `1.5`, `float('nan')`, `float('inf')` | DOUBLE | `1.5`, `nan`, `inf` | |
| `'héllo'` | VARCHAR | `'héllo'` | |
| `b'\x00ab'`, `bytearray(b'xy')` | BLOB | `b'\x00ab'`, `b'xy'` | a `bytearray` comes back as `bytes` |
| `Decimal('1.23')` | DECIMAL(3,2) | `Decimal('1.23')` | width and scale from the digits; see below |
| `Decimal('-0.005')` | DECIMAL(3,3) | `Decimal('-0.005')` | |
| `Decimal('1E+3')` | DECIMAL(4,0) | `Decimal('1000')` | |
| `Decimal('NaN')` | DOUBLE | `nan` | not finite: DOUBLE |
| `Decimal('1' * 40)` | DOUBLE | `1.1111111111111112e+39` | more than 38 digits: DOUBLE, and precision is lost |
| `datetime(2024,5,6,7,8,9,123456)` | TIMESTAMP | same | no `tzinfo`: wall-clock time, no zone |
| `datetime(..., tzinfo=timezone.utc)` | TIMESTAMP WITH TIME ZONE | `datetime(2024,5,6,12,38,9, tzinfo=ZoneInfo('Asia/Kolkata'))` | stored as the instant in UTC; comes back in the session zone (Step 6) |
| `date(2024,5,6)` | DATE | same | |
| `time(13,14,15,16)` | TIME | same | |
| `time(13,14,15, tzinfo=timezone.utc)` | TIME | `time(13,14,15)` | the `tzinfo` is dropped (see Gotchas) |
| `timedelta(days=3, hours=4, microseconds=5)` | INTERVAL | same | months are always 0; days and microseconds kept |
| `timedelta(days=-1, seconds=1)` | INTERVAL | same | |
| `UUID('12345678-...')` | UUID | same | through its text, cast to UUID |
| `[1, 2, 3]` | BIGINT[] | `[1, 2, 3]` | LIST typed by its first non-NULL item; see below |
| `[]` | `"NULL"[]` | `[]` | |
| `[[1], [2, 3]]` | BIGINT[][] | same | |
| `(1, 2)` | BIGINT[] | `[1, 2]` | a tuple is a LIST too, not a row; comes back as a `list` |
| `{'a': 1, 'b': 'x'}` | STRUCT(a BIGINT, b VARCHAR) | same | a `dict` is a STRUCT, never a MAP |
| `{1: 2}` | STRUCT("1" BIGINT) | `{'1': 2}` | keys become field names through `str()` |
| `[{'a': 1}, {'a': 2}]` | STRUCT(a BIGINT)[] | same | |

Anything else is refused with `NotSupportedError`:

```python
>>> con.execute("SELECT ?", [np.int64(5)])
NotSupportedError: parameters of type int64 are not supported
```

The same error comes for `np.int32`, `np.float32`, `np.bool_`, `np.datetime64`, `np.ndarray`, `pathlib.Path`,
`fractions.Fraction`, `set`, `frozenset` and `memoryview`. Of the numpy scalars only `np.float64` works,
because it is a `float`. Convert with `.item()` first.

### How a Decimal picks its width and scale

[`decimal` in params.rs](../../crates/pintaildb-python/src/params.rs) reads `Decimal.as_tuple()`. The scale is
the number of digits after the point (`-exponent`, at least 0). The width is the number of significant digits,
at least the scale and at least 1. A positive exponent adds zeros to the digits (`1E+3` is `1000`). When the
value is not finite, has more than 38 digits, or overflows 128 bits, it becomes a DOUBLE instead.

### How a list picks its element type

[`list` in params.rs](../../crates/pintaildb-python/src/params.rs) takes the type of the first item that is not
`None` and casts every other item to it. An empty list, or a list of only `None`, has element type `"NULL"`.

```python
>>> con.execute("SELECT ?, typeof(?)", [[None, 'x']] * 2).fetchone()
([None, 'x'], 'VARCHAR[]')
>>> con.execute("SELECT ?, typeof(?)", [[2.5, 1]] * 2).fetchone()
([2.5, 1.0], 'DOUBLE[]')
>>> con.execute("SELECT ?, typeof(?)", [['1', 2]] * 2).fetchone()
(['1', '2'], 'VARCHAR[]')
```

Because the first item decides, some lists lose data or fail. See Gotchas.

### Where the type is fixed later

A parameter's type is only its starting point: the engine casts it where the query needs another type.

```python
>>> con.execute("CREATE TABLE ti(i INTEGER, d DECIMAL(5,2), ts TIMESTAMP)")
>>> con.execute("INSERT INTO ti VALUES (?, ?, ?)", [1, 1.005, '2024-01-01'])
>>> con.execute("SELECT * FROM ti").fetchall()
[(1, Decimal('1.00'), datetime.datetime(2024, 1, 1, 0, 0))]
>>> con.execute("INSERT INTO ti VALUES (?, NULL, NULL)", [2**40])
ConversionException: Conversion Error: Type INT64 with value 1099511627776 can't be cast because the value
is out of range for the destination type INT32
>>> con.execute("SELECT ?::MAP(VARCHAR, INTEGER)", [{"a": 1}]).fetchone()
({'a': 1},)
```

The last one is the way to pass a MAP: send a `dict` (a STRUCT) and cast it in SQL.

## Step 3: The statement runs and its result becomes Arrow batches

The engine binds the values and runs the statement. Its result is turned into Arrow record batches
(`pintaildb::record_batches`) and kept in a `ResultSet` in [lib.rs](../../crates/pintaildb-python/src/lib.rs),
together with the column names, the SQL types, and the session's `TimeZone` at that moment (read by
[`time_zone` in lib.rs](../../crates/pintaildb-python/src/lib.rs)).

The SQL types are kept next to the Arrow arrays because several SQL types share an Arrow type: HUGEINT,
UHUGEINT and DECIMAL(38,0) are all `decimal128`; VARCHAR, UUID, JSON and VARIANT all travel as text. The SQL
type is what decides the Python class.

## Step 4: Rows are fetched a column at a time

`ResultSet::fetch` in [lib.rs](../../crates/pintaildb-python/src/lib.rs) slices the rows asked for out of the
current batch, converts each column with [`column` in convert.rs](../../crates/pintaildb-python/src/convert.rs),
and then zips the columns into one tuple per row.

`column` has fast loops for the common types: BOOLEAN, all signed and unsigned integers up to 64 bits, FLOAT,
DOUBLE and VARCHAR (when it arrives as plain Arrow `Utf8`). These read the typed Arrow array directly. Every
other type goes row by row through [`value` in convert.rs](../../crates/pintaildb-python/src/convert.rs), which
also handles nested types by calling `column` on a list's items and `value` on a struct's fields.

A NULL in any column is `None`.

## Step 5: Each SQL type becomes a Python object

The table was made with `con.execute(f"SELECT {e}, typeof({e})").fetchone()`:

| SQL type | Example | Python result | Notes |
|---|---|---|---|
| TINYINT, SMALLINT, INTEGER, BIGINT | `42::TINYINT` | `42` | `int` |
| UTINYINT ... UBIGINT | `18446744073709551615::UBIGINT` | `18446744073709551615` | `int` |
| HUGEINT | `-170141183460469231731687303715884105728` | same `int` | read from the `decimal128` |
| UHUGEINT | `340282366920938463463374607431768211455::UHUGEINT` | same `int` | the 128 bits read as unsigned |
| FLOAT | `0.1::FLOAT` | `0.10000000149011612` | widened to a Python `float` (64-bit) |
| DOUBLE | `'nan'`, `'inf'`, `-0.0` | `nan`, `inf`, `-0.0` | NaN, infinities and negative zero kept |
| DECIMAL(p,s) | `-0.005::DECIMAL(4,3)` | `Decimal('-0.005')` | built from text, so the scale is exact |
| DECIMAL(38,0) | `12345678901234567890123456789012345678` | `Decimal('12345678901234567890123456789012345678')` | |
| BIGNUM / VARINT | `123456789012345678901234567890123456789012345::BIGNUM` | same `int` | through its text |
| VARCHAR | `'abc'` | `'abc'` | `str` |
| JSON | `'{"a": [1, 2]}'::JSON` | `'{"a": [1, 2]}'` | a `str`, not parsed |
| BLOB | `'\x00\xFFab'::BLOB` | `b'\x00\xffab'` | `bytes` |
| BIT | `'101'::BIT` | `b'\x05\xfd'` | raw stored bytes, see Gotchas |
| DATE | `DATE '2024-02-29'` | `date(2024, 2, 29)` | |
| DATE `infinity` / `-infinity` | | `date(9999, 12, 31)` / `date(1, 1, 1)` | outside years 1-9999: `date.max` / `date.min` |
| TIME | `TIME '13:14:15.123456'` | `time(13, 14, 15, 123456)` | |
| TIME `24:00:00` | | `time(23, 59, 59, 999999)` | clamped; `datetime.time` has no 24:00 |
| TIME_NS | `'13:14:15.123456789'::TIME_NS` | `time(13, 14, 15, 123456)` | nanoseconds cut to microseconds |
| TIME WITH TIME ZONE | `TIMETZ '13:14:15+05:30'` | `time(13, 14, 15)` | offset dropped, see Gotchas |
| TIMESTAMP | `TIMESTAMP '2024-05-06 07:08:09.123456'` | `datetime(2024, 5, 6, 7, 8, 9, 123456)` | naive |
| TIMESTAMP_S, TIMESTAMP_MS | | naive `datetime` | scaled to microseconds |
| TIMESTAMP_NS | `'2024-05-06 07:08:09.123456789'` | `datetime(2024, 5, 6, 7, 8, 9, 123456)` | nanoseconds cut |
| TIMESTAMP `infinity`, `10000-01-01` | | `datetime(9999, 12, 31, 23, 59, 59, 999999)` | `datetime.max`; `-infinity` gives `datetime.min` |
| TIMESTAMP WITH TIME ZONE | `TIMESTAMPTZ '2024-05-06 07:08:09+00'` | `datetime(2024, 5, 6, 12, 38, 9, tzinfo=ZoneInfo('Asia/Kolkata'))` | aware, in the session zone (Step 6) |
| TIMESTAMPTZ `-infinity` | | `datetime(1, 1, 1, 0, 0, tzinfo=timezone.utc)` | out-of-range bounds are in UTC |
| INTERVAL | `INTERVAL '1 year 2 days 3 hours'` | `timedelta(days=362, seconds=10800)` | a month counts as 30 days |
| INTERVAL | `INTERVAL '1.5 microseconds'` | `timedelta(microseconds=1)` | below a microsecond is cut |
| UUID | `'12345678-...'::UUID` | `UUID('12345678-...')` | `uuid.UUID` |
| LIST | `[1, 2, NULL]` | `[1, 2, None]` | `list` |
| ARRAY (fixed size) | `[1,2,3]::INTEGER[3]` | `[1, 2, 3]` | `list` |
| STRUCT | `{'a': 1, 'b': 'x'}` | `{'a': 1, 'b': 'x'}` | `dict`, keys in field order |
| unnamed STRUCT (TUPLE) | `row(1, 'a')` | `'(1, a)'` | a `str`, see Gotchas |
| MAP | `MAP {'k1': 1, 'k2': 2}` | `{'k1': 1, 'k2': 2}` | `dict` |
| MAP with list keys | `MAP {[1]: 1}` | error | `TypeError: unhashable type: 'list'` |
| UNION | `union_value(str := 'x')::UNION(num INTEGER, str VARCHAR)` | `'x'` | the member's value; which member it was is not given |
| ENUM | `'b'::ENUM('a','b','c')` | `'b'` | the label, a `str` |
| VARIANT | `{'a': 1}::VARIANT` | `"{'a': 1}"` | its display text, a `str` |
| `"NULL"` (untyped) | `NULL` | `None` | |

Any type `value` does not name falls through to `text`, which gives the value's Arrow display text as a `str`.
That is where JSON, VARIANT and unnamed STRUCTs end up.

## Step 6: TIMESTAMP WITH TIME ZONE takes the session TimeZone

A TIMESTAMP WITH TIME ZONE is stored as a UTC instant. On fetch, `ResultSet::fetch` calls
[`PyTypes::in_zone` in pytypes.rs](../../crates/pintaildb-python/src/pytypes.rs) with the `TimeZone` saved in
Step 3. It builds a `zoneinfo.ZoneInfo` for that name, and
[`timestamp` in convert.rs](../../crates/pintaildb-python/src/convert.rs) makes a UTC `datetime` and moves it to
that zone with `astimezone`. This is what the C++ baseline does.

```python
>>> con.execute("SET TimeZone = 'UTC'")
>>> con.execute("SELECT TIMESTAMPTZ '2024-05-06 07:08:09+02'").fetchall()
[(datetime.datetime(2024, 5, 6, 5, 8, 9, tzinfo=zoneinfo.ZoneInfo(key='UTC')),)]
>>> con.execute("SET TimeZone = 'America/New_York'")
>>> con.execute("SELECT TIMESTAMPTZ '2024-05-06 07:08:09+02'").fetchall()
[(datetime.datetime(2024, 5, 6, 1, 8, 9, tzinfo=zoneinfo.ZoneInfo(key='America/New_York')),)]
>>> con.execute("SELECT ?::TIMESTAMPTZ", [datetime(2024, 5, 6, 7, 8, 9)]).fetchall()
[(datetime.datetime(2024, 5, 6, 7, 8, 9, tzinfo=zoneinfo.ZoneInfo(key='America/New_York')),)]
```

The last line shows a naive `datetime` cast to TIMESTAMPTZ in SQL: the engine reads its wall time in the
session zone.

Details:

- If the name is not in Python's `zoneinfo` database, the fetch raises `InvalidInputException` asking to
  install `tzdata` or pick another zone. Names the engine itself does not know fail earlier, at `SET`
  (`SET TimeZone = '+05:00'` gives `Unknown TimeZone '+05:00'!`).
- A value whose local time would fall past year 9999 stays in UTC: `TIMESTAMPTZ '9999-12-31 23:00:00+00'`
  under `Asia/Kolkata` comes back as `datetime(9999, 12, 31, 23, 0, tzinfo=datetime.timezone.utc)`.
- For a `Relation` from `con.sql`, the zone is read each time its rows are fetched, since the relation runs
  again. The same relation gave `12:38:09 Asia/Kolkata` and then, after `SET TimeZone='UTC'`, `07:08:09 UTC`.
- Python scalar functions (`create_function`) get TIMESTAMPTZ arguments through the same `column`, but with
  plain `PyTypes::new`, so in UTC: `show_ts(TIMESTAMPTZ '2024-05-06 07:08:09+00')` saw
  `datetime(2024, 5, 6, 7, 8, 9, tzinfo=datetime.timezone.utc)` while the session zone was `Asia/Kolkata`.

## How df() and arrow() differ

`df()`, `arrow()` and the other Arrow exports do not go through Step 4 or 5. They hand the Arrow batches of
Step 3 over as they are (pandas converts them its own way), so types follow Arrow, not this file: HUGEINT
arrives as `decimal128(38, 0)` (a `float64` column in pandas), INTERVAL keeps its months, and TIMESTAMPTZ is
`timestamp[us, tz=UTC]` rather than the session zone. See [09-df-and-arrow.md](09-df-and-arrow.md).

## Gotchas

**A list parameter is typed by its first item, and later items are cast without warning, even when that loses
data.**

```python
>>> con.execute("SELECT ?, typeof(?)", [[1, None, 2.5]] * 2).fetchone()
([1, None, 2], 'BIGINT[]')
>>> con.execute("SELECT ?, typeof(?)", [[True, 2]] * 2).fetchone()
([True, True], 'BOOLEAN[]')
```

`2.5` becomes `2` (DOUBLE to BIGINT rounds half to even, as `SELECT 2.5::DOUBLE::BIGINT` gives `2`), and `2`
becomes `True`. Put the widest item first, or cast in SQL.

**Mixed lists that a cast cannot fix raise, even though each item alone would be fine.**

```python
>>> con.execute("SELECT ?", [(1, 'a')])
ConversionException: Conversion Error: Could not convert string 'a' to INT64
>>> con.execute("SELECT ?", [[1, 2**70]])
ConversionException: Conversion Error: Type INT128 with value 1180591620717411303424 can't be cast because
the value is out of range for the destination type INT64
>>> con.execute("SELECT ?", [[Decimal('1.5'), Decimal('10.25')]])
ConversionException: Conversion Error: Casting value "10.25" to type DECIMAL(2,1) failed: value is out of range!
>>> con.execute("SELECT ?", [[{'a': 1}, {'b': 2}]])
BinderException: Binder Error: STRUCT to STRUCT cast must have at least one matching member, inputs are
(STRUCT(b BIGINT)) and (STRUCT(a BIGINT))
```

The Decimal case is the surprising one: each Decimal gets its own exact width, so a list of Decimals with
different numbers of digits fails unless the widest comes first.

**A `datetime.time` with `tzinfo` loses it.** `time(13, 14, 15, tzinfo=timezone.utc)` becomes a plain TIME
`time(13, 14, 15)`; it is not a TIME WITH TIME ZONE.

**TIME WITH TIME ZONE comes back without its offset.**

```python
>>> con.execute("SELECT TIMETZ '23:00:00-05:00', TIMETZ '23:00:00+00'").fetchall()
[(datetime.time(23, 0), datetime.time(23, 0))]
```

Two different instants give equal Python values. `value` treats TimeTz like TIME and never sets `tzinfo`.

**BIT comes back as its stored bytes, not as bits.**

```python
>>> con.execute("SELECT '101'::BIT, '10110011101'::BIT").fetchone()
(b'\x05\xfd', b'\x05\xfd\x9d')
```

The first byte is the count of padding bits and the padding bits are set to 1, so the bytes are hard to read
back. `value` handles BIT together with BLOB.

**An unnamed STRUCT (`row(...)`, typeof `TUPLE(...)`) comes back as a string.**

```python
>>> con.execute("SELECT row(1, 'a'), typeof(row(1, 'a'))").fetchone()
('(1, a)', 'TUPLE(INTEGER, VARCHAR)')
>>> con.execute("SELECT [row(1, 2)]").fetchone()
(['(1, 2)'],)
```

A named STRUCT gives a `dict`; this one falls through to the text fallback, so the field types are lost.

**VARIANT comes back as display text.** `SELECT 1::VARIANT` gives `'1'` (a `str`), and
`{'a': 1}::VARIANT` gives `"{'a': 1}"`.

**Values outside Python's ranges are clamped, not raised.** `infinity`, `-infinity` and dates outside years
1-9999 become `date.max` / `date.min` / `datetime.max` / `datetime.min`; `TIME '24:00:00'` becomes
`23:59:59.999999`. A round trip of `datetime.max` therefore cannot be told apart from `infinity`.

**One TIMESTAMPTZ column can mix zones.** In-range values are in the session zone, but `-infinity`, `infinity`
and values near year 9999 come back with `datetime.timezone.utc`.

**INTERVAL to `timedelta` counts a month as 30 days.** `INTERVAL 1 MONTH` gives `timedelta(days=30)` and
`INTERVAL '1 year 2 days 3 hours'` gives `timedelta(days=362, seconds=10800)`. Sending that `timedelta` back
gives an INTERVAL of 362 days, not 1 year 2 days.

**A MAP whose keys are lists or other unhashable values cannot be fetched.**
`SELECT MAP {[1]: 1}` raises `TypeError: unhashable type: 'list'`, since the MAP becomes a `dict`.

**Nanoseconds are cut.** TIMESTAMP_NS, TIME_NS and sub-microsecond INTERVAL parts lose everything below a
microsecond, since `datetime` and `timedelta` stop there.

**Most numpy scalars are refused as parameters** (`np.int64`, `np.int32`, `np.float32`, `np.bool_`), with
`NotSupportedError`; only `np.float64` works.
