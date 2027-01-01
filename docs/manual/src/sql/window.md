# Window functions

A window function computes a value for each row from a set of related rows, its window, without merging the
rows into groups as `GROUP BY` does. This page covers the `OVER` clause, window frames, named windows and
`QUALIFY`. The functions themselves are listed in the [window function reference](../functions/window.md),
and every [aggregate function](../functions/aggregate.md) can be used as a window function too.

To find runs of rows that follow a pattern, such as a price that falls and then rises, see
[MATCH_RECOGNIZE](match-recognize.md).

The examples use daily sales of two regions:

```sql
CREATE TABLE sales (region VARCHAR, day INTEGER, amount INTEGER);
INSERT INTO sales VALUES
    ('east', 1, 10), ('east', 2, 20), ('east', 3, 20), ('east', 4, 40),
    ('west', 1, 5),  ('west', 2, NULL), ('west', 3, 15);
```

## OVER

A function call followed by `OVER (...)` is a window function. Inside the parentheses:

```sql,no-run
function(args) OVER (
    [PARTITION BY expr, ...]
    [ORDER BY expr [ASC | DESC] [NULLS FIRST | NULLS LAST], ...]
    [frame]
)
```

`PARTITION BY` splits the rows into groups; the window of a row never goes outside its partition. Without
it, all rows are one partition. `sum` over the whole partition gives each row its region's total:

```sql
SELECT region, day, amount,
       sum(amount) OVER (PARTITION BY region) AS region_total
FROM sales
ORDER BY region, day;
```

```text
┌─────────┬───────┬────────┬──────────────┐
│ region  │  day  │ amount │ region_total │
│ varchar │ int32 │ int32  │    int128    │
├─────────┼───────┼────────┼──────────────┤
│ east    │     1 │     10 │           90 │
│ east    │     2 │     20 │           90 │
│ east    │     3 │     20 │           90 │
│ east    │     4 │     40 │           90 │
│ west    │     1 │      5 │           20 │
│ west    │     2 │   NULL │           20 │
│ west    │     3 │     15 │           20 │
└─────────┴───────┴────────┴──────────────┘
```

`ORDER BY` sorts the rows within each partition. Ranking functions and `lag`/`lead` only make sense with it. For aggregates
it also changes the default frame to "from the start of the partition up to this row", which gives running
totals:

```sql
SELECT region, day, amount,
       sum(amount) OVER (PARTITION BY region ORDER BY day) AS running
FROM sales
ORDER BY region, day;
```

```text
┌─────────┬───────┬────────┬─────────┐
│ region  │  day  │ amount │ running │
│ varchar │ int32 │ int32  │ int128  │
├─────────┼───────┼────────┼─────────┤
│ east    │     1 │     10 │      10 │
│ east    │     2 │     20 │      30 │
│ east    │     3 │     20 │      50 │
│ east    │     4 │     40 │      90 │
│ west    │     1 │      5 │       5 │
│ west    │     2 │   NULL │       5 │
│ west    │     3 │     15 │      20 │
└─────────┴───────┴────────┴─────────┘
```

The `ORDER BY` inside `OVER` does not sort the result. Add an `ORDER BY` to the query for that.

## Frames

The frame is the part of the partition that an aggregate (or `first_value`, `last_value`, `nth_value`)
looks at for the current row:

```sql,no-run
{ROWS | RANGE | GROUPS} frame_start
{ROWS | RANGE | GROUPS} BETWEEN frame_start AND frame_end [EXCLUDE ...]
```

where a frame start or end is one of:

| Bound | Meaning |
|---|---|
| `UNBOUNDED PRECEDING` | The first row of the partition |
| `n PRECEDING` | `n` rows, values or peer groups before the current row |
| `CURRENT ROW` | The current row (for `RANGE` and `GROUPS`: its first or last peer) |
| `n FOLLOWING` | `n` rows, values or peer groups after the current row |
| `UNBOUNDED FOLLOWING` | The last row of the partition |

A frame written with only a start, such as `ROWS 2 PRECEDING`, ends at the current row.

Without a frame, the default is `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW` when there is an
`ORDER BY`, and the whole partition when there is not.

### ROWS

`ROWS` counts rows. A moving average over the day before, the day, and the day after:

```sql
SELECT day, amount,
       avg(amount) OVER (
           ORDER BY day ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING
       ) AS moving_avg
FROM sales
WHERE region = 'east'
ORDER BY day;
```

```text
┌───────┬────────┬────────────────────┐
│  day  │ amount │     moving_avg     │
│ int32 │ int32  │       double       │
├───────┼────────┼────────────────────┤
│     1 │     10 │               15.0 │
│     2 │     20 │ 16.666666666666668 │
│     3 │     20 │ 26.666666666666668 │
│     4 │     40 │               30.0 │
└───────┴────────┴────────────────────┘
```

