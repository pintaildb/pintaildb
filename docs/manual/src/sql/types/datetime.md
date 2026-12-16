# Dates and times

This page covers the types for dates, times of day, points in time and lengths of time: how to write their
values, what they store, and the arithmetic between them. The functions on them (`date_part`, `date_trunc`,
`strftime`, `age`, ...) are in the [date function reference](../../functions/date.md).

## The types

| Type | Aliases | Holds | Example |
|---|---|---|---|
| `DATE` | | a calendar date | `2024-03-15` |
| `TIME` | | a time of day, to the microsecond | `13:45:30.123456` |
| `TIME_NS` | | a time of day, to the nanosecond | `13:45:30.123456789` |
| `TIME WITH TIME ZONE` | `TIMETZ` | a time of day and a UTC offset | `13:45:30+05:30` |
| `TIMESTAMP` | `DATETIME`, `TIMESTAMP_US` | a date and time of day, to the microsecond | `2024-03-15 13:45:30` |
| `TIMESTAMP_S` | | a timestamp to the second | |
| `TIMESTAMP_MS` | | a timestamp to the millisecond | |
| `TIMESTAMP_NS` | | a timestamp to the nanosecond | |
| `TIMESTAMP WITH TIME ZONE` | `TIMESTAMPTZ` | an instant in time, to the microsecond | `2024-03-15 11:45:30+00` |
| `TIMESTAMPTZ_NS` | | an instant in time, to the nanosecond | |
| `INTERVAL` | | a length of time | `1 day 02:00:00` |

`TIMESTAMP` is a date and time with no time zone: a reading of a calendar and a clock, as on a wall.
`TIMESTAMPTZ` is an instant: it is stored in UTC, and an offset or time zone given in its input is used to
convert it to UTC.

## Literals

Write a value as a string after the type name, or cast a string to the type:

```sql
SELECT DATE '2024-03-15' AS d, TIME '13:45:30.5' AS t,
       TIMESTAMP '2024-03-15 13:45:30' AS ts;
```

```text
┌────────────┬────────────┬─────────────────────┐
│     d      │     t      │         ts          │
│    date    │    time    │      timestamp      │
├────────────┼────────────┼─────────────────────┤
│ 2024-03-15 │ 13:45:30.5 │ 2024-03-15 13:45:30 │
└────────────┴────────────┴─────────────────────┘
```

```sql
SELECT TIMESTAMPTZ '2024-03-15 13:45:30+02' AS tstz,
       TIMETZ '13:45:30+05:30' AS ttz;
```

```text
┌──────────────────────────┬─────────────────────┐
│           tstz           │         ttz         │
│ timestamp with time zone │ time with time zone │
├──────────────────────────┼─────────────────────┤
│ 2024-03-15 11:45:30+00   │ 13:45:30+05:30      │
└──────────────────────────┴─────────────────────┘
```

The formats accepted:

- `DATE`: `YYYY-MM-DD`; the month and day may have one digit, and `/` may separate the parts.
- `TIME`: `HH:MM[:SS[.fraction]]`.
- `TIMESTAMP`: a date, then a space or `T`, then a time. A date alone is midnight.
- `TIMESTAMPTZ` and `TIMETZ`: as above, followed by an offset: `+02`, `-08:00`, `+05:30`. Without one, the
  value is taken to be in UTC.
- A year before 1 AD is written with `(BC)` after it: `'0044-03-15 (BC)'::DATE`.

```sql
SELECT '2024-3-5'::DATE AS a, '2024/03/15'::DATE AS b,
       '2024-03-15T10:20:30'::TIMESTAMP AS c, '2024-03-15'::TIMESTAMP AS d;
```

```text
┌────────────┬────────────┬─────────────────────┬─────────────────────┐
│     a      │     b      │          c          │          d          │
│    date    │    date    │      timestamp      │      timestamp      │
├────────────┼────────────┼─────────────────────┼─────────────────────┤
│ 2024-03-05 │ 2024-03-15 │ 2024-03-15 10:20:30 │ 2024-03-15 00:00:00 │
└────────────┴────────────┴─────────────────────┴─────────────────────┘
```

