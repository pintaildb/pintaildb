# Data types

Every value in PintailDB has a type: the type of a column, of a literal, of the result of an expression. This
page lists the types and their other names, and shows how to find out the type of a value. The pages below
it describe each group of types in detail.

## The types

Type names are not case sensitive. Most types have other names (aliases), accepted wherever a type is
expected: `INT4`, `INTEGER` and `INT` are the same type. Where a type name is used, a value shows the main
name.

### Numbers

See [Numbers](numeric.md).

| Type | Aliases | Holds |
|---|---|---|
| `TINYINT` | `INT1` | integer, 1 byte, -128 to 127 |
| `SMALLINT` | `INT2`, `INT16`, `SHORT` | integer, 2 bytes, -32,768 to 32,767 |
| `INTEGER` | `INT`, `INT4`, `INT32`, `SIGNED`, `INTEGRAL` | integer, 4 bytes, about ±2.1 billion |
| `BIGINT` | `INT8`, `INT64`, `LONG`, `OID` | integer, 8 bytes, about ±9.2 × 10<sup>18</sup> |
| `HUGEINT` | `INT128` | integer, 16 bytes, about ±1.7 × 10<sup>38</sup> |
| `UTINYINT` | `UINT8` | unsigned integer, 1 byte, 0 to 255 |
| `USMALLINT` | `UINT16` | unsigned integer, 2 bytes, 0 to 65,535 |
| `UINTEGER` | `UINT32` | unsigned integer, 4 bytes, 0 to about 4.3 billion |
| `UBIGINT` | `UINT64` | unsigned integer, 8 bytes, 0 to about 1.8 × 10<sup>19</sup> |
| `UHUGEINT` | `UINT128` | unsigned integer, 16 bytes, 0 to about 3.4 × 10<sup>38</sup> |
| `BIGNUM` | `VARINT` | integer of any size |
| `DECIMAL(p, s)` | `NUMERIC`, `DEC` | exact decimal number, up to 38 digits |
| `FLOAT` | `FLOAT4`, `REAL` | floating-point number, 4 bytes |
| `DOUBLE` | `FLOAT8` | floating-point number, 8 bytes |

### Text and binary

See [Text and binary](text.md).

| Type | Aliases | Holds |
|---|---|---|
| `VARCHAR` | `TEXT`, `STRING`, `CHAR`, `BPCHAR`, `NVARCHAR` | UTF-8 text of any length |
| `BLOB` | `BYTEA`, `BINARY`, `VARBINARY` | bytes |
| `BIT` | `BITSTRING` | a string of bits |

### Dates and times

See [Dates and times](datetime.md).

| Type | Aliases | Holds |
|---|---|---|
| `DATE` | | a calendar date |
| `TIME` | | a time of day, to the microsecond |
| `TIME_NS` | | a time of day, to the nanosecond |
| `TIME WITH TIME ZONE` | `TIMETZ` | a time of day with a UTC offset |
| `TIMESTAMP` | `DATETIME`, `TIMESTAMP_US` | a date and time, to the microsecond |
| `TIMESTAMP_S` | | a date and time, to the second |
| `TIMESTAMP_MS` | | a date and time, to the millisecond |
| `TIMESTAMP_NS` | | a date and time, to the nanosecond |
| `TIMESTAMP WITH TIME ZONE` | `TIMESTAMPTZ` | an instant in time, to the microsecond |
| `TIMESTAMPTZ_NS` | | an instant in time, to the nanosecond |
| `INTERVAL` | | a length of time in months, days and microseconds |

### Nested types

See [Nested types](nested.md).

| Type | Written | Holds |
|---|---|---|
| `LIST` | `INTEGER[]` | any number of values of one type |
| `ARRAY` | `INTEGER[3]` | a fixed number of values of one type |
| `STRUCT` | `STRUCT(a INTEGER, b VARCHAR)` | named fields, each of its own type |
| `MAP` | `MAP(VARCHAR, INTEGER)` | keys and values |
| `UNION` | `UNION(n INTEGER, s VARCHAR)` | one value out of several possible types |

`ROW` is another name for `STRUCT`.

### Other types

See [Other types](other.md).

| Type | Aliases | Holds |
|---|---|---|
| `BOOLEAN` | `BOOL`, `LOGICAL` | `true` or `false` |
| `UUID` | `GUID` | a 128-bit universally unique identifier |
| `ENUM` | | one value from a fixed list of strings |
| `JSON` | | a JSON document, kept as text |
| `VARIANT` | | a value of any type, with its type |
| `GEOMETRY` | | a geometry: point, line, polygon, ... |

## The type of a value

`typeof` returns the type of its argument as text:

```sql
SELECT typeof(42) AS a, typeof(3000000000) AS b, typeof(1.5) AS c,
       typeof('x') AS d, typeof([1, 2]) AS e;
```

```text
┌─────────┬─────────┬──────────────┬─────────┬───────────┐
│    a    │    b    │      c       │    d    │     e     │
│ varchar │ varchar │   varchar    │ varchar │  varchar  │
├─────────┼─────────┼──────────────┼─────────┼───────────┤
│ INTEGER │ BIGINT  │ DECIMAL(2,1) │ VARCHAR │ INTEGER[] │
└─────────┴─────────┴──────────────┴─────────┴───────────┘
```

The shell also prints the type of each column under its name, in lower case and sometimes in a shorter form
(`int32` for `INTEGER`). `DESCRIBE` shows the types of the columns of a table or a query:

```sql
DESCRIBE SELECT 42 AS a, DATE '2024-03-15' AS b, {'x': 1} AS c;
```

```text
┌─────────────────────┐
│      Describe       │
│                     │
│ a integer           │
│ b date              │
│ c struct(x integer) │
└─────────────────────┘
```

## Listing the types

The table function `pintaildb_types()` lists every type name the database knows, with one row per name (so
aliases have their own rows). `logical_type` is the type the name stands for:

```sql
SELECT type_name, logical_type, type_size, type_category
FROM pintaildb_types()
WHERE database_name = 'memory' AND logical_type IN ('INTEGER', 'DOUBLE')
ORDER BY logical_type, type_name;
```

```text
┌───────────┬──────────────┬───────────┬───────────────┐
│ type_name │ logical_type │ type_size │ type_category │
│  varchar  │   varchar    │   int64   │    varchar    │
├───────────┼──────────────┼───────────┼───────────────┤
│ double    │ DOUBLE       │         8 │ NUMERIC       │
│ float8    │ DOUBLE       │         8 │ NUMERIC       │
│ int       │ INTEGER      │         4 │ NUMERIC       │
│ int32     │ INTEGER      │         4 │ NUMERIC       │
│ int4      │ INTEGER      │         4 │ NUMERIC       │
│ integer   │ INTEGER      │         4 │ NUMERIC       │
│ integral  │ INTEGER      │         4 │ NUMERIC       │
│ signed    │ INTEGER      │         4 │ NUMERIC       │
└───────────┴──────────────┴───────────┴───────────────┘
```

Types you create with [`CREATE TYPE`](other.md#user-defined-types) are listed there too.

## Converting between types

`CAST(x AS type)`, its short form `x::type`, and `TRY_CAST` change a value from one type to another. PintailDB
also converts values on its own where a function or operator needs another type. See [Casting](casting.md).
