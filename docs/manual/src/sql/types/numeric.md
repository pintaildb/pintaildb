# Numbers

This page covers the number types: integers, exact decimals and floating-point numbers, how numeric literals
get their type, and what arithmetic does at the edges (overflow, division, rounding). The functions on
numbers are in the [numeric function reference](../../functions/numeric.md).

## Integer types

| Type | Aliases | Size | Range |
|---|---|---|---|
| `TINYINT` | `INT1` | 1 byte | -128 to 127 |
| `SMALLINT` | `INT2`, `INT16`, `SHORT` | 2 bytes | -32,768 to 32,767 |
| `INTEGER` | `INT`, `INT4`, `INT32`, `SIGNED`, `INTEGRAL` | 4 bytes | -2,147,483,648 to 2,147,483,647 |
| `BIGINT` | `INT8`, `INT64`, `LONG`, `OID` | 8 bytes | -9,223,372,036,854,775,808 to 9,223,372,036,854,775,807 |
| `HUGEINT` | `INT128` | 16 bytes | -2<sup>127</sup> to 2<sup>127</sup> - 1 |
| `UTINYINT` | `UINT8` | 1 byte | 0 to 255 |
| `USMALLINT` | `UINT16` | 2 bytes | 0 to 65,535 |
| `UINTEGER` | `UINT32` | 4 bytes | 0 to 4,294,967,295 |
| `UBIGINT` | `UINT64` | 8 bytes | 0 to 18,446,744,073,709,551,615 |
| `UHUGEINT` | `UINT128` | 16 bytes | 0 to 2<sup>128</sup> - 1 |

```sql
CREATE TABLE counters (small TINYINT, big BIGINT, positive UINTEGER);
INSERT INTO counters VALUES (100, 9000000000, 4000000000);
SELECT * FROM counters;
```

```text
┌───────┬────────────┬────────────┐
│ small │    big     │  positive  │
│ int8  │   int64    │   uint32   │
├───────┼────────────┼────────────┤
│   100 │ 9000000000 │ 4000000000 │
└───────┴────────────┴────────────┘
```

A value outside the range of the type is an error, whether it comes from a cast or from arithmetic.

```sql
SELECT 256::UTINYINT;
```

```text
Conversion Error: Type INT32 with value 256 can't be cast because the value is out of range for the destination type UINT8

LINE 1: SELECT 256::UTINYINT;
                  ^^^^^^^^^^
```

## BIGNUM

`BIGNUM` (alias `VARINT`) holds an integer of any size. It is slower than the fixed-size types; use it for
values that do not fit in `HUGEINT`.

```sql
SELECT '123456789012345678901234567890123456789012345'::BIGNUM AS n,
       typeof(n) AS type;
```

```text
┌───────────────────────────────────────────────┬─────────┐
│                       n                       │  type   │
│                    bignum                     │ varchar │
├───────────────────────────────────────────────┼─────────┤
│ 123456789012345678901234567890123456789012345 │ BIGNUM  │
└───────────────────────────────────────────────┴─────────┘
```

An integer literal too large for `HUGEINT` and `UHUGEINT` is a `BIGNUM`:

```sql
SELECT 1234567890123456789012345678901234567890 * 1000 AS n, typeof(n) AS type;
```

```text
┌─────────────────────────────────────────────┬─────────┐
│                      n                      │  type   │
│                   bignum                    │ varchar │
├─────────────────────────────────────────────┼─────────┤
│ 1234567890123456789012345678901234567890000 │ BIGNUM  │
└─────────────────────────────────────────────┴─────────┘
```

## DECIMAL

`DECIMAL(p, s)` (aliases `NUMERIC`, `DEC`) holds an exact decimal number with `p` digits in all (the
precision, 1 to 38), of which `s` are after the decimal point (the scale, 0 to `p`). Use it for money and
other values that must not pick up rounding errors. `DECIMAL` without arguments is `DECIMAL(18,3)`, and
`DECIMAL(p)` is `DECIMAL(p,0)`.

```sql
SELECT 3.14159::DECIMAL(5,2) AS a, typeof(1::DECIMAL) AS b,
       typeof(1::DECIMAL(10)) AS c;
```

```text
┌──────────────┬───────────────┬───────────────┐
│      a       │       b       │       c       │
│ decimal(5,2) │    varchar    │    varchar    │
├──────────────┼───────────────┼───────────────┤
│         3.14 │ DECIMAL(18,3) │ DECIMAL(10,0) │
└──────────────┴───────────────┴───────────────┘
```

A cast to a smaller scale rounds half away from zero. A value with more digits before the point than the type
allows is an error:

```sql
SELECT 1.005::DECIMAL(4,2) AS a, (-1.005)::DECIMAL(4,2) AS b;
```