A string in another format, or a date that does not exist, is an error. To read other formats, use
`strptime` from the [date function reference](../../functions/date.md).

```sql
SELECT '2024-02-30'::DATE;
```

```text
Conversion Error: date field value out of range: "2024-02-30"

LINE 1: SELECT '2024-02-30'::DATE;
                           ^^^^^^
```

## Precision of timestamps

`TIMESTAMP` and `TIME` keep microseconds; extra digits are dropped. `TIMESTAMP_NS` and `TIME_NS` keep
nanoseconds. `TIMESTAMP_S` and `TIMESTAMP_MS` round to the second and the millisecond.

```sql
SELECT '2024-03-15 13:45:30.123456789'::TIMESTAMP_NS AS ns,
       '2024-03-15 13:45:30.123456789'::TIMESTAMP AS us,
       '2024-03-15 13:45:30.987654'::TIMESTAMP_MS AS ms,
       '2024-03-15 13:45:30.987'::TIMESTAMP_S AS s;
```

```text
┌───────────────────────────────┬────────────────────────────┬─────────────────────────┬─────────────────────┐
│              ns               │             us             │           ms            │          s          │
│         timestamp_ns          │         timestamp          │      timestamp_ms       │     timestamp_s     │
├───────────────────────────────┼────────────────────────────┼─────────────────────────┼─────────────────────┤
│ 2024-03-15 13:45:30.123456789 │ 2024-03-15 13:45:30.123456 │ 2024-03-15 13:45:30.988 │ 2024-03-15 13:45:31 │
└───────────────────────────────┴────────────────────────────┴─────────────────────────┴─────────────────────┘
```

## Special values

`DATE`, `TIMESTAMP` and `TIMESTAMPTZ` have the values `infinity` and `-infinity`, later and earlier than every
other value. `isinf` tests for them. `'epoch'` is 1970-01-01 at midnight.

```sql
SELECT 'infinity'::DATE AS a, '-infinity'::TIMESTAMP AS b,
       'infinity'::DATE > DATE '9999-12-31' AS c, 'epoch'::TIMESTAMP AS d;
```

```text
┌──────────┬───────────┬─────────┬─────────────────────┐
│    a     │     b     │    c    │          d          │
│   date   │ timestamp │ boolean │      timestamp      │
├──────────┼───────────┼─────────┼─────────────────────┤
│ infinity │ -infinity │ true    │ 1970-01-01 00:00:00 │
└──────────┴───────────┴─────────┴─────────────────────┘
```

## The current date and time

`current_date` is today's date, and `current_timestamp` and `now()` the current instant (a `TIMESTAMPTZ`).
They do not change during a transaction.

```sql
SELECT typeof(current_date) AS a, typeof(now()) AS b;
```

```text
┌─────────┬──────────────────────────┐
│    a    │            b             │
│ varchar │         varchar          │
├─────────┼──────────────────────────┤
│ DATE    │ TIMESTAMP WITH TIME ZONE │
└─────────┴──────────────────────────┘
```

## INTERVAL

An `INTERVAL` is a length of time, kept as three parts: months, days and microseconds. The parts stay
separate because their length varies: a month has 28 to 31 days, and a day around a daylight saving change
is not always 24 hours.

Write an interval as `INTERVAL` followed by a number and a unit, or as a string:

```sql
SELECT INTERVAL 3 DAY AS a, INTERVAL '1 year 2 months 3 days 04:05:06.5' AS b,
       INTERVAL (1 + 2) HOUR AS c, '90 minutes'::INTERVAL AS d;
```

```text
┌──────────┬───────────────────────────────────┬──────────┬──────────┐
│    a     │                 b                 │    c     │    d     │
│ interval │             interval              │ interval │ interval │
├──────────┼───────────────────────────────────┼──────────┼──────────┤
│ 3 days   │ 1 year 2 months 3 days 04:05:06.5 │ 03:00:00 │ 01:30:00 │
└──────────┴───────────────────────────────────┴──────────┴──────────┘
```