### RANGE

`RANGE` works on the values of the single `ORDER BY` expression: `10 PRECEDING` means rows whose value is at
most 10 less than the current row's. Rows with equal values (peers) are always in the frame together:

```sql
SELECT day, amount,
       sum(amount) OVER (
           ORDER BY amount RANGE BETWEEN 10 PRECEDING AND CURRENT ROW
       ) AS near_sum
FROM sales
WHERE region = 'east'
ORDER BY day;
```

```text
┌───────┬────────┬──────────┐
│  day  │ amount │ near_sum │
│ int32 │ int32  │  int128  │
├───────┼────────┼──────────┤
│     1 │     10 │       10 │
│     2 │     20 │       50 │
│     3 │     20 │       50 │
│     4 │     40 │       40 │
└───────┴────────┴──────────┘
```

### GROUPS

`GROUPS` counts peer groups: rows with equal `ORDER BY` values form one group. `1 PRECEDING` is the group
before the current row's:

```sql
SELECT day, amount,
       count(*) OVER (
           ORDER BY amount GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW
       ) AS n
FROM sales
WHERE region = 'east'
ORDER BY day;
```

```text
┌───────┬────────┬───────┐
│  day  │ amount │   n   │
│ int32 │ int32  │ int64 │
├───────┼────────┼───────┤
│     1 │     10 │     1 │
│     2 │     20 │     3 │
│     3 │     20 │     3 │
│     4 │     40 │     3 │
└───────┴────────┴───────┘
```

### EXCLUDE

`EXCLUDE` removes rows around the current row from the frame:

| Option | Leaves out |
|---|---|
| `EXCLUDE NO OTHERS` | Nothing (the default) |
| `EXCLUDE CURRENT ROW` | The current row |
| `EXCLUDE GROUP` | The current row and its peers |
| `EXCLUDE TIES` | The current row's peers, but not the row itself |

```sql
SELECT day, amount,
       sum(amount) OVER (
           ORDER BY amount
           ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
           EXCLUDE CURRENT ROW
       ) AS others,
       sum(amount) OVER (
           ORDER BY amount
           ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
           EXCLUDE GROUP
       ) AS not_peers,
       sum(amount) OVER (
           ORDER BY amount
           ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
           EXCLUDE TIES
       ) AS no_ties
FROM sales
WHERE region = 'east'
ORDER BY day;
```

```text
┌───────┬────────┬────────┬───────────┬─────────┐
│  day  │ amount │ others │ not_peers │ no_ties │
│ int32 │ int32  │ int128 │  int128   │ int128  │
├───────┼────────┼────────┼───────────┼─────────┤
│     1 │     10 │     80 │        80 │      90 │
│     2 │     20 │     70 │        50 │      70 │
│     3 │     20 │     70 │        50 │      70 │
│     4 │     40 │     50 │        50 │      90 │
└───────┴────────┴────────┴───────────┴─────────┘
```

## Named windows

The `WINDOW` clause names a window, so several functions can use it with `OVER name`:

```sql
SELECT day, amount, min(amount) OVER w AS lo, max(amount) OVER w AS hi
FROM sales
WHERE region = 'east'
WINDOW w AS (ORDER BY day ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)
ORDER BY day;
```

```text
┌───────┬────────┬───────┬───────┐
│  day  │ amount │  lo   │  hi   │
│ int32 │ int32  │ int32 │ int32 │
├───────┼────────┼───────┼───────┤
│     1 │     10 │    10 │    10 │
│     2 │     20 │    10 │    20 │
│     3 │     20 │    20 │    20 │
│     4 │     40 │    20 │    40 │
└───────┴────────┴───────┴───────┘
```

A window can build on a named one, adding an `ORDER BY` or a frame, either in another definition of the
`WINDOW` clause or in `OVER`:

```sql
SELECT region, day, sum(amount) OVER by_day AS running,
       sum(amount) OVER (
           by_region ROWS BETWEEN 1 PRECEDING AND CURRENT ROW
       ) AS last_two
FROM sales
WINDOW by_region AS (PARTITION BY region ORDER BY day), by_day AS (by_region)
ORDER BY region, day;
```

```text
┌─────────┬───────┬─────────┬──────────┐
│ region  │  day  │ running │ last_two │
│ varchar │ int32 │ int128  │  int128  │
├─────────┼───────┼─────────┼──────────┤
│ east    │     1 │      10 │       10 │
│ east    │     2 │      30 │       30 │
│ east    │     3 │      50 │       40 │
│ east    │     4 │      90 │       60 │
│ west    │     1 │       5 │        5 │
│ west    │     2 │       5 │        5 │
│ west    │     3 │      20 │       15 │
└─────────┴───────┴─────────┴──────────┘
```