```text
┌──────────────┬──────────────┐
│      a       │      b       │
│ decimal(4,2) │ decimal(4,2) │
├──────────────┼──────────────┤
│         1.01 │        -1.01 │
└──────────────┴──────────────┘
```

```sql
SELECT 12345.678::DECIMAL(5,2);
```

```text
Conversion Error: Casting value "12345.678" to type DECIMAL(5,2) failed: value is out of range!

LINE 1: SELECT 12345.678::DECIMAL(5,2);
                        ^^^^^^^^^^^^^^
```

### The type of decimal arithmetic

Arithmetic on decimals stays exact, and the result type grows to hold the result:

- `+` and `-`: the larger scale, and one more digit before the point than the larger of the two.
- `*`: the scales add up, and so do the precisions.
- `/`: the result is a `DOUBLE`.

The precision never goes above 38.

```sql
SELECT typeof(1.5::DECIMAL(4,1) + 2.25::DECIMAL(5,2)) AS sum,
       typeof(1.5::DECIMAL(4,1) * 2.25::DECIMAL(5,2)) AS product,
       typeof(1.5::DECIMAL(4,1) / 2.25::DECIMAL(5,2)) AS quotient;
```

```text
┌──────────────┬──────────────┬──────────┐
│     sum      │   product    │ quotient │
│   varchar    │   varchar    │ varchar  │
├──────────────┼──────────────┼──────────┤
│ DECIMAL(6,2) │ DECIMAL(9,3) │ DOUBLE   │
└──────────────┴──────────────┴──────────┘
```

A result that does not fit in 38 digits is an error:

```sql
SELECT 99999999999999999999999999999999999999::DECIMAL(38,0) + 1;
```

```text
Out of Range Error: Overflow in addition of DECIMAL(38) (99999999999999999999999999999999999999 + 1);
```

`sum` of a decimal column returns `DECIMAL(38, s)`, so totals do not overflow; `avg` returns a `DOUBLE`.

## FLOAT and DOUBLE

`FLOAT` (aliases `FLOAT4`, `REAL`) is a 4-byte IEEE 754 floating-point number, with about 7 significant
digits. `DOUBLE` (alias `FLOAT8`) is an 8-byte one, with about 15 to 17. They are fast and cover a wide range,
but they are not exact:

```sql
SELECT 0.1::DOUBLE + 0.2::DOUBLE AS d, 2::FLOAT / 3 AS f;
```

```text
┌─────────────────────┬───────────┐
│          d          │     f     │
│       double        │   float   │
├─────────────────────┼───────────┤
│ 0.30000000000000004 │ 0.6666667 │
└─────────────────────┴───────────┘
```

### Infinity and NaN

Floating-point types have three special values: `inf` (infinity), `-inf` and `nan` (not a number). Write
them as strings cast to the type; `'Infinity'`, `'-Infinity'` and `'NaN'` are accepted too.

```sql
SELECT 'inf'::DOUBLE AS a, '-inf'::DOUBLE AS b, 'nan'::DOUBLE AS c,
       'Infinity'::FLOAT AS d;
```

```text
┌────────┬────────┬────────┬───────┐
│   a    │   b    │   c    │   d   │
│ double │ double │ double │ float │
├────────┼────────┼────────┼───────┤
│    inf │   -inf │    nan │   inf │
└────────┴────────┴────────┴───────┘
```

Unlike in the IEEE 754 standard, `nan` is equal to itself and sorts above every other value, `inf`
included, so it can be compared, grouped and ordered like any other value:

```sql
SELECT x
FROM (
    VALUES (1.0::DOUBLE), ('nan'::DOUBLE), ('inf'::DOUBLE), ('-inf'::DOUBLE)
) t(x)
ORDER BY x;
```

```text
┌────────┐
│   x    │
│ double │
├────────┤
│   -inf │
│    1.0 │
│    inf │
│    nan │
└────────┘
```

`isinf`, `isnan` and `isfinite` in the [numeric function reference](../../functions/numeric.md) test for these
values.

## Numeric literals

The type of a number written in a query depends on how it is written:

| Literal | Type |
|---|---|
| an integer that fits in `INTEGER` | `INTEGER` |
| a larger integer | `BIGINT`, then `HUGEINT`, `UHUGEINT`, `BIGNUM` |
| a number with a decimal point | `DECIMAL(p,s)`, with just the digits written |
| a number with an exponent (`1e3`, `2.5E-4`) | `DOUBLE` |

Underscores may separate groups of digits.

```sql
SELECT typeof(1) AS a, typeof(3000000000) AS b, typeof(123.45) AS c,
       typeof(1e3) AS d, 1_000_000 AS e;
```