The units are `MICROSECOND`, `MILLISECOND`, `SECOND`, `MINUTE`, `HOUR`, `DAY`, `WEEK`, `MONTH`, `QUARTER`,
`YEAR`, `DECADE`, `CENTURY` and `MILLENNIUM`, also in the plural (`DAYS`). A week is 7 days, a quarter 3 months, a year
12 months:

```sql
SELECT INTERVAL 2 WEEK AS w, INTERVAL 2 QUARTER AS q, INTERVAL 1 DECADE AS d,
       INTERVAL 36 HOUR AS h;
```

```text
┌──────────┬──────────┬──────────┬──────────┐
│    w     │    q     │    d     │    h     │
│ interval │ interval │ interval │ interval │
├──────────┼──────────┼──────────┼──────────┤
│ 14 days  │ 6 months │ 10 years │ 36:00:00 │
└──────────┴──────────┴──────────┴──────────┘
```

Intervals add, subtract, negate, and multiply or divide by a number:

```sql
SELECT INTERVAL 1 DAY * 3 AS a, INTERVAL 1 HOUR / 2 AS b,
       INTERVAL 1 DAY + INTERVAL 2 HOUR AS c, -INTERVAL 1 DAY AS d;
```

```text
┌──────────┬──────────┬────────────────┬──────────┐
│    a     │    b     │       c        │    d     │
│ interval │ interval │    interval    │ interval │
├──────────┼──────────┼────────────────┼──────────┤
│ 3 days   │ 00:30:00 │ 1 day 02:00:00 │ -1 day   │
└──────────┴──────────┴────────────────┴──────────┘
```

To compare intervals, a month counts as 30 days and a day as 24 hours:

```sql
SELECT INTERVAL '1 month' = INTERVAL '30 days' AS a,
       INTERVAL '1 day' = INTERVAL '24 hours' AS b;
```

```text
┌─────────┬─────────┐
│    a    │    b    │
│ boolean │ boolean │
├─────────┼─────────┤
│ true    │ true    │
└─────────┴─────────┘
```

`date_part` and `extract` take a part of an interval, and `epoch` its length in seconds:

```sql
SELECT date_part('hour', INTERVAL '1 day 05:30:00') AS h,
       epoch(INTERVAL '1 day') AS seconds;
```

```text
┌───────┬─────────┐
│   h   │ seconds │
│ int64 │ double  │
├───────┼─────────┤
│     5 │ 86400.0 │
└───────┴─────────┘
```

## Date and time arithmetic

| Expression | Result |
|---|---|
| `DATE + INTEGER`, `DATE - INTEGER` | `DATE`, that many days later or earlier |
| `DATE - DATE` | `BIGINT`, the number of days between them |
| `DATE + INTERVAL`, `DATE - INTERVAL` | `TIMESTAMP` |
| `DATE + TIME` | `TIMESTAMP` |
| `TIMESTAMP + INTERVAL`, `TIMESTAMP - INTERVAL` | `TIMESTAMP` |
| `TIMESTAMP - TIMESTAMP` | `INTERVAL` |
| `TIME + INTERVAL` | `TIME`, wrapping around midnight |

```sql
SELECT DATE '2024-03-15' + 10 AS a, DATE '2024-03-15' - DATE '2024-01-01' AS b,
       DATE '2024-03-15' + INTERVAL 1 MONTH AS c;
```

```text
┌────────────┬───────┬─────────────────────┐
│     a      │   b   │          c          │
│    date    │ int64 │      timestamp      │
├────────────┼───────┼─────────────────────┤
│ 2024-03-25 │    74 │ 2024-04-15 00:00:00 │
└────────────┴───────┴─────────────────────┘
```

```sql
SELECT TIMESTAMP '2024-03-15 10:00' - TIMESTAMP '2024-03-14 08:30' AS a,
       TIMESTAMP '2024-03-15 10:00' + INTERVAL 30 MINUTE AS b,
       DATE '2024-03-15' + TIME '10:30' AS c,
       TIME '23:30' + INTERVAL 2 HOUR AS d;
```