## QUALIFY

`QUALIFY` filters rows on the result of window functions, the way `HAVING` filters groups on aggregates.
This keeps the best day of each region:

```sql
SELECT region, day, amount
FROM sales
QUALIFY rank() OVER (PARTITION BY region ORDER BY amount DESC NULLS LAST) = 1
ORDER BY region;
```

```text
┌─────────┬───────┬────────┐
│ region  │  day  │ amount │
│ varchar │ int32 │ int32  │
├─────────┼───────┼────────┤
│ east    │     4 │     40 │
│ west    │     3 │     15 │
└─────────┴───────┴────────┘
```

## Aggregates as window functions

Any [aggregate function](../functions/aggregate.md) followed by `OVER` is computed over the frame of each
row. This gives each day's share of its region's total:

```sql
SELECT region, day, amount,
       round(100 * amount / sum(amount) OVER (PARTITION BY region), 1) AS pct
FROM sales
ORDER BY region, day;
```

```text
┌─────────┬───────┬────────┬────────┐
│ region  │  day  │ amount │  pct   │
│ varchar │ int32 │ int32  │ double │
├─────────┼───────┼────────┼────────┤
│ east    │     1 │     10 │   11.1 │
│ east    │     2 │     20 │   22.2 │
│ east    │     3 │     20 │   22.2 │
│ east    │     4 │     40 │   44.4 │
│ west    │     1 │      5 │   25.0 │
│ west    │     2 │   NULL │   NULL │
│ west    │     3 │     15 │   75.0 │
└─────────┴───────┴────────┴────────┘
```

`DISTINCT`, an `ORDER BY` inside the call, and `FILTER (WHERE ...)` work too:

```sql
SELECT day, amount, sum(DISTINCT amount) OVER (ORDER BY day) AS distinct_sum,
       string_agg(
           amount::VARCHAR, ',' ORDER BY amount DESC
       ) OVER (ORDER BY day) AS so_far,
       count(*) FILTER (WHERE amount > 10) OVER (ORDER BY day) AS big_days
FROM sales
WHERE region = 'east'
ORDER BY day;
```

```text
┌───────┬────────┬──────────────┬─────────────┬──────────┐
│  day  │ amount │ distinct_sum │   so_far    │ big_days │
│ int32 │ int32  │    int128    │   varchar   │  int64   │
├───────┼────────┼──────────────┼─────────────┼──────────┤
│     1 │     10 │           10 │ 10          │        0 │
│     2 │     20 │           30 │ 20,10       │        1 │
│     3 │     20 │           30 │ 20,20,10    │        2 │
│     4 │     40 │           70 │ 40,20,20,10 │        3 │
└───────┴────────┴──────────────┴─────────────┴──────────┘
```

## Ranking functions

| Function | Returns |
|---|---|
| `row_number()` | The number of the row in its partition, from 1 |
| `rank()` | The rank, with gaps: peers get the same rank, and the next rank skips |
| `dense_rank()` | The rank without gaps |
| `percent_rank()` | `(rank - 1) / (rows in partition - 1)`, from 0 to 1 |
| `cume_dist()` | The share of rows that come before the row or are its peers |
| `ntile(n)` | The bucket number, from 1 to `n`, splitting the partition as evenly as possible |

```sql
SELECT day, amount,
       row_number() OVER w AS row_number,
       rank() OVER w AS rank,
       dense_rank() OVER w AS dense_rank,
       percent_rank() OVER w AS percent_rank,
       cume_dist() OVER w AS cume_dist,
       ntile(2) OVER w AS ntile
FROM sales
WHERE region = 'east'
WINDOW w AS (ORDER BY amount)
ORDER BY day;
```

```text
┌───────┬────────┬────────────┬───────┬────────────┬────────────────────┬───────────┬───────┐
│  day  │ amount │ row_number │ rank  │ dense_rank │    percent_rank    │ cume_dist │ ntile │
│ int32 │ int32  │   int64    │ int64 │   int64    │       double       │  double   │ int64 │
├───────┼────────┼────────────┼───────┼────────────┼────────────────────┼───────────┼───────┤
│     1 │     10 │          1 │     1 │          1 │                0.0 │      0.25 │     1 │
│     2 │     20 │          2 │     2 │          2 │ 0.3333333333333333 │      0.75 │     1 │
│     3 │     20 │          3 │     2 │          2 │ 0.3333333333333333 │      0.75 │     2 │
│     4 │     40 │          4 │     4 │          3 │                1.0 │       1.0 │     2 │
└───────┴────────┴────────────┴───────┴────────────┴────────────────────┴───────────┴───────┘
```

