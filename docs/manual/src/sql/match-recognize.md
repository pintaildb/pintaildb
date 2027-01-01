# Patterns across rows

`MATCH_RECOGNIZE` finds runs of rows that follow a pattern: a price that falls and then rises, three failed logins in a row,
a visit that ends without a purchase. You name the kinds of rows you look for, and write the order in which they have to
come, much as a regular expression does for letters.

A [window function](window.md) is simpler when you only compare a row with its neighbours or add up the rows around it. Use
`MATCH_RECOGNIZE` when the number of rows isn't known beforehand.

## A first pattern

The examples use the daily prices of two shares:

```sql
CREATE TABLE prices (symbol VARCHAR, day DATE, price INTEGER);
INSERT INTO prices VALUES
    ('ACME', '2026-03-02', 20), ('ACME', '2026-03-03', 17),
    ('ACME', '2026-03-04', 14), ('ACME', '2026-03-05', 18),
    ('ACME', '2026-03-06', 22), ('ACME', '2026-03-09', 21),
    ('ACME', '2026-03-10', 23),
    ('BIRD', '2026-03-02', 50), ('BIRD', '2026-03-03', 52),
    ('BIRD', '2026-03-04', 47), ('BIRD', '2026-03-05', 49),
    ('BIRD', '2026-03-06', 49);
```

This query finds each time a price fell for one or more days and then rose for one or more days:

```sql
SELECT *
FROM prices MATCH_RECOGNIZE (
    PARTITION BY symbol
    ORDER BY day
    MEASURES
        first(down.day) AS fell_on,
        last(down.price) AS lowest,
        last(up.day) AS rose_until,
        last(up.price) AS highest
    PATTERN (down+ up+)
    DEFINE
        down AS price < prev(price),
        up AS price > prev(price)
)
ORDER BY symbol, fell_on;
```

```text
┌─────────┬────────────┬────────┬────────────┬─────────┐
│ symbol  │  fell_on   │ lowest │ rose_until │ highest │
│ varchar │    date    │ int32  │    date    │  int32  │
├─────────┼────────────┼────────┼────────────┼─────────┤
│ ACME    │ 2026-03-03 │     14 │ 2026-03-06 │      22 │
│ ACME    │ 2026-03-09 │     21 │ 2026-03-10 │      23 │
│ BIRD    │ 2026-03-04 │     47 │ 2026-03-05 │      49 │
└─────────┴────────────┴────────┴────────────┴─────────┘
```

Read it from the bottom:

- `DEFINE` says what makes a row a `down` or an `up`: its price is lower or higher than that of the row before. These names
  are the *variables* of the pattern, and you choose them.
- `PATTERN (down+ up+)` asks for one or more `down` rows, followed directly by one or more `up` rows.
- `MEASURES` says what to return of each match. `last(down.price)` is the price of the last `down` row, so the lowest.
- `PARTITION BY` looks at each share by itself, and `ORDER BY` puts its rows in order.

The result has a row for each match, with the columns of `PARTITION BY` and the measures.

## The clauses

```sql,no-run
SELECT ...
FROM table MATCH_RECOGNIZE (
    [PARTITION BY expression, ...]
    [ORDER BY expression, ...]
    [MEASURES expression AS name, ...]
    [ONE ROW PER MATCH | ALL ROWS PER MATCH ...]
    [AFTER MATCH SKIP ...]
    PATTERN (pattern)
    [SUBSET name = (variable, ...), ...]
    DEFINE variable AS condition, ...
) [AS alias]
```

`table` can also be a subquery in parentheses. That is the place to filter rows or join tables before the search: a `WHERE`
after `MATCH_RECOGNIZE` filters the matches. Without `ORDER BY`, the order of the rows, and so the result, is not defined.

## PATTERN

