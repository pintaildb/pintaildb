# Numeric functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Arithmetic and mathematical functions on numbers. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`abs`](#abs) | Returns `x` without its sign, keeping the input type: negative numbers become positive, others are unchanged. |
| [`acos`](#acos) | Returns the angle in radians, from 0 to pi, whose cosine is `x`. |
| [`acosh`](#acosh) | Returns the value whose hyperbolic cosine is `x`. |
| [`add`](#add) |  |
| [`asin`](#asin) | Returns the angle in radians, from -pi/2 to pi/2, whose sine is `x`. |
| [`asinh`](#asinh) | Returns the value whose hyperbolic sine is `x`. |
| [`atan`](#atan) | Returns the angle in radians, between -pi/2 and pi/2, whose tangent is `x`. |
| [`atan2`](#atan2) | The angle in radians between the positive x-axis and the point (`x`, `y`), from -pi to pi. |
| [`atanh`](#atanh) | Returns the value whose hyperbolic tangent is `x`; `x` of 1 gives infinity. |
| [`binom`](#binom) | The number of ways to choose `k` items out of `n` (the binomial coefficient), as a `HUGEINT`. |
| [`bit_count`](#bit_count) | Counts the 1 bits in `x`. |
| [`cbrt`](#cbrt) | Returns the number whose cube is `x`; negative inputs give negative results. |
| [`ceil`](#ceil) | Returns the smallest whole number that is greater than or equal to `x`. |
| [`cos`](#cos) | The cosine of `x`, an angle given in radians. |
| [`cosh`](#cosh) | The hyperbolic cosine of `x`, that is (e^x + e^-x) / 2. |
| [`cot`](#cot) | The cotangent of `x` (1 divided by its tangent), with `x` in radians. |
| [`decimal_division`](#decimal_division) | Divides `x` by `y` as `DECIMAL` values with exact integer arithmetic, rounding the last digit half to even. |
| [`degrees`](#degrees) | Turns an angle `x` measured in radians into the same angle in degrees. |
| [`divide`](#divide) |  |
| [`even`](#even) | Rounds `x` away from zero to the nearest even whole number; values that are already even stay as they are. |
| [`exp`](#exp) | Returns Euler's number e raised to the power `x`. |
| [`factorial`](#factorial) | The product of all whole numbers from 1 up to `x`, written `x!` or `factorial(x)`. |
| [`fdiv`](#fdiv) | Divides `x` by `y` and rounds the result down to the nearest integer, returned as a `DOUBLE`. |
| [`floor`](#floor) | Returns the largest whole number that is less than or equal to `x`. |
| [`fmod`](#fmod) | The remainder of dividing `x` by `y`, taking the sign of `y` (so `fmod(-7, 3)` is 2). |
| [`gamma`](#gamma) | The gamma function of `x`, which extends the factorial to non-integers: `gamma(n)` equals `(n - 1)!` for a positive whole `n`. |
| [`greatest_common_divisor`](#greatest_common_divisor) | The largest positive integer that divides both `x` and `y` without a remainder. |
| [`isfinite`](#isfinite) | True when `x` is an ordinary number, false when it is infinite or `NaN`. |
| [`isinf`](#isinf) | True when `x` is positive or negative infinity, false otherwise. |
| [`isnan`](#isnan) | True when `x` is the floating point `NaN` (not a number) value, false otherwise. |
| [`least_common_multiple`](#least_common_multiple) | The smallest positive integer that both `x` and `y` divide evenly. |
| [`lgamma`](#lgamma) | Returns the natural logarithm of the absolute value of the gamma function at `x`; useful where `gamma(x)` itself would overflow. |
| [`ln`](#ln) | The logarithm of `x` to base e. |
| [`log`](#log) | The logarithm of `x` to base `b`. |
| [`log10`](#log10) | The base-10 logarithm of `x`: the power 10 must be raised to in order to give `x`. |
| [`log2`](#log2) | The base-2 logarithm of `x`: the power 2 must be raised to in order to give `x`. |
| [`mod`](#mod) |  |
| [`multiply`](#multiply) |  |
| [`nextafter`](#nextafter) | Returns the floating point number closest to `x` in the direction of `y`, one representable step away from `x`. |
| [`pi`](#pi) | The constant pi (about 3.14159), the ratio of a circle's circumference to its diameter, as a `DOUBLE`. |
| [`pow`](#pow) | Raises `x` to the power `y` and returns a `DOUBLE`. |
| [`power`](#power) | Raises `x` to the power `y` and returns a `DOUBLE`. |
| [`radians`](#radians) | Turns an angle `x` measured in degrees into the same angle in radians. |
| [`round`](#round) | Rounds `x` to `precision` digits after the decimal point, with halves going away from zero. |
| [`round_even`](#round_even) | Rounds `x` to `precision` digits after the decimal point, sending exact halves to whichever neighbour has an even last digit (banker's rounding), so 2.5 becomes 2 and 3.5 becomes 4. |
| [`sign`](#sign) | Returns -1 when `x` is negative, 1 when it is positive and 0 when it is zero. |
| [`signbit`](#signbit) | True when the sign bit of `x` is set. |
| [`sin`](#sin) | The sine of `x`, an angle given in radians. |
| [`sinh`](#sinh) | The hyperbolic sine of `x`, that is (e^x - e^-x) / 2. |
| [`sqrt`](#sqrt) | Returns the non-negative number whose square is `x`. |
| [`subtract`](#subtract) |  |
| [`tan`](#tan) | The tangent of `x`, an angle given in radians. |
| [`tanh`](#tanh) | The hyperbolic tangent of `x`: `sinh(x) / cosh(x)`, always between -1 and 1. |
| [`trunc`](#trunc) | Cuts off the digits of `x` beyond `precision` places after the decimal point, moving toward zero without rounding. |
| [`xor`](#xor) | Combines `left` and `right` bit by bit, keeping the bits set in exactly one of them. |

## abs

```text
abs(x TINYINT) → TINYINT
abs(x SMALLINT) → SMALLINT
abs(x INTEGER) → INTEGER
abs(x BIGINT) → BIGINT
abs(x HUGEINT) → HUGEINT
abs(x FLOAT) → FLOAT
abs(x DOUBLE) → DOUBLE
abs(x DECIMAL) → DECIMAL
abs(x UTINYINT) → UTINYINT
abs(x USMALLINT) → USMALLINT
abs(x UINTEGER) → UINTEGER
abs(x UBIGINT) → UBIGINT
abs(x UHUGEINT) → UHUGEINT
```

Returns `x` without its sign, keeping the input type: negative numbers become positive, others are unchanged.

```sql
SELECT abs(-2.75);
```

```text
2.75
```

## acos

```text
acos(x DOUBLE) → DOUBLE
```

Returns the angle in radians, from 0 to pi, whose cosine is `x`. Inputs outside -1 to 1 give `NaN`.

```sql
SELECT acos(1);
```

```text
0.0
```

## acosh

```text
acosh(x DOUBLE) → DOUBLE
```

Returns the value whose hyperbolic cosine is `x`. `x` below 1 gives `NaN`.

```sql
SELECT acosh(1);
```

```text
0.0
```

## add

```text
add(left TINYINT) → TINYINT
add(left TINYINT, right TINYINT) → TINYINT
add(left SMALLINT) → SMALLINT
add(left SMALLINT, right SMALLINT) → SMALLINT
add(left INTEGER) → INTEGER
add(left INTEGER, right INTEGER) → INTEGER
add(left BIGINT) → BIGINT
add(left BIGINT, right BIGINT) → BIGINT
add(left HUGEINT) → HUGEINT
add(left HUGEINT, right HUGEINT) → HUGEINT
add(left FLOAT) → FLOAT
add(left FLOAT, right FLOAT) → FLOAT
add(left DOUBLE) → DOUBLE
add(left DOUBLE, right DOUBLE) → DOUBLE
add(left DECIMAL) → DECIMAL
add(left DECIMAL, right DECIMAL) → DECIMAL
add(left UTINYINT) → UTINYINT
add(left UTINYINT, right UTINYINT) → UTINYINT
add(left USMALLINT) → USMALLINT
add(left USMALLINT, right USMALLINT) → USMALLINT
add(left UINTEGER) → UINTEGER
add(left UINTEGER, right UINTEGER) → UINTEGER
add(left UBIGINT) → UBIGINT
add(left UBIGINT, right UBIGINT) → UBIGINT
add(left UHUGEINT) → UHUGEINT
add(left UHUGEINT, right UHUGEINT) → UHUGEINT
add(left BIGNUM, right BIGNUM) → BIGNUM
add(left BIGNUM) → BIGNUM
add(left DATE, right INTEGER) → DATE
add(left INTEGER, right DATE) → DATE
add(left DATE, right INTERVAL) → TIMESTAMP
add(left INTERVAL, right DATE) → TIMESTAMP
add(left TIMESTAMP, right INTERVAL) → TIMESTAMP
add(left INTERVAL, right TIMESTAMP) → TIMESTAMP
add(left TIMESTAMP_S, right INTERVAL) → TIMESTAMP
add(left INTERVAL, right TIMESTAMP_S) → TIMESTAMP
add(left TIMESTAMP_MS, right INTERVAL) → TIMESTAMP
add(left INTERVAL, right TIMESTAMP_MS) → TIMESTAMP
add(left TIMESTAMP_NS, right INTERVAL) → TIMESTAMP_NS
add(left INTERVAL, right TIMESTAMP_NS) → TIMESTAMP_NS
add(left TIMESTAMP WITH TIME ZONE, right INTERVAL) → TIMESTAMP WITH TIME ZONE
add(left INTERVAL, right TIMESTAMP WITH TIME ZONE) → TIMESTAMP WITH TIME ZONE
add(left TIME, right INTERVAL) → TIME
add(left INTERVAL, right TIME) → TIME
add(left INTERVAL, right INTERVAL) → INTERVAL
add(left DATE, right TIME) → TIMESTAMP
add(left TIME, right DATE) → TIMESTAMP
add(left TIME WITH TIME ZONE, right INTERVAL) → TIME WITH TIME ZONE
add(left INTERVAL, right TIME WITH TIME ZONE) → TIME WITH TIME ZONE
add(left DATE, right TIME WITH TIME ZONE) → TIMESTAMP WITH TIME ZONE
add(left TIME WITH TIME ZONE, right DATE) → TIMESTAMP WITH TIME ZONE
```


## asin

```text
asin(x DOUBLE) → DOUBLE
```

Returns the angle in radians, from -pi/2 to pi/2, whose sine is `x`.

```sql
SELECT asin(1);
```

```text
1.5707963267948966
```

## asinh

```text
asinh(x DOUBLE) → DOUBLE
```

Returns the value whose hyperbolic sine is `x`.

```sql
SELECT asinh(1);
```

```text
0.881373587019543
```

## atan

```text
atan(x DOUBLE) → DOUBLE
```

Returns the angle in radians, between -pi/2 and pi/2, whose tangent is `x`.

```sql
SELECT atan(1);
```

```text
0.7853981633974483
```

## atan2

```text
atan2(y DOUBLE, x DOUBLE) → DOUBLE
```

The angle in radians between the positive x-axis and the point (`x`, `y`), from -pi to pi. Unlike `atan(y / x)`, the signs of both arguments pick the quadrant.

```sql
SELECT atan2(0, -1);
```

```text
3.141592653589793
```

## atanh

```text
atanh(x DOUBLE) → DOUBLE
```

Returns the value whose hyperbolic tangent is `x`; `x` of 1 gives infinity.

```sql
SELECT round(atanh(0.5), 12);
```

```text
0.549306144334
```

## binom

```text
binom(n INTEGER, k INTEGER) → HUGEINT
```

The number of ways to choose `k` items out of `n` (the binomial coefficient), as a `HUGEINT`. It is 0 when `k` is greater than `n`; negative input is an error.

```sql
SELECT binom(52, 5);
```

```text
2598960
```

## bit_count

```text
bit_count(x BIT) → BIGINT
bit_count(x TINYINT) → TINYINT
bit_count(x SMALLINT) → TINYINT
bit_count(x INTEGER) → TINYINT
bit_count(x BIGINT) → TINYINT
bit_count(x HUGEINT) → SMALLINT
```

Counts the 1 bits in `x`. For a negative integer this counts the bits of its two's-complement form, so `-1` gives the bit width of its type.

```sql
SELECT bit_count(255);
```

```text
8
```

## cbrt

```text
cbrt(x DOUBLE) → DOUBLE
```

Returns the number whose cube is `x`; negative inputs give negative results.

```sql
SELECT cbrt(-27);
```

```text
-3.0
```

## ceil

```text
ceil(x DOUBLE) → DOUBLE
```

Returns the smallest whole number that is greater than or equal to `x`.

Also: `ceiling`.

```sql
SELECT ceil(-2.5);
```

```text
-2.0
```

## cos

```text
cos(x DOUBLE) → DOUBLE
```

The cosine of `x`, an angle given in radians.

```sql
SELECT cos(pi());
```

```text
-1.0
```

## cosh

```text
cosh(x DOUBLE) → DOUBLE
```

The hyperbolic cosine of `x`, that is (e^x + e^-x) / 2.

```sql
SELECT cosh(0);
```

```text
1.0
```

## cot

```text
cot(x DOUBLE) → DOUBLE
```

The cotangent of `x` (1 divided by its tangent), with `x` in radians. `cot(0)` is infinity.

```sql
SELECT cot(pi() / 4);
```

```text
1.0000000000000002
```

## decimal_division

```text
decimal_division(x DECIMAL, y DECIMAL) → DECIMAL
decimal_division(x DECIMAL, y DECIMAL, scale INTEGER) → DECIMAL
```

Divides `x` by `y` as `DECIMAL` values with exact integer arithmetic, rounding the last digit half to even. Without `scale`, the result scale is the larger of 6 and (scale of `x` + precision of `y` + 1); a constant `scale` from 0 to 38 sets it instead. Dividing by zero is an error.

```sql
SELECT decimal_division(7.50::DECIMAL(5,2), 2.0::DECIMAL(4,1), 3);
```

```text
3.750
```

## degrees

```text
degrees(x DOUBLE) → DOUBLE
```

Turns an angle `x` measured in radians into the same angle in degrees.

```sql
SELECT degrees(pi() / 2);
```

```text
90.0
```

## divide

```text
divide(left TINYINT, right TINYINT) → TINYINT
divide(left SMALLINT, right SMALLINT) → SMALLINT
divide(left INTEGER, right INTEGER) → INTEGER
divide(left BIGINT, right BIGINT) → BIGINT
divide(left HUGEINT, right HUGEINT) → HUGEINT
divide(left FLOAT, right FLOAT) → FLOAT
divide(left DOUBLE, right DOUBLE) → DOUBLE
divide(left UTINYINT, right UTINYINT) → UTINYINT
divide(left USMALLINT, right USMALLINT) → USMALLINT
divide(left UINTEGER, right UINTEGER) → UINTEGER
divide(left UBIGINT, right UBIGINT) → UBIGINT
divide(left UHUGEINT, right UHUGEINT) → UHUGEINT
divide(left BIGNUM, right BIGNUM) → BIGNUM
```


## even

```text
even(x DOUBLE) → DOUBLE
```

Rounds `x` away from zero to the nearest even whole number; values that are already even stay as they are.

```sql
SELECT even(-1.2);
```

```text
-2.0
```

## exp

```text
exp(x DOUBLE) → DOUBLE
```

Returns Euler's number e raised to the power `x`.

```sql
SELECT exp(2);
```

```text
7.38905609893065
```

## factorial

```text
factorial(x INTEGER) → HUGEINT
```

The product of all whole numbers from 1 up to `x`, written `x!` or `factorial(x)`. The result is a `HUGEINT`; `0!` is 1, a negative `x` is an error, and values above 33 overflow.

```sql
SELECT 6!;
```

```text
720
```

## fdiv

```text
fdiv(x, y)
```

Divides `x` by `y` and rounds the result down to the nearest integer, returned as a `DOUBLE`. Division by zero gives `inf`.

```sql
SELECT fdiv(7, 2);
```

```text,no-check
3.0
```

```sql
SELECT fdiv(-7, 2);
```

```text,no-check
-4.0
```

## floor

```text
floor(x DOUBLE) → DOUBLE
```

Returns the largest whole number that is less than or equal to `x`.

```sql
SELECT floor(-3.2);
```

```text
-4.0
```

## fmod

```text
fmod(x FLOAT, y FLOAT) → FLOAT
fmod(x DOUBLE, y DOUBLE) → DOUBLE
```

The remainder of dividing `x` by `y`, taking the sign of `y` (so `fmod(-7, 3)` is 2). The result is always a `DOUBLE`; a zero `y` gives `NaN`.

```sql
SELECT fmod(-7.5, 2);
```

```text
0.5
```

## gamma

```text
gamma(x DOUBLE) → DOUBLE
```

The gamma function of `x`, which extends the factorial to non-integers: `gamma(n)` equals `(n - 1)!` for a positive whole `n`.

```sql
SELECT gamma(5);
```

```text
24.0
```

## greatest_common_divisor

```text
greatest_common_divisor(x BIGINT, y BIGINT) → BIGINT
greatest_common_divisor(x HUGEINT, y HUGEINT) → HUGEINT
```

The largest positive integer that divides both `x` and `y` without a remainder. Signs are ignored, and `gcd(0, 0)` is 0.

Also: `gcd`.

```sql
SELECT greatest_common_divisor(12, 18);
```

```text
6
```

## isfinite

```text
isfinite(x FLOAT) → BOOLEAN
isfinite(x DOUBLE) → BOOLEAN
isfinite(x DATE) → BOOLEAN
isfinite(x TIMESTAMP) → BOOLEAN
isfinite(x TIMESTAMP WITH TIME ZONE) → BOOLEAN
```

True when `x` is an ordinary number, false when it is infinite or `NaN`.

```sql
SELECT isfinite('inf'::DOUBLE);
```

```text
false
```

## isinf

```text
isinf(x FLOAT) → BOOLEAN
isinf(x DOUBLE) → BOOLEAN
isinf(x DATE) → BOOLEAN
isinf(x TIMESTAMP) → BOOLEAN
isinf(x TIMESTAMP WITH TIME ZONE) → BOOLEAN
```

True when `x` is positive or negative infinity, false otherwise.

```sql
SELECT isinf('-inf'::DOUBLE);
```

```text
true
```

## isnan

```text
isnan(x FLOAT) → BOOLEAN
isnan(x DOUBLE) → BOOLEAN
```

True when `x` is the floating point `NaN` (not a number) value, false otherwise.

```sql
SELECT isnan(sqrt(-1));
```

```text
true
```

## least_common_multiple

```text
least_common_multiple(x BIGINT, y BIGINT) → BIGINT
least_common_multiple(x HUGEINT, y HUGEINT) → HUGEINT
```

The smallest positive integer that both `x` and `y` divide evenly. Signs are ignored, and the result is 0 if either argument is 0.

Also: `lcm`.

```sql
SELECT least_common_multiple(4, 6);
```

```text
12
```

## lgamma

```text
lgamma(x DOUBLE) → DOUBLE
```

Returns the natural logarithm of the absolute value of the gamma function at `x`; useful where `gamma(x)` itself would overflow.

```sql
SELECT lgamma(10);
```

```text
12.80182748008147
```

## ln

```text
ln(x DOUBLE) → DOUBLE
```

The logarithm of `x` to base e. Zero gives minus infinity and negative input gives `NaN`.

```sql
SELECT ln(exp(3));
```

```text
3.0
```

## log

```text
log(b DOUBLE) → DOUBLE
log(b DOUBLE, x DOUBLE) → DOUBLE
```

The logarithm of `x` to base `b`. Called with a single argument, the base is 10.

```sql
SELECT log(3, 81);
```

```text
4.0
```

## log10

```text
log10(x DOUBLE) → DOUBLE
```

The base-10 logarithm of `x`: the power 10 must be raised to in order to give `x`.

```sql
SELECT log10(0.01);
```

```text
-2.0
```

## log2

```text
log2(x DOUBLE) → DOUBLE
```

The base-2 logarithm of `x`: the power 2 must be raised to in order to give `x`.

```sql
SELECT log2(1024);
```

```text
10.0
```

## mod

```text
mod(left TINYINT, right TINYINT) → TINYINT
mod(left SMALLINT, right SMALLINT) → SMALLINT
mod(left INTEGER, right INTEGER) → INTEGER
mod(left BIGINT, right BIGINT) → BIGINT
mod(left HUGEINT, right HUGEINT) → HUGEINT
mod(left FLOAT, right FLOAT) → FLOAT
mod(left DOUBLE, right DOUBLE) → DOUBLE
mod(left DECIMAL, right DECIMAL) → DECIMAL
mod(left UTINYINT, right UTINYINT) → UTINYINT
mod(left USMALLINT, right USMALLINT) → USMALLINT
mod(left UINTEGER, right UINTEGER) → UINTEGER
mod(left UBIGINT, right UBIGINT) → UBIGINT
mod(left UHUGEINT, right UHUGEINT) → UHUGEINT
mod(left BIGNUM, right BIGNUM) → BIGNUM
```


## multiply

```text
multiply(left TINYINT, right TINYINT) → TINYINT
multiply(left SMALLINT, right SMALLINT) → SMALLINT
multiply(left INTEGER, right INTEGER) → INTEGER
multiply(left BIGINT, right BIGINT) → BIGINT
multiply(left HUGEINT, right HUGEINT) → HUGEINT
multiply(left FLOAT, right FLOAT) → FLOAT
multiply(left DOUBLE, right DOUBLE) → DOUBLE
multiply(left DECIMAL, right DECIMAL) → DECIMAL
multiply(left UTINYINT, right UTINYINT) → UTINYINT
multiply(left USMALLINT, right USMALLINT) → USMALLINT
multiply(left UINTEGER, right UINTEGER) → UINTEGER
multiply(left UBIGINT, right UBIGINT) → UBIGINT
multiply(left UHUGEINT, right UHUGEINT) → UHUGEINT
multiply(left BIGNUM, right BIGNUM) → BIGNUM
multiply(left INTERVAL, right BIGINT) → INTERVAL
multiply(left BIGINT, right INTERVAL) → INTERVAL
multiply(left INTERVAL, right DOUBLE) → INTERVAL
multiply(left DOUBLE, right INTERVAL) → INTERVAL
```


## nextafter

```text
nextafter(x DOUBLE, y DOUBLE) → DOUBLE
nextafter(x FLOAT, y FLOAT) → FLOAT
```

Returns the floating point number closest to `x` in the direction of `y`, one representable step away from `x`.

```sql
SELECT nextafter(2.0::DOUBLE, 1.0::DOUBLE);
```

```text
1.9999999999999998
```

## pi

```text
pi() → DOUBLE
```

The constant pi (about 3.14159), the ratio of a circle's circumference to its diameter, as a `DOUBLE`.

```sql
SELECT 2 * pi();
```

```text
6.283185307179586
```

## pow

```text
pow(x DOUBLE, y DOUBLE) → DOUBLE
```

Raises `x` to the power `y` and returns a `DOUBLE`.

```sql
SELECT pow(2, 3);
```

```text
8.0
```

```sql
SELECT power(2, 3);
```

```text
8.0
```

## power

```text
power(x DOUBLE, y DOUBLE) → DOUBLE
```

Raises `x` to the power `y` and returns a `DOUBLE`.

```sql
SELECT power(2, 3);
```

```text
8.0
```

## radians

```text
radians(x DOUBLE) → DOUBLE
```

Turns an angle `x` measured in degrees into the same angle in radians.

```sql
SELECT radians(45);
```

```text
0.7853981633974483
```

## round

```text
round(x DOUBLE) → DOUBLE
round(x TINYINT, precision INTEGER) → TINYINT
round(x SMALLINT, precision INTEGER) → SMALLINT
round(x INTEGER, precision INTEGER) → INTEGER
round(x BIGINT, precision INTEGER) → BIGINT
round(x HUGEINT, precision INTEGER) → HUGEINT
round(x DOUBLE, precision INTEGER) → DOUBLE
```

Rounds `x` to `precision` digits after the decimal point, with halves going away from zero. A negative `precision` rounds to tens, hundreds and so on; without `precision`, `x` is rounded to a whole number.

```sql
SELECT round(3.14159, 3);
```

```text
3.142
```

## round_even

```text
round_even(x DOUBLE) → DOUBLE
round_even(x DOUBLE, precision INTEGER) → DOUBLE
```

Rounds `x` to `precision` digits after the decimal point, sending exact halves to whichever neighbour has an even last digit (banker's rounding), so 2.5 becomes 2 and 3.5 becomes 4.

Also: `roundbankers`.

```sql
SELECT round_even(0.125, 2);
```

```text
0.12
```

## sign

```text
sign(x TINYINT) → TINYINT
sign(x SMALLINT) → TINYINT
sign(x INTEGER) → TINYINT
sign(x BIGINT) → TINYINT
sign(x HUGEINT) → TINYINT
sign(x DOUBLE) → TINYINT
```

Returns -1 when `x` is negative, 1 when it is positive and 0 when it is zero.

```sql
SELECT sign(-2.5);
```

```text
-1
```

## signbit

```text
signbit(x FLOAT) → BOOLEAN
signbit(x DOUBLE) → BOOLEAN
```

True when the sign bit of `x` is set. For floating point values this includes negative zero, so `signbit(-0.0::DOUBLE)` is true.

```sql
SELECT signbit(-0.0::DOUBLE);
```

```text
true
```

## sin

```text
sin(x DOUBLE) → DOUBLE
```

The sine of `x`, an angle given in radians.

```sql
SELECT sin(pi() / 2);
```

```text
1.0
```

## sinh

```text
sinh(x DOUBLE) → DOUBLE
```

The hyperbolic sine of `x`, that is (e^x - e^-x) / 2.

```sql
SELECT round(sinh(2), 12);
```

```text
3.626860407847
```

## sqrt

```text
sqrt(x DOUBLE) → DOUBLE
```

Returns the non-negative number whose square is `x`. Negative input gives `NaN`.

```sql
SELECT sqrt(2);
```

```text
1.4142135623730951
```

## subtract

```text
subtract(left TINYINT) → TINYINT
subtract(left TINYINT, right TINYINT) → TINYINT
subtract(left SMALLINT) → SMALLINT
subtract(left SMALLINT, right SMALLINT) → SMALLINT
subtract(left INTEGER) → INTEGER
subtract(left INTEGER, right INTEGER) → INTEGER
subtract(left BIGINT) → BIGINT
subtract(left BIGINT, right BIGINT) → BIGINT
subtract(left HUGEINT) → HUGEINT
subtract(left HUGEINT, right HUGEINT) → HUGEINT
subtract(left FLOAT) → FLOAT
subtract(left FLOAT, right FLOAT) → FLOAT
subtract(left DOUBLE) → DOUBLE
subtract(left DOUBLE, right DOUBLE) → DOUBLE
subtract(left DECIMAL) → DECIMAL
subtract(left DECIMAL, right DECIMAL) → DECIMAL
subtract(left UTINYINT) → UTINYINT
subtract(left UTINYINT, right UTINYINT) → UTINYINT
subtract(left USMALLINT) → USMALLINT
subtract(left USMALLINT, right USMALLINT) → USMALLINT
subtract(left UINTEGER) → UINTEGER
subtract(left UINTEGER, right UINTEGER) → UINTEGER
subtract(left UBIGINT) → UBIGINT
subtract(left UBIGINT, right UBIGINT) → UBIGINT
subtract(left UHUGEINT) → UHUGEINT
subtract(left UHUGEINT, right UHUGEINT) → UHUGEINT
subtract(left INTERVAL) → INTERVAL
subtract(left BIGNUM, right BIGNUM) → BIGNUM
subtract(left BIGNUM) → BIGNUM
subtract(left DATE, right DATE) → BIGINT
subtract(left DATE, right INTEGER) → DATE
subtract(left DATE, right INTERVAL) → TIMESTAMP
subtract(left TIMESTAMP, right INTERVAL) → TIMESTAMP
subtract(left TIMESTAMP_S, right INTERVAL) → TIMESTAMP
subtract(left TIMESTAMP_MS, right INTERVAL) → TIMESTAMP
subtract(left TIMESTAMP_NS, right INTERVAL) → TIMESTAMP_NS
subtract(left TIMESTAMP WITH TIME ZONE, right INTERVAL) → TIMESTAMP WITH TIME ZONE
subtract(left TIME, right INTERVAL) → TIME
subtract(left TIME WITH TIME ZONE, right INTERVAL) → TIME WITH TIME ZONE
subtract(left INTERVAL, right INTERVAL) → INTERVAL
subtract(left TIMESTAMP, right TIMESTAMP) → INTERVAL
subtract(left TIMESTAMP WITH TIME ZONE, right TIMESTAMP WITH TIME ZONE) → INTERVAL
```


## tan

```text
tan(x DOUBLE) → DOUBLE
```

The tangent of `x`, an angle given in radians.

```sql
SELECT round(tan(1), 12);
```

```text
1.557407724655
```

## tanh

```text
tanh(x DOUBLE) → DOUBLE
```

The hyperbolic tangent of `x`: `sinh(x) / cosh(x)`, always between -1 and 1.

```sql
SELECT tanh(0.5);
```

```text
0.46211715726000974
```

## trunc

```text
trunc(x DOUBLE) → DOUBLE
trunc(x DOUBLE, precision INTEGER) → DOUBLE
```

Cuts off the digits of `x` beyond `precision` places after the decimal point, moving toward zero without rounding. Without `precision`, the fractional part is dropped.

```sql
SELECT trunc(-8.97, 1);
```

```text
-8.9
```

## xor

```text
xor(left BIT, right BIT) → BIT
xor(left TINYINT, right TINYINT) → TINYINT
xor(left SMALLINT, right SMALLINT) → SMALLINT
xor(left INTEGER, right INTEGER) → INTEGER
xor(left BIGINT, right BIGINT) → BIGINT
xor(left HUGEINT, right HUGEINT) → HUGEINT
xor(left UTINYINT, right UTINYINT) → UTINYINT
xor(left USMALLINT, right USMALLINT) → USMALLINT
xor(left UINTEGER, right UINTEGER) → UINTEGER
xor(left UBIGINT, right UBIGINT) → UBIGINT
xor(left UHUGEINT, right UHUGEINT) → UHUGEINT
```

Combines `left` and `right` bit by bit, keeping the bits set in exactly one of them.

```sql
SELECT xor(12, 10);
```

```text
6
```