## Value functions

| Function | Returns |
|---|---|
| `lag(expr [, offset [, default]])` | `expr` from the row `offset` rows before (1 by default), or `default` (NULL) when there is none |
| `lead(expr [, offset [, default]])` | `expr` from the row `offset` rows after |
| `first_value(expr)` | `expr` from the first row of the frame |
| `last_value(expr)` | `expr` from the last row of the frame |
| `nth_value(expr, n)` | `expr` from the `n`th row of the frame, counting from 1 |

`lag` and `lead` look at the partition and ignore the frame. The others use the frame, which by default ends
at the current row:

```sql
SELECT region, day, amount,
       lag(amount) OVER w AS lag,
       lead(amount, 1, 0) OVER w AS lead,
       first_value(amount) OVER w AS first,
       last_value(amount) OVER w AS last,
       nth_value(amount, 2) OVER w AS second
FROM sales
WINDOW w AS (PARTITION BY region ORDER BY day)
ORDER BY region, day;
```

```text
┌─────────┬───────┬────────┬───────┬───────┬───────┬───────┬────────┐
│ region  │  day  │ amount │  lag  │ lead  │ first │ last  │ second │
│ varchar │ int32 │ int32  │ int32 │ int32 │ int32 │ int32 │ int32  │
├─────────┼───────┼────────┼───────┼───────┼───────┼───────┼────────┤
│ east    │     1 │     10 │  NULL │    20 │    10 │    10 │   NULL │
│ east    │     2 │     20 │    10 │    20 │    10 │    20 │     20 │
│ east    │     3 │     20 │    20 │    40 │    10 │    20 │     20 │
│ east    │     4 │     40 │    20 │     0 │    10 │    40 │     20 │
│ west    │     1 │      5 │  NULL │  NULL │     5 │     5 │   NULL │
│ west    │     2 │   NULL │     5 │    15 │     5 │  NULL │   NULL │
│ west    │     3 │     15 │  NULL │     0 │     5 │    15 │   NULL │
└─────────┴───────┴────────┴───────┴───────┴───────┴───────┴────────┘
```

To get the last value of the whole partition, widen the frame:

```sql
SELECT region, day,
       last_value(amount) OVER (
           PARTITION BY region
           ORDER BY day
           ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
       ) AS last
FROM sales
ORDER BY region, day;
```

```text
┌─────────┬───────┬───────┐
│ region  │  day  │ last  │
│ varchar │ int32 │ int32 │
├─────────┼───────┼───────┤
│ east    │     1 │    40 │
│ east    │     2 │    40 │
│ east    │     3 │    40 │
│ east    │     4 │    40 │
│ west    │     1 │    15 │
│ west    │     2 │    15 │
│ west    │     3 │    15 │
└─────────┴───────┴───────┘
```

A common use of `lag` is the change from one row to the next:

```sql
SELECT day, amount, amount - lag(amount) OVER (ORDER BY day) AS change
FROM sales
WHERE region = 'east'
ORDER BY day;
```

```text
┌───────┬────────┬────────┐
│  day  │ amount │ change │
│ int32 │ int32  │ int32  │
├───────┼────────┼────────┤
│     1 │     10 │   NULL │
│     2 │     20 │     10 │
│     3 │     20 │      0 │
│     4 │     40 │     20 │
└───────┴────────┴────────┘
```

### IGNORE NULLS

By default the value functions return NULL values like any other (`RESPECT NULLS`). With `IGNORE NULLS`,
written inside the parentheses after the first argument, they skip rows where the value is NULL:

```sql
SELECT day, amount,
       lag(amount) OVER (ORDER BY day) AS lag,
       lag(amount IGNORE NULLS) OVER (ORDER BY day) AS lag_ignore,
       last_value(amount IGNORE NULLS) OVER (ORDER BY day) AS last_known
FROM sales
WHERE region = 'west'
ORDER BY day;
```

```text
┌───────┬────────┬───────┬────────────┬────────────┐
│  day  │ amount │  lag  │ lag_ignore │ last_known │
│ int32 │ int32  │ int32 │   int32    │   int32    │
├───────┼────────┼───────┼────────────┼────────────┤
│     1 │      5 │  NULL │       NULL │          5 │
│     2 │   NULL │     5 │          5 │          5 │
│     3 │     15 │  NULL │          5 │         15 │
└───────┴────────┴───────┴────────────┴────────────┘
```

For `nth_value`, `IGNORE NULLS` comes after the last argument: `nth_value(amount, 2 IGNORE NULLS)`.
