# Aggregate functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Aggregate functions: they combine the values of many rows into one, with GROUP BY or as window functions. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`any_value`](#any_value) | Picks a value of `arg` from the group, skipping `NULL`s: the first non-`NULL` value in input order, or in the order given by an `ORDER BY` inside the call. |
| [`approx_count_distinct`](#approx_count_distinct) | Estimates how many distinct non-`NULL` values the input has, using a HyperLogLog sketch. |
| [`approx_quantile`](#approx_quantile) | Estimates the `pos` quantile of `x` with a T-Digest sketch; `pos` is between 0 and 1. |
| [`approx_top_k`](#approx_top_k) | Returns a `LIST` of the `k` values of `val` that appear most often, most frequent first. |
| [`arg_max`](#arg_max) | Returns `arg` from the row where `val` is largest. |
| [`arg_max_null`](#arg_max_null) | Returns `arg` from the row where `val` is largest. |
| [`arg_max_nulls_last`](#arg_max_nulls_last) | Returns `arg` from the row with the largest `val`, keeping rows whose `arg` is `NULL` and sorting `NULL` values of `val` after all others. |
| [`arg_min`](#arg_min) | Returns `arg` from the row where `val` is smallest. |
| [`arg_min_null`](#arg_min_null) | Returns `arg` from the row where `val` is smallest. |
| [`arg_min_nulls_last`](#arg_min_nulls_last) | Returns `arg` from the row with the smallest `val`, keeping rows whose `arg` is `NULL` and sorting `NULL` values of `val` after all others. |
| [`avg`](#avg) | The arithmetic mean of the non-`NULL` values of `x`. |
| [`bit_and`](#bit_and) | Combines all non-`NULL` values of `arg` with bitwise AND, so a bit is set in the result only when it is set in every value. |
| [`bit_or`](#bit_or) | Combines all non-`NULL` values of `arg` with bitwise OR, so a bit is set in the result when it is set in any value. |
| [`bit_xor`](#bit_xor) | Combines all non-`NULL` values of `arg` with bitwise exclusive OR. |
| [`bitstring_agg`](#bitstring_agg) | Builds a `BIT` string with one bit per possible integer value, setting the bits of the values that occur in `arg`. |
| [`bool_and`](#bool_and) | `TRUE` when every non-`NULL` value of `arg` is `TRUE`, `FALSE` when at least one is `FALSE`, and `NULL` when there are no non-`NULL` values. |
| [`bool_or`](#bool_or) | `TRUE` when at least one value of `arg` is `TRUE`, `FALSE` when all non-`NULL` values are `FALSE`, and `NULL` when there are no non-`NULL` values. |
| [`combine_aggr`](#combine_aggr) | Merges aggregate states (as produced with `EXPORT_STATE`) into one state of the same aggregate. |
| [`corr`](#corr) | Pearson's correlation coefficient of `y` and `x`, from -1 to 1, computed over the rows where both are non-`NULL`. |
| [`count`](#count) | The number of rows in which `arg` is not `NULL`. |
| [`count_if`](#count_if) | The number of rows where the `BOOLEAN` `arg` is `TRUE`; `FALSE` and `NULL` are not counted. |
| [`count_star`](#count_star) |  |
| [`covar_pop`](#covar_pop) | The population covariance of `y` and `x` (divides by the number of pairs). |
| [`covar_samp`](#covar_samp) | The sample covariance of `y` and `x` (divides by the number of pairs minus one). |
| [`decimal_average`](#decimal_average) | Averages a `DECIMAL` input exactly, with integer arithmetic, rounding half to even. |
| [`entropy`](#entropy) | The Shannon entropy, in bits (log base 2), of how often each distinct value of `x` occurs. |
| [`favg`](#favg) | The mean of `x`, summed with Kahan compensated summation so that rounding errors in floating-point input do not build up. |
| [`first`](#first) | Returns `arg` from the first row of the group, even when that value is `NULL`. |
| [`geomean`](#geomean) | Calculates the geometric mean of the values in `x`: the n-th root of their product. |
| [`histogram`](#histogram) | Counts how often each value of `arg` occurs and returns a `MAP` from value to count. |
| [`histogram_exact`](#histogram_exact) | Counts the values of `arg` that equal each entry of `bins` and returns a `MAP` from bin to count. |
| [`kahan_sum`](#kahan_sum) | The sum of `arg` as a `DOUBLE`, computed with Kahan compensated summation to limit floating-point rounding error. |
| [`kurtosis`](#kurtosis) | The sample excess kurtosis of `x` (Fisher's definition, so a normal distribution gives 0), with a correction for sample size. |
| [`kurtosis_pop`](#kurtosis_pop) | The population excess kurtosis of `x` (Fisher's definition, normal distribution = 0), with no sample-size correction. |
| [`last`](#last) | Returns `arg` from the last row of the group, `NULL` included. |
| [`list`](#list) | Gathers every value of `arg`, `NULL`s included, into a `LIST`. |
| [`lttb`](#lttb) | Reduces a series of (`x`, `y`) points to at most `n` points that keep its visual shape, using the Largest-Triangle-Three-Buckets method. |
| [`mad`](#mad) | The median absolute deviation of `x`: the median of each value's distance from the median. |
| [`max`](#max) | The largest value of `arg` in the group, ignoring `NULL`s. |
| [`median`](#median) | The middle value of `x`, ignoring `NULL`s. |
| [`min`](#min) | The smallest value of `arg` in the group, ignoring `NULL`s. |
| [`mode`](#mode) | The value of `x` that occurs most often, ignoring `NULL`s. |
| [`product`](#product) | Multiplies all non-`NULL` values of `arg` together and returns the result as a `DOUBLE`. |
| [`quantile_cont`](#quantile_cont) | The `quantile` of `x` (a fraction from 0 to 1), interpolated linearly between the two nearest input values. |
| [`quantile_disc`](#quantile_disc) | The exact `quantile` of `x` (a fraction from 0 to 1), taken as an actual input value without interpolation. |
| [`regr_avgx`](#regr_avgx) | The mean of `x` over the rows where both `y` and `x` are non-`NULL`. |
| [`regr_avgy`](#regr_avgy) | The mean of `y` over the rows where both `y` and `x` are non-`NULL`. |
| [`regr_count`](#regr_count) | How many rows have both `y` and `x` non-`NULL`. |
| [`regr_intercept`](#regr_intercept) | The point where the least-squares line fitted to (`x`, `y`) crosses the y axis, using only rows where both are non-`NULL`. |
| [`regr_r2`](#regr_r2) | The coefficient of determination (R squared) of the least-squares line fitted to (`x`, `y`), using only rows where both are non-`NULL`. |
| [`regr_slope`](#regr_slope) | The slope of the least-squares line fitted to (`x`, `y`), using only rows where both are non-`NULL`. |
| [`regr_sxx`](#regr_sxx) |  |
| [`regr_sxy`](#regr_sxy) | The sum of products of the deviations of `x` and `y` from their means, over rows where both are non-`NULL` (`regr_count` times `covar_pop`). |
| [`regr_syy`](#regr_syy) |  |
| [`reservoir_quantile`](#reservoir_quantile) | Estimates the `quantile` of `x` from a reservoir sample of the input. |
| [`sem`](#sem) | The standard error of the mean of `x`: the population standard deviation divided by the square root of the number of values. |
| [`skewness`](#skewness) | The sample skewness of `x`: how lopsided the distribution is around its mean. |
| [`stddev_pop`](#stddev_pop) | The population standard deviation of `x`, i.e. |
| [`stddev_samp`](#stddev_samp) | The sample standard deviation of `x` (the square root of `var_samp(x)`). |
| [`string_agg`](#string_agg) | Joins the non-`NULL` strings of `str` into one `VARCHAR`, putting `arg` between them; the separator defaults to a comma. |
| [`sum`](#sum) | Adds up the non-`NULL` values of `arg`. |
| [`sum_no_overflow`](#sum_no_overflow) | Internal. |
| [`var_pop`](#var_pop) | The population variance of `x`: the mean squared distance from the mean. |
| [`var_samp`](#var_samp) | The sample variance of `x`, dividing the summed squared deviations by the count minus one. |
| [`variant_group_object`](#variant_group_object) | Builds one `VARIANT` object from the group, using each row's `key` as a field name and its `VARIANT` `value` as the field's value. |
| [`weighted_avg`](#weighted_avg) | Calculates the average of `value` weighted by `weight`: `sum(value * weight)` divided by the sum of the weights of the rows where `value` is not NULL. |

## any_value

```text
any_value(arg ANY) → ANY
```

Picks a value of `arg` from the group, skipping `NULL`s: the first non-`NULL` value in input order, or in the order given by an `ORDER BY` inside the call.

## approx_count_distinct

```text
approx_count_distinct(any ANY) → BIGINT
```

Estimates how many distinct non-`NULL` values the input has, using a HyperLogLog sketch. Fast and memory-light, but not exact on large inputs.

```sql
SELECT approx_count_distinct(color)
FROM (VALUES ('red'), ('blue'), ('red'), ('green'), (NULL)) t(color);
```

```text
3
```

## approx_quantile

```text
approx_quantile(x ANY, pos ANY) → ANY
```

Estimates the `pos` quantile of `x` with a T-Digest sketch; `pos` is between 0 and 1. A `LIST` of positions gives a `LIST` of estimates.

```sql
SELECT approx_quantile(x, 0.9), approx_quantile(x, [0.1, 0.5])
FROM range(1, 201) t(x);
```

```text
180|[21, 100]
```

## approx_top_k

```text
approx_top_k(val ANY, k ANY) → ANY
```

Returns a `LIST` of the `k` values of `val` that appear most often, most frequent first. The counts are estimated, so on large inputs the list may be approximate.

```sql
SELECT approx_top_k(lang, 2)
FROM (VALUES ('go'), ('rust'), ('go'), ('c'), ('rust'), ('go')) t(lang);
```

```text
[go, rust]
```

## arg_max

```text
arg_max(arg ANY, val ANY) → ANY
arg_max(arg ANY, val ANY, N ANY) → ANY
```

Returns `arg` from the row where `val` is largest. Rows where `val` is `NULL` are skipped, and so, in the two-argument form, are rows where `arg` is `NULL`; with `N`, a `NULL` `arg` is kept in the list. With `N`, returns a `LIST` of `arg` from the `N` rows with the largest `val`, biggest first.

Also: `argmax`, `max_by`.

```sql
SELECT arg_max(city, pop), arg_max(city, pop, 2)
FROM (VALUES ('Oslo', 709), ('Bergen', 291), ('Trondheim', 212)) c(city, pop);
```

```text
Oslo|[Oslo, Bergen]
```

## arg_max_null

```text
arg_max_null(arg ANY, val ANY) → ANY
```

Returns `arg` from the row where `val` is largest. Unlike `arg_max`, a `NULL` `arg` on that row is returned as `NULL` rather than skipped.

```sql
SELECT arg_max_null(tag, hits)
FROM (VALUES ('home', 40), (NULL, 95), ('faq', 12)) pages(tag, hits);
```

```text
NULL
```

## arg_max_nulls_last

```text
arg_max_nulls_last(arg ANY, val ANY) → ANY
arg_max_nulls_last(arg ANY, val ANY, N ANY) → ANY
```

Returns `arg` from the row with the largest `val`, keeping rows whose `arg` is `NULL` and sorting `NULL` values of `val` after all others. With `N`, returns a `LIST` of `arg` from the `N` highest rows in that order.

```sql
SELECT arg_max_nulls_last(item, rank, 3)
FROM (VALUES ('tea', 2), ('jam', NULL), (NULL, 1), ('oats', 3)) t(item, rank);
```

```text
[oats, tea, NULL]
```

## arg_min

```text
arg_min(arg ANY, val ANY) → ANY
arg_min(arg ANY, val ANY, N ANY) → ANY
```

Returns `arg` from the row where `val` is smallest. Rows where `val` is `NULL` are skipped, and so, in the two-argument form, are rows where `arg` is `NULL`; with `N`, a `NULL` `arg` is kept in the list. With `N`, returns a `LIST` of `arg` from the `N` rows with the smallest `val`, in ascending order of `val`.

Also: `argmin`, `min_by`.

```sql
SELECT arg_min(runner, seconds), arg_min(runner, seconds, 2)
FROM (VALUES ('Ana', 251), ('Ben', 238), ('Cy', 262)) race(runner, seconds);
```

```text
Ben|[Ben, Ana]
```

## arg_min_null

```text
arg_min_null(arg ANY, val ANY) → ANY
```

Returns `arg` from the row where `val` is smallest. Unlike `arg_min`, a `NULL` `arg` on that row is returned as `NULL` rather than skipped.

```sql
SELECT arg_min_null(note, qty)
FROM (VALUES ('restock', 2), (NULL, 0), ('ok', 9)) inv(note, qty);
```

```text
NULL
```

## arg_min_nulls_last

```text
arg_min_nulls_last(arg ANY, val ANY) → ANY
arg_min_nulls_last(arg ANY, val ANY, N ANY) → ANY
```

Returns `arg` from the row with the smallest `val`, keeping rows whose `arg` is `NULL` and sorting `NULL` values of `val` after all others. With `N`, returns a `LIST` of `arg` from the `N` lowest rows in that order.

```sql
SELECT arg_min_nulls_last(item, rank, 3)
FROM (VALUES ('tea', 2), ('jam', NULL), (NULL, 1), ('oats', 3)) t(item, rank);
```

```text
[NULL, tea, oats]
```

## avg

```text
avg(x DECIMAL) → DOUBLE
avg(x SMALLINT) → DOUBLE
avg(x INTEGER) → DOUBLE
avg(x BIGINT) → DOUBLE
avg(x HUGEINT) → DOUBLE
avg(x DOUBLE) → DOUBLE
avg(x INTERVAL) → INTERVAL
avg(x TIMESTAMP) → TIMESTAMP
avg(x TIMESTAMP WITH TIME ZONE) → TIMESTAMP WITH TIME ZONE
avg(x TIMESTAMP_NS) → TIMESTAMP_NS
avg(x TIMESTAMPTZ_NS) → TIMESTAMPTZ_NS
avg(x TIME) → TIME
avg(x TIME WITH TIME ZONE) → TIME WITH TIME ZONE
```

The arithmetic mean of the non-`NULL` values of `x`.

Also: `mean`.

```sql
SELECT avg(minutes) FROM (VALUES (25), (40), (NULL), (31)) calls(minutes);
```

```text
32.0
```

## bit_and

```text
bit_and(arg TINYINT) → TINYINT
bit_and(arg SMALLINT) → SMALLINT
bit_and(arg INTEGER) → INTEGER
bit_and(arg BIGINT) → BIGINT
bit_and(arg HUGEINT) → HUGEINT
bit_and(arg UTINYINT) → UTINYINT
bit_and(arg USMALLINT) → USMALLINT
bit_and(arg UINTEGER) → UINTEGER
bit_and(arg UBIGINT) → UBIGINT
bit_and(arg UHUGEINT) → UHUGEINT
bit_and(arg BIT) → BIT
```

Combines all non-`NULL` values of `arg` with bitwise AND, so a bit is set in the result only when it is set in every value.

```sql
SELECT bit_and(flags) FROM (VALUES (7), (5), (13)) t(flags);
```

```text
5
```

## bit_or

```text
bit_or(arg TINYINT) → TINYINT
bit_or(arg SMALLINT) → SMALLINT
bit_or(arg INTEGER) → INTEGER
bit_or(arg BIGINT) → BIGINT
bit_or(arg HUGEINT) → HUGEINT
bit_or(arg UTINYINT) → UTINYINT
bit_or(arg USMALLINT) → USMALLINT
bit_or(arg UINTEGER) → UINTEGER
bit_or(arg UBIGINT) → UBIGINT
bit_or(arg UHUGEINT) → UHUGEINT
bit_or(arg BIT) → BIT
```

Combines all non-`NULL` values of `arg` with bitwise OR, so a bit is set in the result when it is set in any value.

```sql
SELECT bit_or(flags) FROM (VALUES (1), (4), (8)) t(flags);
```

```text
13
```

## bit_xor

```text
bit_xor(arg TINYINT) → TINYINT
bit_xor(arg SMALLINT) → SMALLINT
bit_xor(arg INTEGER) → INTEGER
bit_xor(arg BIGINT) → BIGINT
bit_xor(arg HUGEINT) → HUGEINT
bit_xor(arg UTINYINT) → UTINYINT
bit_xor(arg USMALLINT) → USMALLINT
bit_xor(arg UINTEGER) → UINTEGER
bit_xor(arg UBIGINT) → UBIGINT
bit_xor(arg UHUGEINT) → UHUGEINT
bit_xor(arg BIT) → BIT
```

Combines all non-`NULL` values of `arg` with bitwise exclusive OR.

```sql
SELECT bit_xor(flags) FROM (VALUES (9), (3), (6)) t(flags);
```

```text
12
```

## bitstring_agg

```text
bitstring_agg(arg ANY) → BIT
bitstring_agg(arg ANY, min ANY, max ANY) → BIT
```

Builds a `BIT` string with one bit per possible integer value, setting the bits of the values that occur in `arg`. The range runs from `min` to `max`; without them it is the smallest to the largest value seen.

```sql
SELECT bitstring_agg(day), bitstring_agg(day, 0, 7)
FROM (VALUES (3), (1), (4)) t(day);
```

```text
1011|01011000
```

## bool_and

```text
bool_and(arg BOOLEAN) → BOOLEAN
```

`TRUE` when every non-`NULL` value of `arg` is `TRUE`, `FALSE` when at least one is `FALSE`, and `NULL` when there are no non-`NULL` values.

```sql
SELECT bool_and(passed) FROM (VALUES (true), (true), (false)) tests(passed);
```

```text
false
```

## bool_or

```text
bool_or(arg BOOLEAN) → BOOLEAN
```

`TRUE` when at least one value of `arg` is `TRUE`, `FALSE` when all non-`NULL` values are `FALSE`, and `NULL` when there are no non-`NULL` values.

```sql
SELECT bool_or(late) FROM (VALUES (false), (NULL), (true)) orders(late);
```

```text
true
```

## combine_aggr

```text
combine_aggr(arg ANY) → ANY
combine_aggr(arg ANY, multiplicities BIGINT) → ANY
```

Merges aggregate states (as produced with `EXPORT_STATE`) into one state of the same aggregate. When `multiplicities` is given, each state is counted that many times. Apply `finalize` to the result to get the plain value.

```sql
SELECT finalize(combine_aggr(st))
FROM (
    SELECT sum(x) EXPORT_STATE AS st
    FROM range(4) t(x)
    UNION ALL
    SELECT sum(x) EXPORT_STATE
    FROM range(10, 12) t(x)
) parts;
```

```text
27
```

## corr

```text
corr(y DOUBLE, x DOUBLE) → DOUBLE
```

Pearson's correlation coefficient of `y` and `x`, from -1 to 1, computed over the rows where both are non-`NULL`.

```sql
SELECT corr(sales, ads)
FROM (VALUES (10, 1), (19, 2), (32, 3), (38, 4)) t(sales, ads);
```

```text
0.9912936927967361
```

## count

```text
count(arg ANY) → BIGINT
count() → BIGINT
```

The number of rows in which `arg` is not `NULL`. Use `count(*)` to count every row.

```sql
SELECT count(amount)
FROM (VALUES ('mon', 12), ('tue', NULL), ('wed', 30)) sales(day, amount);
```

```text
2
```

## count_if

```text
count_if(arg BOOLEAN) → HUGEINT
```

The number of rows where the `BOOLEAN` `arg` is `TRUE`; `FALSE` and `NULL` are not counted.

Also: `countif`.

```sql
SELECT count_if(amount > 100)
FROM (VALUES (40), (150), (220), (NULL)) t(amount);
```

```text
2
```

## count_star

```text
count_star() → BIGINT
```


## covar_pop

```text
covar_pop(y DOUBLE, x DOUBLE) → DOUBLE
```

The population covariance of `y` and `x` (divides by the number of pairs). Rows where either value is `NULL` are skipped.

```sql
SELECT covar_pop(y, x) FROM (VALUES (1, 4), (3, 5), (5, 9)) t(x, y);
```

```text
3.3333333333333335
```

## covar_samp

```text
covar_samp(y DOUBLE, x DOUBLE) → DOUBLE
```

The sample covariance of `y` and `x` (divides by the number of pairs minus one). Rows where either value is `NULL` are skipped.

```sql
SELECT covar_samp(y, x) FROM (VALUES (1, 4), (3, 5), (5, 9)) t(x, y);
```

```text
5.0
```

## decimal_average

```text
decimal_average(arg DECIMAL) → DECIMAL
```

Averages a `DECIMAL` input exactly, with integer arithmetic, rounding half to even. The result keeps the input's width and scale.

```sql
SELECT decimal_average(price)
FROM (VALUES (4.25::DECIMAL(10,2)), (3.50), (2.00)) p(price);
```

```text
3.25
```

## entropy

```text
entropy(x ANY) → DOUBLE
```

The Shannon entropy, in bits (log base 2), of how often each distinct value of `x` occurs.

## favg

```text
favg(x DOUBLE) → DOUBLE
```

The mean of `x`, summed with Kahan compensated summation so that rounding errors in floating-point input do not build up.

```sql
SELECT favg(r) FROM (VALUES (1.25::DOUBLE), (2.5), (3.75)) t(r);
```

```text
2.5
```

## first

```text
first(arg ANY) → ANY
```

Returns `arg` from the first row of the group, even when that value is `NULL`. Which row is first depends on the input order, so add `ORDER BY` inside the call for a stable result.

Also: `arbitrary`.

```sql
SELECT first(city ORDER BY visited)
FROM (
    VALUES (DATE '2024-03-02', 'Lyon'), (DATE '2024-01-15', 'Porto')
) trips(visited, city);
```

```text
Porto
```

## geomean

```text
geomean(x DOUBLE) → DOUBLE
geomean(x)
```

Calculates the geometric mean of the values in `x`: the n-th root of their product.

Also: `geometric_mean`.

```sql
SELECT geomean(x) FROM (VALUES (1), (4)) t(x);
```

```text,no-check
2.0
```

```sql
SELECT geometric_mean(x) FROM (VALUES (2), (8)) t(x);
```

```text,no-check
4.0
```

## histogram

```text
histogram(arg ANY) → ANY
histogram(arg ANY, bins ANY) → ANY
```

Counts how often each value of `arg` occurs and returns a `MAP` from value to count. With a `LIST` of `bins`, each value is counted in the first bin boundary that is greater than or equal to it, and values above the last boundary go to an extra bucket keyed by the type's maximum.

```sql
SELECT histogram(grade) FROM (VALUES ('B'), ('A'), ('B'), ('C')) t(grade);
```

```text
{A=1, B=2, C=1}
```

## histogram_exact

```text
histogram_exact(arg ANY, bins ANY) → ANY
```

Counts the values of `arg` that equal each entry of `bins` and returns a `MAP` from bin to count. Values matching no bin are counted in an extra bucket keyed by the type's maximum value.

```sql
SELECT histogram_exact(code, [200, 404])
FROM (VALUES (200), (404), (200), (500)) t(code);
```

```text
{200=2, 404=1, 2147483647=1}
```

## kahan_sum

```text
kahan_sum(arg DOUBLE) → DOUBLE
```

The sum of `arg` as a `DOUBLE`, computed with Kahan compensated summation to limit floating-point rounding error.

Also: `fsum`, `sumkahan`.

```sql
SELECT kahan_sum(r) FROM (VALUES (0.1::DOUBLE), (0.7), (0.2)) t(r);
```

```text
1.0
```

## kurtosis

```text
kurtosis(x DOUBLE) → DOUBLE
```

The sample excess kurtosis of `x` (Fisher's definition, so a normal distribution gives 0), with a correction for sample size. Needs at least four values, otherwise `NULL`.

## kurtosis_pop

```text
kurtosis_pop(x DOUBLE) → DOUBLE
```

The population excess kurtosis of `x` (Fisher's definition, normal distribution = 0), with no sample-size correction.

## last

```text
last(arg ANY) → ANY
```

Returns `arg` from the last row of the group, `NULL` included. The row order is not fixed unless the call has its own `ORDER BY`.

```sql
SELECT last(status ORDER BY step)
FROM (VALUES (1, 'queued'), (2, 'running'), (3, 'done')) jobs(step, status);
```

```text
done
```

## list

```text
list(arg ANY) → ANY
```

Gathers every value of `arg`, `NULL`s included, into a `LIST`. Add `ORDER BY` inside the call to fix the order.

Also: `array_agg`.

```sql
SELECT list(fruit ORDER BY fruit)
FROM (VALUES ('plum'), ('fig'), ('pear')) t(fruit);
```

```text
[fig, pear, plum]
```

## lttb

```text
lttb(x FLOAT, y FLOAT, n BIGINT) → STRUCT(x FLOAT, y FLOAT)[]
lttb(x FLOAT, y DOUBLE, n BIGINT) → STRUCT(x FLOAT, y DOUBLE)[]
lttb(x DOUBLE, y FLOAT, n BIGINT) → STRUCT(x DOUBLE, y FLOAT)[]
lttb(x DOUBLE, y DOUBLE, n BIGINT) → STRUCT(x DOUBLE, y DOUBLE)[]
lttb(x TIMESTAMP, y FLOAT, n BIGINT) → STRUCT(x TIMESTAMP, y FLOAT)[]
lttb(x TIMESTAMP, y DOUBLE, n BIGINT) → STRUCT(x TIMESTAMP, y DOUBLE)[]
lttb(x TIMESTAMP_S, y FLOAT, n BIGINT) → STRUCT(x TIMESTAMP_S, y FLOAT)[]
lttb(x TIMESTAMP_S, y DOUBLE, n BIGINT) → STRUCT(x TIMESTAMP_S, y DOUBLE)[]
lttb(x TIMESTAMP_MS, y FLOAT, n BIGINT) → STRUCT(x TIMESTAMP_MS, y FLOAT)[]
lttb(x TIMESTAMP_MS, y DOUBLE, n BIGINT) → STRUCT(x TIMESTAMP_MS, y DOUBLE)[]
lttb(x TIMESTAMP_NS, y FLOAT, n BIGINT) → STRUCT(x TIMESTAMP_NS, y FLOAT)[]
lttb(x TIMESTAMP_NS, y DOUBLE, n BIGINT) → STRUCT(x TIMESTAMP_NS, y DOUBLE)[]
lttb(x TIMESTAMP WITH TIME ZONE, y FLOAT, n BIGINT) → STRUCT(x TIMESTAMP WITH TIME ZONE, y FLOAT)[]
lttb(x TIMESTAMP WITH TIME ZONE, y DOUBLE, n BIGINT) → STRUCT(x TIMESTAMP WITH TIME ZONE, y DOUBLE)[]
lttb(x TIMESTAMPTZ_NS, y FLOAT, n BIGINT) → STRUCT(x TIMESTAMPTZ_NS, y FLOAT)[]
lttb(x TIMESTAMPTZ_NS, y DOUBLE, n BIGINT) → STRUCT(x TIMESTAMPTZ_NS, y DOUBLE)[]
```

Reduces a series of (`x`, `y`) points to at most `n` points that keep its visual shape, using the Largest-Triangle-Three-Buckets method. The input must be sorted by `x` (`ORDER BY x` inside the call); the result is a `LIST` of `STRUCT(x, y)`.

```sql
SELECT lttb(t, v, 3 ORDER BY t)
FROM (VALUES (1, 2.0), (2, 6.0), (3, 1.0), (4, 9.0), (5, 4.0)) s(t, v);
```

```text
[{'x': 1.0, 'y': 2.0}, {'x': 4.0, 'y': 9.0}, {'x': 5.0, 'y': 4.0}]
```

## mad

```text
mad(x DOUBLE) → DOUBLE
mad(x DATE) → INTERVAL
mad(x TIMESTAMP) → INTERVAL
mad(x TIME) → INTERVAL
mad(x TIMESTAMP WITH TIME ZONE) → INTERVAL
mad(x TIME WITH TIME ZONE) → INTERVAL
```

The median absolute deviation of `x`: the median of each value's distance from the median. `NULL`s are skipped; for dates and times the result is an `INTERVAL`.

```sql
SELECT mad(load) FROM (VALUES (3), (5), (6), (8), (40)) t(load);
```

```text
2.0
```

## max

```text
max(arg ANY) → ANY
max(arg ANY, n BIGINT) → ANY
```

The largest value of `arg` in the group, ignoring `NULL`s. With `n`, returns a `LIST` of the `n` largest values, biggest first.

```sql
SELECT max(score), max(score, 2)
FROM (VALUES (64), (91), (NULL), (78)) r(score);
```

```text
91|[91, 78]
```

## median

```text
median(x ANY) → ANY
```

The middle value of `x`, ignoring `NULL`s. With an even count, numeric and temporal values give the midpoint of the two middle values; other types give the lower of the two.

```sql
SELECT median(age) FROM (VALUES (31), (24), (57), (40)) t(age);
```

```text
35.5
```

## min

```text
min(arg ANY) → ANY
min(arg ANY, n BIGINT) → ANY
```

The smallest value of `arg` in the group, ignoring `NULL`s. With `n`, returns a `LIST` of the `n` smallest values in ascending order.

```sql
SELECT min(temp), min(temp, 2)
FROM (VALUES (18.5), (11.0), (NULL), (23.2)) w(temp);
```

```text
11.0|[11.0, 18.5]
```

## mode

```text
mode(x ANY) → ANY
```

The value of `x` that occurs most often, ignoring `NULL`s.

## product

```text
product(arg DOUBLE) → DOUBLE
```

Multiplies all non-`NULL` values of `arg` together and returns the result as a `DOUBLE`.

```sql
SELECT product(f) FROM (VALUES (1.5), (4), (NULL), (2)) t(f);
```

```text
12.0
```

## quantile_cont

```text
quantile_cont(x ANY) → ANY
quantile_cont(x ANY, quantile ANY) → ANY
```

The `quantile` of `x` (a fraction from 0 to 1), interpolated linearly between the two nearest input values. Pass a `LIST` of fractions to get a `LIST` of results.

```sql
SELECT quantile_cont(wait, 0.75), quantile_cont(wait, [0.25, 0.5])
FROM (VALUES (4), (9), (2), (15)) t(wait);
```

```text
10.5|[3.5, 6.5]
```

## quantile_disc

```text
quantile_disc(x ANY) → ANY
quantile_disc(x ANY, quantile ANY) → ANY
```

The exact `quantile` of `x` (a fraction from 0 to 1), taken as an actual input value without interpolation. Pass a `LIST` of fractions to get a `LIST` of results.

Also: `quantile`.

```sql
SELECT quantile_disc(wait, 0.75), quantile_disc(wait, [0.2, 0.8])
FROM (VALUES (4), (9), (2), (15), (7)) t(wait);
```

```text
9|[2, 9]
```

## regr_avgx

```text
regr_avgx(y DOUBLE, x DOUBLE) → DOUBLE
```

The mean of `x` over the rows where both `y` and `x` are non-`NULL`.

## regr_avgy

```text
regr_avgy(y DOUBLE, x DOUBLE) → DOUBLE
```

The mean of `y` over the rows where both `y` and `x` are non-`NULL`.

## regr_count

```text
regr_count(y DOUBLE, x DOUBLE) → UINTEGER
```

How many rows have both `y` and `x` non-`NULL`.

```sql
SELECT regr_count(y, x)
FROM (VALUES (1, 10), (2, NULL), (NULL, 30), (4, 40)) t(x, y);
```

```text
2
```

## regr_intercept

```text
regr_intercept(y DOUBLE, x DOUBLE) → DOUBLE
```

The point where the least-squares line fitted to (`x`, `y`) crosses the y axis, using only rows where both are non-`NULL`.

```sql
SELECT regr_intercept(y, x)
FROM (VALUES (0, 3), (1, 5), (2, 7), (3, 9)) t(x, y);
```

```text
3.0
```

## regr_r2

```text
regr_r2(y DOUBLE, x DOUBLE) → DOUBLE
```

The coefficient of determination (R squared) of the least-squares line fitted to (`x`, `y`), using only rows where both are non-`NULL`.

## regr_slope

```text
regr_slope(y DOUBLE, x DOUBLE) → DOUBLE
```

The slope of the least-squares line fitted to (`x`, `y`), using only rows where both are non-`NULL`.

```sql
SELECT regr_slope(y, x) FROM (VALUES (0, 3), (1, 5), (2, 7), (3, 9)) t(x, y);
```

```text
2.0
```

## regr_sxx

```text
regr_sxx(y DOUBLE, x DOUBLE) → DOUBLE
```


```sql
SELECT regr_sxx(y, x) FROM (VALUES (1, 2), (3, 7), (5, 9)) t(x, y);
```

```text
8.0
```

## regr_sxy

```text
regr_sxy(y DOUBLE, x DOUBLE) → DOUBLE
```

The sum of products of the deviations of `x` and `y` from their means, over rows where both are non-`NULL` (`regr_count` times `covar_pop`).

```sql
SELECT regr_sxy(y, x) FROM (VALUES (1, 2), (3, 7), (5, 9)) t(x, y);
```

```text
14.0
```

## regr_syy

```text
regr_syy(y DOUBLE, x DOUBLE) → DOUBLE
```


```sql
SELECT regr_syy(y, x) FROM (VALUES (1, 2), (3, 7), (5, 9)) t(x, y);
```

```text
26.0
```

## reservoir_quantile

```text
reservoir_quantile(x ANY, quantile ANY) → ANY
```

Estimates the `quantile` of `x` from a reservoir sample of the input. `sample_size` sets how many values are kept (8192 when omitted); inputs smaller than that give an exact answer.

```sql
SELECT reservoir_quantile(x, 0.25, 500) FROM range(21) t(x);
```

```text
5
```

## sem

```text
sem(x DOUBLE) → DOUBLE
```

The standard error of the mean of `x`: the population standard deviation divided by the square root of the number of values.

## skewness

```text
skewness(x DOUBLE) → DOUBLE
```

The sample skewness of `x`: how lopsided the distribution is around its mean. Needs at least three values, otherwise `NULL`.

```sql
SELECT skewness(ms) FROM (VALUES (12), (14), (13), (15), (48)) t(ms);
```

```text
2.2069207864557687
```

## stddev_pop

```text
stddev_pop(x DOUBLE) → DOUBLE
```

The population standard deviation of `x`, i.e. the square root of `var_pop(x)`.

```sql
SELECT stddev_pop(h) FROM (VALUES (170), (180), (175), (165)) people(h);
```

```text
5.5901699437494745
```

## stddev_samp

```text
stddev_samp(x DOUBLE) → DOUBLE
```

The sample standard deviation of `x` (the square root of `var_samp(x)`). `NULL` when there are fewer than two values.

Also: `stddev`.

```sql
SELECT stddev_samp(h) FROM (VALUES (170), (180), (175), (165)) people(h);
```

```text
6.454972243679028
```

## string_agg

```text
string_agg(str ANY) → VARCHAR
string_agg(str ANY, arg VARCHAR) → VARCHAR
```

Joins the non-`NULL` strings of `str` into one `VARCHAR`, putting `arg` between them; the separator defaults to a comma. Add `ORDER BY` inside the call to fix the order.

Also: `group_concat`, `listagg`.

```sql
SELECT string_agg(tag, '; ' ORDER BY tag)
FROM (VALUES ('sql'), ('rust'), (NULL), ('db')) t(tag);
```

```text
db; rust; sql
```

## sum

```text
sum(arg DECIMAL) → DECIMAL
sum(arg BOOLEAN) → HUGEINT
sum(arg SMALLINT) → HUGEINT
sum(arg INTEGER) → HUGEINT
sum(arg BIGINT) → HUGEINT
sum(arg HUGEINT) → HUGEINT
sum(arg DOUBLE) → DOUBLE
sum(arg BIGNUM) → BIGNUM
```

Adds up the non-`NULL` values of `arg`. Returns `NULL` when there are none.

```sql
SELECT sum(qty) FROM (VALUES (3), (NULL), (8), (5)) t(qty);
```

```text
16
```

## sum_no_overflow

```text
sum_no_overflow(arg INTEGER) → HUGEINT
sum_no_overflow(arg BIGINT) → HUGEINT
sum_no_overflow(arg DECIMAL) → DECIMAL
```

Internal. A sum of `arg` used by the optimizer where the result is known to fit, so overflow is not checked.

```sql
SELECT sum_no_overflow(qty) FROM (VALUES (3), (8), (5)) t(qty);
```

```text
16
```

## var_pop

```text
var_pop(x DOUBLE) → DOUBLE
```

The population variance of `x`: the mean squared distance from the mean.

## var_samp

```text
var_samp(x DOUBLE) → DOUBLE
```

The sample variance of `x`, dividing the summed squared deviations by the count minus one. `NULL` when there are fewer than two values.

Also: `variance`.

```sql
SELECT var_samp(h) FROM (VALUES (170), (180), (175), (165)) people(h);
```

```text
41.666666666666664
```

## variant_group_object

```text
variant_group_object(key VARCHAR, value VARIANT) → VARIANT
```

Builds one `VARIANT` object from the group, using each row's `key` as a field name and its `VARIANT` `value` as the field's value.

```sql
SELECT variant_group_object(k, v::VARIANT)
FROM (VALUES ('lang', 'en'), ('tz', 'UTC')) t(k, v);
```

```text
{'lang': en, 'tz': UTC}
```

## weighted_avg

```text
weighted_avg(value, weight)
```

Calculates the average of `value` weighted by `weight`: `sum(value * weight)` divided by the sum of the weights of the rows where `value` is not NULL.

Also: `wavg`.

```sql
SELECT weighted_avg(v, w) FROM (VALUES (10, 1), (20, 3)) t(v, w);
```

```text,no-check
17.5
```

```sql
SELECT wavg(v, w) FROM (VALUES (10, 1), (NULL, 3)) t(v, w);
```

```text,no-check
10.0
```