| Pattern | Matches |
|---|---|
| `a b` | an `a` row, directly followed by a `b` row |
| `a \| b` | an `a` row, or else a `b` row |
| `a*` | any number of `a` rows, also none |
| `a+` | one or more |
| `a?` | one or none |
| `a{3}`, `a{2,4}`, `a{2,}`, `a{,4}` | exactly 3, from 2 to 4, at least 2, at most 4 |
| `(a b)+` | a group, here repeated |
| `^`, `$` | the start and the end of the partition |
| `PERMUTE(a, b, c)` | `a`, `b` and `c` in any order, with at most six parts |
| `{- a -}` | as `a`, but `ALL ROWS PER MATCH` leaves these rows out |

Repetitions take as many rows as they can. With another `?` behind them (`a*?`, `a+?`, `a{2,4}?`), they take as few as they
can.

In the shell, a pattern with a `?` has to be run with `PREPARE` and `EXECUTE` for now, as the shell takes the `?` for a
[parameter](other.md#prepare-execute-and-deallocate). For `a?`, you can also write `a{0,1}`:

```sql
PREPARE two_days AS
SELECT *
FROM prices MATCH_RECOGNIZE (
    PARTITION BY symbol
    ORDER BY day
    MEASURES first(day) AS from_day, last(day) AS to_day
    PATTERN (any_day{2,4}?)
    DEFINE any_day AS true
);
EXECUTE two_days;
```

```text
┌─────────┬────────────┬────────────┐
│ symbol  │  from_day  │   to_day   │
│ varchar │    date    │    date    │
├─────────┼────────────┼────────────┤
│ ACME    │ 2026-03-02 │ 2026-03-03 │
│ ACME    │ 2026-03-04 │ 2026-03-05 │
│ ACME    │ 2026-03-06 │ 2026-03-09 │
│ BIRD    │ 2026-03-02 │ 2026-03-03 │
│ BIRD    │ 2026-03-04 │ 2026-03-05 │
└─────────┴────────────┴────────────┘
```

## DEFINE

A condition is checked for each row as the match is put together. In it, you can use:

| Expression | Reads |
|---|---|
| `price` | the row being checked |
| `prev(price)`, `next(price)` | the row before or after it; `prev(price, 2)` goes two rows back |
| `first(up.price)`, `last(up.price)` | the first or last row so far that is an `up` |
| `up.price` in the condition of another variable | the same as `last(up.price)` |
| `sum(up.price)`, `count(*)`, ... | an aggregate over the rows of the match so far, with the row being checked |

A variable that `DEFINE` leaves out matches every row. That is useful for the row a match starts from. Here, `top` is the
day before the price began to fall, and the condition of `back` looks for the day on which the price is back at that
level:

```sql
SELECT *
FROM prices MATCH_RECOGNIZE (
    PARTITION BY symbol
    ORDER BY day
    MEASURES top.day AS top_day, top.price AS top_price,
             back.day AS back_day, back.price AS back_price
    PATTERN (top below+ back)
    DEFINE
        below AS price < top.price,
        back AS price >= top.price
);
```

```text
┌─────────┬────────────┬───────────┬────────────┬────────────┐
│ symbol  │  top_day   │ top_price │  back_day  │ back_price │
│ varchar │    date    │   int32   │    date    │   int32    │
├─────────┼────────────┼───────────┼────────────┼────────────┤
│ ACME    │ 2026-03-02 │        20 │ 2026-03-06 │         22 │
└─────────┴────────────┴───────────┴────────────┴────────────┘
```

## MEASURES

Measures can use the same functions as conditions, and two more:

- `match_number()` numbers the matches of each partition, from 1.
- `classifier()` is the name of the variable that the row matched, as text.

Aggregates work on all rows of the match, or on those of one variable: `count(*)` counts every row, `count(up.day)` only the
`up` rows.

## One row per match, or all of them

`ONE ROW PER MATCH` is the default. `ALL ROWS PER MATCH` returns the rows themselves, with all their columns and the
measures. It is also the way to see why a pattern matches what it does:

```sql
SELECT symbol, day, price, match, variable
FROM prices MATCH_RECOGNIZE (
    PARTITION BY symbol
    ORDER BY day
    MEASURES match_number() AS match, classifier() AS variable
    ALL ROWS PER MATCH
    PATTERN (down+ up+)
    DEFINE
        down AS price < prev(price),
        up AS price > prev(price)
)
ORDER BY symbol, day;
```

```text
┌─────────┬────────────┬───────┬───────┬──────────┐
│ symbol  │    day     │ price │ match │ variable │
│ varchar │    date    │ int32 │ int64 │ varchar  │
├─────────┼────────────┼───────┼───────┼──────────┤
│ ACME    │ 2026-03-03 │    17 │     1 │ down     │
│ ACME    │ 2026-03-04 │    14 │     1 │ down     │
│ ACME    │ 2026-03-05 │    18 │     1 │ up       │
│ ACME    │ 2026-03-06 │    22 │     1 │ up       │
│ ACME    │ 2026-03-09 │    21 │     2 │ down     │
│ ACME    │ 2026-03-10 │    23 │     2 │ up       │
│ BIRD    │ 2026-03-04 │    47 │     1 │ down     │
│ BIRD    │ 2026-03-05 │    49 │     1 │ up       │
└─────────┴────────────┴───────┴───────┴──────────┘
```

Here a measure is worked out at each row, from the rows of the match up to that one. Write `FINAL` before a function to use
the whole match instead, as in `FINAL last(price)`; `RUNNING` is the default.

| Clause | Returns |
|---|---|
| `ALL ROWS PER MATCH` | the rows of every match |
| `ALL ROWS PER MATCH OMIT EMPTY MATCHES` | the same, without matches that have no rows, which a pattern such as `a*` can give |
| `ALL ROWS PER MATCH WITH UNMATCHED ROWS` | every row of the table; the measures are `NULL` for rows outside a match |

## Where the search goes on

After a match, the search goes on behind its last row, so no row is in two matches. `AFTER MATCH SKIP` changes that:

| Clause | The next match can start |
|---|---|
| `AFTER MATCH SKIP PAST LAST ROW` | after the last row of this one (the default) |
| `AFTER MATCH SKIP TO NEXT ROW` | at the second row of this one |
| `AFTER MATCH SKIP TO FIRST up` | at its first `up` row |
| `AFTER MATCH SKIP TO LAST up` | at its last `up` row; `TO up` means the same |

Use `SKIP TO LAST` when the end of one match can be the start of the next, such as a peak between two valleys:

```sql
SELECT *
FROM prices MATCH_RECOGNIZE (
    PARTITION BY symbol
    ORDER BY day
    MEASURES top.day AS top_day, last(up.day) AS next_top_day
    AFTER MATCH SKIP TO LAST up
    PATTERN (top down+ up+)
    DEFINE
        down AS price < prev(price),
        up AS price > prev(price)
);
```

```text
┌─────────┬────────────┬──────────────┐
│ symbol  │  top_day   │ next_top_day │
│ varchar │    date    │     date     │
├─────────┼────────────┼──────────────┤
│ ACME    │ 2026-03-02 │ 2026-03-06   │
│ ACME    │ 2026-03-06 │ 2026-03-10   │
│ BIRD    │ 2026-03-03 │ 2026-03-05   │
└─────────┴────────────┴──────────────┘
```

With the default, ACME's second valley would be missing, as its top, March 6, is part of the first match.

## Example: visits to a website

A table has one row for each page that a visitor opened:

```sql
CREATE TABLE clicks (visitor INTEGER, opened TIMESTAMP, page VARCHAR);
INSERT INTO clicks VALUES
    (1, '2026-03-02 09:00', 'home'), (1, '2026-03-02 09:04', 'shoes'),
    (1, '2026-03-02 09:10', 'cart'), (1, '2026-03-02 14:00', 'home'),
    (1, '2026-03-02 14:01', 'help'), (2, '2026-03-02 10:00', 'home'),
    (2, '2026-03-02 10:20', 'cart'), (2, '2026-03-02 10:22', 'paid');
```

Pages opened within 30 minutes of each other belong to one visit. A visit is any first page, and then all those that follow
soon enough:

```sql
SELECT *
FROM clicks MATCH_RECOGNIZE (
    PARTITION BY visitor
    ORDER BY opened
    MEASURES
        first(opened) AS started,
        last(opened) - first(opened) AS length,
        list(page) AS pages
    PATTERN (first_page more*)
    DEFINE more AS opened - prev(opened) <= INTERVAL 30 MINUTE
)
ORDER BY visitor, started;
```

```text
┌─────────┬─────────────────────┬──────────┬─────────────────────┐
│ visitor │       started       │  length  │        pages        │
│  int32  │      timestamp      │ interval │      varchar[]      │
├─────────┼─────────────────────┼──────────┼─────────────────────┤
│       1 │ 2026-03-02 09:00:00 │ 00:10:00 │ [home, shoes, cart] │
│       1 │ 2026-03-02 14:00:00 │ 00:01:00 │ [home, help]        │
│       2 │ 2026-03-02 10:00:00 │ 00:22:00 │ [home, cart, paid]  │
└─────────┴─────────────────────┴──────────┴─────────────────────┘
```

Who put something in the cart and never paid? The `$` makes sure that the rest of the visitor's pages is looked at:

```sql
SELECT *
FROM clicks MATCH_RECOGNIZE (
    PARTITION BY visitor
    ORDER BY opened
    MEASURES cart.opened AS cart_opened
    PATTERN (cart not_paid* $)
    DEFINE
        cart AS page = 'cart',
        not_paid AS page <> 'paid'
);
```

```text
┌─────────┬─────────────────────┐
│ visitor │     cart_opened     │
│  int32  │      timestamp      │
├─────────┼─────────────────────┤
│       1 │ 2026-03-02 09:10:00 │
└─────────┴─────────────────────┘
```

## SUBSET

`SUBSET` gives several variables one name, to use in measures and conditions. Here, `moved` stands for the `down` and the
`up` rows together:

```sql
SELECT *
FROM prices MATCH_RECOGNIZE (
    PARTITION BY symbol
    ORDER BY day
    MEASURES count(moved.day) AS days, avg(moved.price) AS average
    PATTERN (top down+ up+)
    SUBSET moved = (down, up)
    DEFINE
        down AS price < prev(price),
        up AS price > prev(price)
);
```

```text
┌─────────┬───────┬─────────┐
│ symbol  │ days  │ average │
│ varchar │ int64 │ double  │
├─────────┼───────┼─────────┤
│ ACME    │     4 │   17.75 │
│ BIRD    │     2 │    48.0 │
└─────────┴───────┴─────────┘
```

## Limits

- `DEFINE` has to be there, even if no row needs a condition; write `DEFINE a AS true`.
- A condition can't contain a subquery. Join what it needs in the subquery that `MATCH_RECOGNIZE` reads from.
- In a condition, aggregates can't have `DISTINCT`, `FILTER` or `ORDER BY`. In measures they can.
- An aggregate, `first` or `last` reads the rows of one variable, or of one `SUBSET`, at a time.
- `prev` and `next` can't be used inside each other. Use their second argument to go further.
- `{- -}` can't be combined with `WITH UNMATCHED ROWS`.

Most patterns are fast, also on long tables, as long as their conditions read only the row and its neighbours. A condition
that reads rows matched earlier, such as `first(a.price)`, makes the search try more combinations. Together with several
repetitions, as in `a* b* c`, a query can then take very long even on a few hundred rows. If that happens, use `prev` in the
condition if you can, or limit the repetitions, as in `a{1,5} b{1,5} c`. Smaller partitions help too, as each is searched by
itself.
