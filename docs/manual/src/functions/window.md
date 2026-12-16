# Window functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions that only run in a window (`OVER (...)`). The result of each example is shown under it.

| Function | Description |
|---|---|
| [`cume_dist`](#cume_dist) | The fraction of rows in the partition that come before the current row or tie with it in the window order. |
| [`dense_rank`](#dense_rank) | The position of the current row in its partition by the window's `ORDER BY`, where tied rows share a rank and no ranks are skipped (1, 2, 2, 3). |
| [`fill`](#fill) | Replaces `NULL` values of `expr` by linear interpolation between the nearest non-`NULL` values, using the window's `ORDER BY` value as the x axis. |
| [`first_value`](#first_value) | The value of `expr` on the first row of the window frame. |
| [`lag`](#lag) | The value of `col` from the row `offset` rows before the current one in the partition (1 by default). |
| [`last_value`](#last_value) | The value of `expr` on the last row of the window frame; with `IGNORE NULLS`, the last non-`NULL` one. |
| [`lead`](#lead) | The value of `col` from the row `offset` rows after the current one in the partition (1 by default). |
| [`match_recognize`](#match_recognize) | Internal window function behind the `MATCH_RECOGNIZE` clause, which finds runs of rows that fit a row pattern. |
| [`nth_value`](#nth_value) | The value of `expr` on the `n`th row of the window frame (counting from 1), or `NULL` if the frame has fewer rows. |
| [`ntile`](#ntile) | Splits the ordered rows of each partition into `num_buckets` groups of nearly equal size and returns the group number of the current row, starting at 1; earlier groups get the extra rows. |
| [`percent_rank`](#percent_rank) | The rank of the current row scaled to a fraction: (`rank` - 1) / (partition rows - 1), from 0 to 1. |
| [`rank`](#rank) | The position of the current row in its partition by the window's `ORDER BY`, where tied rows share a rank and the following rank is skipped (1, 2, 2, 4). |
| [`row_number`](#row_number) | Numbers the rows of each partition 1, 2, 3, ... |

## cume_dist

```text
cume_dist() → DOUBLE
```

The fraction of rows in the partition that come before the current row or tie with it in the window order.

```sql
SELECT player, cume_dist() OVER (ORDER BY pts) AS cd
FROM (
    VALUES ('Kim', 30), ('Lee', 25), ('Max', 22), ('Ola', 18), ('Pat', 25)
) t(player, pts)
ORDER BY cd, player;
```

```text
Ola|0.2
Max|0.4
Lee|0.8
Pat|0.8
Kim|1.0
```

## dense_rank

```text
dense_rank() → BIGINT
```

The position of the current row in its partition by the window's `ORDER BY`, where tied rows share a rank and no ranks are skipped (1, 2, 2, 3).

Also: `rank_dense`.

```sql
SELECT player, dense_rank() OVER (ORDER BY pts DESC) AS r
FROM (VALUES ('Kim', 30), ('Lee', 25), ('Max', 30), ('Ola', 18)) t(player, pts)
ORDER BY r, player;
```

```text
Kim|1
Max|1
Lee|2
Ola|3
```

## fill

```text
fill(expr ANY) → ANY
```

Replaces `NULL` values of `expr` by linear interpolation between the nearest non-`NULL` values, using the window's `ORDER BY` value as the x axis. Gaps at either end are extrapolated from the two nearest values, or copied when only one value is known.

```sql
SELECT hour, fill(temp) OVER (ORDER BY hour) AS temp
FROM (VALUES (0, 10.0), (1, NULL), (2, NULL), (3, 16.0)) t(hour, temp)
ORDER BY hour;
```

```text
0|10.0
1|12.0
2|14.0
3|16.0
```

## first_value

```text
first_value(expr ANY) → ANY
```

The value of `expr` on the first row of the window frame. With `IGNORE NULLS` it takes the first non-`NULL` value instead.

```sql
SELECT d, first_value(reading IGNORE NULLS) OVER (ORDER BY d) AS first_seen
FROM (VALUES (1, NULL), (2, 7.5), (3, 8.1)) t(d, reading)
ORDER BY d;
```

```text
1|NULL
2|7.5
3|7.5
```

## lag

```text
lag(col T, offset BIGINT, default ANY) → T
```

The value of `col` from the row `offset` rows before the current one in the partition (1 by default). When there is no such row it returns `default`, or `NULL`. With `IGNORE NULLS`, rows where `col` is `NULL` are not counted.

```sql
SELECT month, sales, lag(sales, 1, 0) OVER (ORDER BY month) AS prev_sales
FROM (VALUES (1, 120), (2, 135), (3, 128)) t(month, sales)
ORDER BY month;
```

```text
1|120|0
2|135|120
3|128|135
```

## last_value

```text
last_value(expr ANY) → ANY
```

The value of `expr` on the last row of the window frame; with `IGNORE NULLS`, the last non-`NULL` one. With the default frame that ends at the current row, this is usually the current row's value.

```sql
SELECT d,
       last_value(reading) OVER (
           ORDER BY d ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
       ) AS final
FROM (VALUES (1, 6.2), (2, 7.5), (3, 8.1)) t(d, reading)
ORDER BY d;
```

```text
1|8.1
2|8.1
3|8.1
```

## lead

```text
lead(col T, offset BIGINT, default ANY) → T
```

The value of `col` from the row `offset` rows after the current one in the partition (1 by default). When there is no such row it returns `default`, or `NULL`. With `IGNORE NULLS`, rows where `col` is `NULL` are not counted.

```sql
SELECT month, sales, lead(sales) OVER (ORDER BY month) AS next_sales
FROM (VALUES (1, 120), (2, 135), (3, 128)) t(month, sales)
ORDER BY month;
```

```text
1|120|135
2|135|128
3|128|NULL
```

## match_recognize

```text
match_recognize(columns ANY) → STRUCT(classifier VARCHAR, match_number UBIGINT, is_match_start BOOLEAN, is_match_end BOOLEAN, match_start UBIGINT, match_end UBIGINT, is_excluded BOOLEAN, is_empty BOOLEAN, row_index UBIGINT)[]
```

Internal window function behind the `MATCH_RECOGNIZE` clause, which finds runs of rows that fit a row pattern. Use the clause rather than calling this directly.

```sql
SELECT *
FROM (VALUES (1, 20), (2, 18), (3, 15), (4, 21)) t(day, price)
MATCH_RECOGNIZE (
    ORDER BY day
    MEASURES FIRST(A.price) AS top, LAST(D.price) AS bottom
    ONE ROW PER MATCH
    PATTERN (A D+)
    DEFINE D AS D.price < PREV(D.price)
);
```

```text
20|15
```

## nth_value

```text
nth_value(expr ANY, n BIGINT) → ANY
```

The value of `expr` on the `n`th row of the window frame (counting from 1), or `NULL` if the frame has fewer rows. With `IGNORE NULLS`, only non-`NULL` values are counted.

```sql
SELECT lap, nth_value(secs, 2) OVER (ORDER BY lap) AS second_lap
FROM (VALUES (1, 61), (2, 58), (3, 60)) t(lap, secs)
ORDER BY lap;
```

```text
1|NULL
2|58
3|58
```

## ntile

```text
ntile(num_buckets BIGINT) → BIGINT
```

Splits the ordered rows of each partition into `num_buckets` groups of nearly equal size and returns the group number of the current row, starting at 1; earlier groups get the extra rows.

```sql
SELECT x, ntile(3) OVER (ORDER BY x) AS bucket FROM range(1, 8) t(x) ORDER BY x;
```

```text
1|1
2|1
3|1
4|2
5|2
6|3
7|3
```

## percent_rank

```text
percent_rank() → DOUBLE
```

The rank of the current row scaled to a fraction: (`rank` - 1) / (partition rows - 1), from 0 to 1.

```sql
SELECT player, percent_rank() OVER (ORDER BY pts) AS pr
FROM (
    VALUES ('Kim', 30), ('Lee', 25), ('Max', 22), ('Ola', 18), ('Pat', 25)
) t(player, pts)
ORDER BY pr, player;
```

```text
Ola|0.0
Max|0.25
Lee|0.5
Pat|0.5
Kim|1.0
```

## rank

```text
rank() → BIGINT
```

The position of the current row in its partition by the window's `ORDER BY`, where tied rows share a rank and the following rank is skipped (1, 2, 2, 4).

```sql
SELECT player, rank() OVER (ORDER BY pts DESC) AS r
FROM (VALUES ('Kim', 30), ('Lee', 25), ('Max', 30), ('Ola', 18)) t(player, pts)
ORDER BY r, player;
```

```text
Kim|1
Max|1
Lee|3
Ola|4
```

## row_number

```text
row_number() → BIGINT
```

Numbers the rows of each partition 1, 2, 3, ... in window order; ties get different numbers.

```sql
SELECT dept, name, row_number() OVER (PARTITION BY dept ORDER BY name) AS n
FROM (
    VALUES ('ops', 'Raj'), ('dev', 'Ivy'), ('ops', 'Amy'), ('dev', 'Bo')
) t(dept, name)
ORDER BY dept, n;
```

```text
dev|Bo|1
dev|Ivy|2
ops|Amy|1
ops|Raj|2
```