```text
┌─────────┬─────────┬──────────────┬─────────┬─────────┐
│    a    │    b    │      c       │    d    │    e    │
│ varchar │ varchar │   varchar    │ varchar │  int32  │
├─────────┼─────────┼──────────────┼─────────┼─────────┤
│ INTEGER │ BIGINT  │ DECIMAL(5,2) │ DOUBLE  │ 1000000 │
└─────────┴─────────┴──────────────┴─────────┴─────────┘
```

To give a literal another type, cast it: `1::TINYINT`, `CAST(2.5 AS DOUBLE)`. A leading `-` is an operator
applied to the literal, and `::` binds more tightly than `-`, so write `(-1)::TINYINT`, not `-1::TINYINT`,
when the value is the lowest of its type:

```sql
SELECT (-128)::TINYINT AS t;
```

```text
┌──────┐
│  t   │
│ int8 │
├──────┤
│ -128 │
└──────┘
```

## Arithmetic

### Result types

When the two sides of an operator have different numeric types, the result has the type that can hold both:

```sql
SELECT typeof(1::TINYINT + 1::SMALLINT) AS a,
       typeof(1::INTEGER + 1::BIGINT) AS b,
       typeof(1::UINTEGER + 1::INTEGER) AS c,
       typeof(1::INTEGER + 1.5) AS d,
       typeof(1::INTEGER + 1.5::DOUBLE) AS e;
```

```text
┌──────────┬─────────┬─────────┬───────────────┬─────────┐
│    a     │    b    │    c    │       d       │    e    │
│ varchar  │ varchar │ varchar │    varchar    │ varchar │
├──────────┼─────────┼─────────┼───────────────┼─────────┤
│ SMALLINT │ BIGINT  │ BIGINT  │ DECIMAL(12,1) │ DOUBLE  │
└──────────┴─────────┴─────────┴───────────────┴─────────┘
```

The operations on two values of one integer type keep that type; they do not widen on their own.

### Overflow

Integer and decimal arithmetic checks for overflow. A result outside the range of the type is an error, not
a value that wraps around:

```sql
SELECT 2147483647 + 1;
```

```text
Out of Range Error: Overflow in addition of INT32 (2147483647 + 1)!
```

```sql
SELECT 1::UTINYINT - 2::UTINYINT;
```

```text
Out of Range Error: Overflow in subtraction of UINT8 (1 - 2)!
```

Cast one side to a larger type to get the result: `2147483647::BIGINT + 1`.

### Division

`/` keeps the fraction and returns a `DOUBLE`, even for two integers. `//` is integer division: it
returns the integer type and drops the fraction (rounds toward zero). `%` is the remainder, with the sign of
the left side.

```sql
SELECT 7 / 2 AS a, 7 // 2 AS b, -7 // 2 AS c, 7 % 3 AS d, -7 % 3 AS e;
```

```text
┌────────┬───────┬───────┬───────┬───────┐
│   a    │   b   │   c   │   d   │   e   │
│ double │ int32 │ int32 │ int32 │ int32 │
├────────┼───────┼───────┼───────┼───────┤
│    3.5 │     3 │    -3 │     1 │    -1 │
└────────┴───────┴───────┴───────┴───────┘
```

Integer division or remainder by zero is an error. `TRY(...)` turns the error into NULL:

```sql
SELECT 1 // 0;
```

```text
Invalid Input Error: Division by zero in expression (1 // 0). Use TRY(...) to return NULL for this expression, or SET error_on_division_by_zero=false to return NULL for all divisions by zero.
```

```sql
SELECT TRY(1 // 0) AS x;
```

```text
┌───────┐
│   x   │
│ int32 │
├───────┤
│  NULL │
└───────┘
```

The setting `error_on_division_by_zero` makes every division by zero return NULL instead:

```sql
SET error_on_division_by_zero = false;
SELECT 1 // 0 AS a, 5 % 0 AS b;
RESET error_on_division_by_zero;
```

```text
┌───────┬───────┐
│   a   │   b   │
│ int32 │ int32 │
├───────┼───────┤
│  NULL │  NULL │
└───────┴───────┘
```

### Converting to integers

A cast from a decimal or a floating-point number to an integer type rounds to the nearest integer. Decimals
round halves away from zero; floating-point numbers round halves to the even neighbour.

```sql
SELECT 2.5::INTEGER AS a, 3.5::INTEGER AS b, (-3.7)::INTEGER AS c,
       2.5::DOUBLE::INTEGER AS d;
```

```text
┌───────┬───────┬───────┬───────┐
│   a   │   b   │   c   │   d   │
│ int32 │ int32 │ int32 │ int32 │
├───────┼───────┼───────┼───────┤
│     3 │     4 │    -4 │     2 │
└───────┴───────┴───────┴───────┘
```

To truncate or round another way, use `trunc`, `floor`, `ceil` or `round` from the
[numeric function reference](../../functions/numeric.md). Other conversions are on the
[Casting](casting.md) page.