```text
┌────────────────┬─────────────────────┬─────────────────────┬──────────┐
│       a        │          b          │          c          │    d     │
│    interval    │      timestamp      │      timestamp      │   time   │
├────────────────┼─────────────────────┼─────────────────────┼──────────┤
│ 1 day 01:30:00 │ 2024-03-15 10:30:00 │ 2024-03-15 10:30:00 │ 01:30:00 │
└────────────────┴─────────────────────┴─────────────────────┴──────────┘
```

Adding months keeps the day of the month where it can, and moves to the last day of the month where it
cannot:

```sql
SELECT DATE '2024-01-31' + INTERVAL 1 MONTH AS a;
```

```text
┌─────────────────────┐
│          a          │
│      timestamp      │
├─────────────────────┤
│ 2024-02-29 00:00:00 │
└─────────────────────┘
```

`age`, `date_diff` and `date_add` in the [date function reference](../../functions/date.md) compute
differences and sums in a chosen unit.

## Comparing dates and timestamps

A `DATE` compares with a `TIMESTAMP` as midnight of that day:

```sql
SELECT DATE '2024-03-15' = TIMESTAMP '2024-03-15 00:00' AS a,
       DATE '2024-03-15' < TIMESTAMP '2024-03-15 00:01' AS b;
```

```text
┌─────────┬─────────┐
│    a    │    b    │
│ boolean │ boolean │
├─────────┼─────────┤
│ true    │ true    │
└─────────┴─────────┘
```

## Time zones

By default, `TIMESTAMPTZ` values are converted and shown in UTC. Converting between `TIMESTAMP` and
`TIMESTAMPTZ` then changes nothing but the type:

```sql
SELECT TIMESTAMPTZ '2024-03-15 12:00:00-05' AS a,
       TIMESTAMPTZ '2024-03-15 12:00:00+00'::TIMESTAMP AS b;
```

```text
┌──────────────────────────┬─────────────────────┐
│            a             │          b          │
│ timestamp with time zone │      timestamp      │
├──────────────────────────┼─────────────────────┤
│ 2024-03-15 17:00:00+00   │ 2024-03-15 12:00:00 │
└──────────────────────────┴─────────────────────┘
```

Loading the `icu` extension adds named time zones and the `TimeZone` setting. The setting is the zone of the
session: a `TIMESTAMPTZ` written without an offset is read in it, and a conversion between `TIMESTAMP` and
`TIMESTAMPTZ` goes through it. When `icu` is loaded, the setting starts as the time zone of the computer.

```sql
LOAD icu;
SET TimeZone = 'America/New_York';
SELECT TIMESTAMPTZ '2024-03-15 12:00:00+00'::TIMESTAMP AS new_york;
```

```text
┌─────────────────────┐
│      new_york       │
│      timestamp      │
├─────────────────────┤
│ 2024-03-15 08:00:00 │
└─────────────────────┘
```

`AT TIME ZONE` converts between the two types for a named zone. On a `TIMESTAMPTZ` it gives the wall-clock
time in that zone; on a `TIMESTAMP` it reads the value as a time in that zone:

```sql
SELECT TIMESTAMPTZ '2024-03-15 12:00:00+00' AT TIME ZONE 'Asia/Tokyo' AS tokyo,
       typeof(tokyo) AS type;
```

```text
┌─────────────────────┬───────────┐
│        tokyo        │   type    │
│      timestamp      │  varchar  │
├─────────────────────┼───────────┤
│ 2024-03-15 21:00:00 │ TIMESTAMP │
└─────────────────────┴───────────┘
```

```sql
SET TimeZone = 'UTC';
SELECT TIMESTAMP '2024-03-15 12:00:00' AT TIME ZONE 'Asia/Tokyo' AS utc;
```

```text
┌──────────────────────────┐
│           utc            │
│ timestamp with time zone │
├──────────────────────────┤
│ 2024-03-15 03:00:00+00   │
└──────────────────────────┘
```
