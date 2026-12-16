# Date and time functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on DATE, TIME, TIMESTAMP and INTERVAL values. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`age`](#age) | Returns the `INTERVAL` from `timestamp2` to `timestamp1`, in years, months and days. |
| [`ago`](#ago) | Returns the current timestamp minus the interval `i`. |
| [`century`](#century) | The century of `ts`. |
| [`current_date`](#current_date) | Returns the current date, in the time zone of the session. |
| [`current_timestamp`](#current_timestamp) | Returns the current timestamp with time zone; the same as `get_current_timestamp()`. |
| [`date_add`](#date_add) | Adds `interval` to `date`, the same as `date + interval`. |
| [`date_diff`](#date_diff) | Counts how many `part` boundaries (e.g. |
| [`date_part`](#date_part) | Returns the field named by `part` (such as `'year'`, `'month'` or `'dow'`) from `ts` as a number. |
| [`date_sub`](#date_sub) | Counts the whole `part` units that fit between `startdate` and `enddate`. |
| [`date_trunc`](#date_trunc) | Rounds `timestamp` down to the start of the unit named by `part`, such as `'hour'`, `'day'` or `'month'`. |
| [`day`](#day) | The day of the month (1 to 31) of `ts`. |
| [`dayname`](#dayname) | Returns the weekday of `ts` spelled out in English, e.g. |
| [`dayofmonth`](#dayofmonth) | The day of the month (1 to 31) of `ts`; the same as `day`. |
| [`dayofweek`](#dayofweek) | The day of the week of `ts` as a number, from 0 for Sunday to 6 for Saturday. |
| [`dayofyear`](#dayofyear) | The day of the year of `ts`, counting 1 January as day 1. |
| [`days_in_month`](#days_in_month) | Returns the number of days in the month of `date`. |
| [`decade`](#decade) | The decade of `ts`: the year divided by 10, rounded down (1987 gives 198). |
| [`epoch`](#epoch) | Returns `temporal` as seconds since 1970-01-01 00:00:00 UTC, including any fraction. |
| [`epoch_ms`](#epoch_ms) | Returns `temporal` as whole milliseconds since 1970-01-01 00:00:00 UTC. |
| [`epoch_ns`](#epoch_ns) | Returns `temporal` as whole nanoseconds since 1970-01-01 00:00:00 UTC. |
| [`epoch_us`](#epoch_us) | Returns `temporal` as whole microseconds since 1970-01-01 00:00:00 UTC. |
| [`era`](#era) | The era of `ts`: 1 for dates in the Common Era (AD), 0 for dates before it (BC). |
| [`get_current_timestamp`](#get_current_timestamp) | Returns the start time of the current transaction as a `TIMESTAMP WITH TIME ZONE`. |
| [`hour`](#hour) | The hour (0 to 23) of `ts`. |
| [`isodow`](#isodow) | The ISO day of the week of `ts`, from 1 for Monday to 7 for Sunday. |
| [`isoyear`](#isoyear) | The ISO 8601 week-numbering year of `ts`. |
| [`julian`](#julian) | Returns the Julian Day number of `ts` as a `DOUBLE`, with the time of day as a fraction. |
| [`last_day`](#last_day) | Returns the date of the final day of the month that `ts` falls in. |
| [`make_date`](#make_date) | Builds a `DATE` from the numbers `year`, `month` and `day`. |
| [`make_time`](#make_time) | Builds a `TIME` from `hour`, `minute` and `seconds`; `seconds` may have a fractional part. |
| [`make_timestamp`](#make_timestamp) | Builds a `TIMESTAMP` from its six parts; `seconds` may have a fractional part. |
| [`make_timestamp_ms`](#make_timestamp_ms) | Returns the `TIMESTAMP` that is the given number of milliseconds after 1970-01-01 00:00:00. |
| [`make_timestamp_ns`](#make_timestamp_ns) | Returns the `TIMESTAMP_NS` that is `nanos` nanoseconds after 1970-01-01 00:00:00. |
| [`microsecond`](#microsecond) | The seconds of `ts` in microseconds, including the whole seconds: 12.345678 seconds gives 12345678. |
| [`millennium`](#millennium) | The millennium of `ts`. |
| [`millisecond`](#millisecond) | The seconds of `ts` in milliseconds, including the whole seconds: 12.345 seconds gives 12345. |
| [`minute`](#minute) | The minute (0 to 59) of `ts`. |
| [`month`](#month) | The month (1 to 12) of `ts`. |
| [`monthname`](#monthname) | Returns the month of `ts` spelled out in English, e.g. |
| [`nanosecond`](#nanosecond) | The seconds of `tsns` in nanoseconds, including the whole seconds: 12.5 seconds gives 12500000000. |
| [`normalized_interval`](#normalized_interval) | Rewrites `interval` so that excess hours carry into days and excess days into months (30 days to a month), giving an equal but tidier `INTERVAL`. |
| [`quarter`](#quarter) | The quarter (1 to 4) of the year that `ts` falls in. |
| [`second`](#second) | The seconds (0 to 59) of `ts`, without the fraction. |
| [`strftime`](#strftime) | Formats `data` (a date or timestamp) as text, following the `%` specifiers in `format`. |
| [`strptime`](#strptime) | Parses `text` into a `TIMESTAMP` using the `%` specifiers in `format`. |
| [`time_bucket`](#time_bucket) | Rounds `timestamp` down to the start of the bucket of size `bucket_width` that holds it. |
| [`timetz_byte_comparable`](#timetz_byte_comparable) | Turns `time_tz` into a `UBIGINT` key whose order is the order of the UTC instant the value stands for, so keys can be compared as plain integers. |
| [`timezone`](#timezone) | The time zone offset of `ts` in seconds east of UTC. |
| [`timezone_hour`](#timezone_hour) | The hours part of the time zone offset of `ts`. |
| [`timezone_minute`](#timezone_minute) | The minutes part of the time zone offset of `ts`; negative for offsets west of UTC. |
| [`to_centuries`](#to_centuries) | Returns an `INTERVAL` of `integer` centuries (100 years each). |
| [`to_days`](#to_days) | Returns an `INTERVAL` of `integer` days. |
| [`to_decades`](#to_decades) | Returns an `INTERVAL` of `integer` decades (10 years each). |
| [`to_hours`](#to_hours) | Returns an `INTERVAL` of `integer` hours. |
| [`to_microseconds`](#to_microseconds) | Returns an `INTERVAL` of `integer` microseconds. |
| [`to_millennia`](#to_millennia) | Returns an `INTERVAL` of `integer` millennia (1000 years each). |
| [`to_milliseconds`](#to_milliseconds) | Returns an `INTERVAL` of `double` milliseconds; fractions are kept to the microsecond. |
| [`to_minutes`](#to_minutes) | Returns an `INTERVAL` of `integer` minutes. |
| [`to_months`](#to_months) | Returns an `INTERVAL` of `integer` months. |
| [`to_quarters`](#to_quarters) | Returns an `INTERVAL` of `integer` quarters (3 months each). |
| [`to_seconds`](#to_seconds) | Returns an `INTERVAL` of `double` seconds; fractions are kept to the microsecond. |
| [`to_timestamp`](#to_timestamp) | Returns the `TIMESTAMP WITH TIME ZONE` that is `sec` seconds (fractions allowed) after 1970-01-01 00:00:00 UTC. |
| [`to_weeks`](#to_weeks) | Returns an `INTERVAL` of `integer` weeks (7 days each). |
| [`to_years`](#to_years) | Returns an `INTERVAL` of `integer` years. |
| [`try_strptime`](#try_strptime) | Like `strptime`, parses `text` into a `TIMESTAMP` using `format`, but gives `NULL` when the text does not match instead of raising an error. |
| [`week`](#week) | The ISO 8601 week number (1 to 53) of `ts`. |
| [`weekday`](#weekday) | The day of the week of `ts`, from 0 for Sunday to 6 for Saturday; the same as `dayofweek`. |
| [`weekofyear`](#weekofyear) | The ISO 8601 week number of `ts`; the same as `week`. |
| [`year`](#year) | The year of `ts`. |
| [`yearweek`](#yearweek) | The ISO year and ISO week of `ts` as one number, `year * 100 + week`. |

## age

```text
age(timestamp1 TIMESTAMP, timestamp2 TIMESTAMP) → INTERVAL
age(timestamp1 TIMESTAMP) → INTERVAL
age(timestamp1 TIMESTAMP WITH TIME ZONE, timestamp2 TIMESTAMP WITH TIME ZONE) → INTERVAL
```

Returns the `INTERVAL` from `timestamp2` to `timestamp1`, in years, months and days. The result is negative when `timestamp1` is the earlier one.

```sql
SELECT age(TIMESTAMP '2024-06-15', TIMESTAMP '2020-02-01');
```

```text
4 years 4 months 14 days
```

## ago

```text
ago(i)
```

Returns the current timestamp minus the interval `i`. A string such as '2 days' is cast to an interval.

```sql
SELECT ago(INTERVAL '1 hour');
```

```text,no-check
2026-12-09 11:06:10.117283+00
```

```sql
SELECT ago('2 days');
```

```text,no-check
2026-12-07 12:06:10.12133+00
```

## century

```text
century(ts DATE) → BIGINT
century(ts TIMESTAMP) → BIGINT
century(ts TIMESTAMP WITH TIME ZONE) → BIGINT
century(ts INTERVAL) → BIGINT
```

The century of `ts`. Centuries start in years ending in 01, so 2000 is in the 20th century and 2001 in the 21st.

```sql
SELECT century(DATE '2001-01-01');
```

```text
21
```

## current_date

```text
current_date() → DATE
```

Returns the current date, in the time zone of the session. It stays the same for the whole transaction.

Also: `today`.

```sql
SELECT current_date;
```

```text,no-check
2026-12-09
```

## current_timestamp

```text
current_timestamp() → TIMESTAMP WITH TIME ZONE
```

Returns the current timestamp with time zone; the same as `get_current_timestamp()`. It stays the same for the whole transaction.

```sql
SELECT current_timestamp;
```

```text,no-check
2026-12-09 12:06:11.034244+00
```

## date_add

```text
date_add(date, interval)
```

Adds `interval` to `date`, the same as `date + interval`. A `DATE` plus an interval gives a `TIMESTAMP`.

```sql
SELECT date_add(DATE '1992-03-22', INTERVAL 5 DAY);
```

```text,no-check
1992-03-27 00:00:00
```

```sql
SELECT date_add(TIMESTAMP '1992-03-22 01:02:03', INTERVAL '1 month');
```

```text,no-check
1992-04-22 01:02:03
```

## date_diff

```text
date_diff(part VARCHAR, startdate DATE, enddate DATE) → BIGINT
date_diff(part VARCHAR, startdate TIMESTAMP, enddate TIMESTAMP) → BIGINT
date_diff(part VARCHAR, startdate TIMESTAMP WITH TIME ZONE, enddate TIMESTAMP WITH TIME ZONE) → BIGINT
date_diff(part VARCHAR, startdate TIME, enddate TIME) → BIGINT
```

Counts how many `part` boundaries (e.g. midnights for `'day'`, hour marks for `'hour'`) are crossed going from `startdate` to `enddate`. Compare `date_sub`, which counts only whole units.

Also: `datediff`.

```sql
SELECT date_diff(
    'hour', TIMESTAMP '2024-01-01 10:59', TIMESTAMP '2024-01-01 11:01'
);
```

```text
1
```

## date_part

```text
date_part(part_list VARCHAR[], ts TIMESTAMP) → STRUCT
date_part(part_list VARCHAR[], ts DATE) → STRUCT
date_part(part VARCHAR, ts TIMESTAMPTZ_NS) → DOUBLE
date_part(part_list VARCHAR[], ts INTERVAL) → STRUCT
date_part(part_list VARCHAR[], ts TIME) → STRUCT
date_part(part VARCHAR, ts TIMESTAMP WITH TIME ZONE) → DOUBLE
date_part(part_list VARCHAR[], ts TIMESTAMPTZ_NS) → STRUCT
date_part(part_list VARCHAR[], ts TIMESTAMP WITH TIME ZONE) → STRUCT
date_part(part VARCHAR, ts TIME_NS) → DOUBLE
date_part(part VARCHAR, ts TIME WITH TIME ZONE) → DOUBLE
date_part(part VARCHAR, ts TIMESTAMP_NS) → DOUBLE
date_part(part VARCHAR, ts TIMESTAMP) → DOUBLE
date_part(part VARCHAR, ts TIME) → DOUBLE
date_part(part VARCHAR, ts INTERVAL) → DOUBLE
date_part(part VARCHAR, ts DATE) → DOUBLE
date_part(part_list VARCHAR[], ts TIME_NS) → STRUCT
date_part(part_list VARCHAR[], ts TIME WITH TIME ZONE) → STRUCT
date_part(part_list VARCHAR[], ts TIMESTAMP_NS) → STRUCT
```

Returns the field named by `part` (such as `'year'`, `'month'` or `'dow'`) from `ts` as a number. The same as `EXTRACT(part FROM ts)`.

Also: `datepart`.

```sql
SELECT date_part('month', DATE '2024-11-05');
```

```text,no-check
11
```

## date_sub

```text
date_sub(part VARCHAR, startdate DATE, enddate DATE) → BIGINT
date_sub(part VARCHAR, startdate TIMESTAMP, enddate TIMESTAMP) → BIGINT
date_sub(part VARCHAR, startdate TIMESTAMP WITH TIME ZONE, enddate TIMESTAMP WITH TIME ZONE) → BIGINT
date_sub(part VARCHAR, startdate TIME, enddate TIME) → BIGINT
```

Counts the whole `part` units that fit between `startdate` and `enddate`. Unlike `date_diff`, a partial unit at the end is not counted.

Also: `datesub`.

```sql
SELECT date_sub('month', DATE '2024-01-31', DATE '2024-03-30');
```

```text
1
```

## date_trunc

```text
date_trunc(part VARCHAR, timestamp TIMESTAMP WITH TIME ZONE) → TIMESTAMP WITH TIME ZONE
date_trunc(part VARCHAR, timestamp DATE) → TIMESTAMP
date_trunc(part VARCHAR, timestamp INTERVAL) → INTERVAL
date_trunc(part VARCHAR, timestamp TIMESTAMP) → TIMESTAMP
date_trunc(part VARCHAR, timestamp TIMESTAMPTZ_NS) → TIMESTAMP WITH TIME ZONE
```

Rounds `timestamp` down to the start of the unit named by `part`, such as `'hour'`, `'day'` or `'month'`.

Also: `datetrunc`.

```sql
SELECT date_trunc('month', TIMESTAMP '2024-11-05 14:22:10');
```

```text,no-check
2024-11-01 00:00:00
```

## day

```text
day(ts DATE) → BIGINT
day(ts TIMESTAMP) → BIGINT
day(ts TIMESTAMP WITH TIME ZONE) → BIGINT
day(ts INTERVAL) → BIGINT
```

The day of the month (1 to 31) of `ts`.

```sql
SELECT day(DATE '2024-11-05');
```

```text
5
```

## dayname

```text
dayname(ts DATE) → VARCHAR
dayname(ts TIMESTAMP) → VARCHAR
dayname(ts TIMESTAMP WITH TIME ZONE) → VARCHAR
```

Returns the weekday of `ts` spelled out in English, e.g. `Monday`.

```sql
SELECT dayname(DATE '2024-11-05');
```

```text
Tuesday
```

## dayofmonth

```text
dayofmonth(ts DATE) → BIGINT
dayofmonth(ts TIMESTAMP) → BIGINT
dayofmonth(ts TIMESTAMP WITH TIME ZONE) → BIGINT
dayofmonth(ts INTERVAL) → BIGINT
```

The day of the month (1 to 31) of `ts`; the same as `day`.

```sql
SELECT dayofmonth(DATE '2024-02-29');
```

```text
29
```

## dayofweek

```text
dayofweek(ts DATE) → BIGINT
dayofweek(ts TIMESTAMP) → BIGINT
dayofweek(ts TIMESTAMP WITH TIME ZONE) → BIGINT
dayofweek(ts INTERVAL) → BIGINT
```

The day of the week of `ts` as a number, from 0 for Sunday to 6 for Saturday.

```sql
SELECT dayofweek(DATE '2024-11-09');
```

```text
6
```

## dayofyear

```text
dayofyear(ts DATE) → BIGINT
dayofyear(ts TIMESTAMP) → BIGINT
dayofyear(ts TIMESTAMP WITH TIME ZONE) → BIGINT
dayofyear(ts INTERVAL) → BIGINT
```

The day of the year of `ts`, counting 1 January as day 1.

```sql
SELECT dayofyear(DATE '2024-12-31');
```

```text
366
```

## days_in_month

```text
days_in_month(date)
```

Returns the number of days in the month of `date`.

```sql
SELECT days_in_month(DATE '2024-02-10');
```

```text,no-check
29
```

```sql
SELECT days_in_month(TIMESTAMP '2024-04-15 10:00:00');
```

```text,no-check
30
```

## decade

```text
decade(ts DATE) → BIGINT
decade(ts TIMESTAMP) → BIGINT
decade(ts TIMESTAMP WITH TIME ZONE) → BIGINT
decade(ts INTERVAL) → BIGINT
```

The decade of `ts`: the year divided by 10, rounded down (1987 gives 198).

```sql
SELECT decade(DATE '1987-06-01');
```

```text
198
```

## epoch

```text
epoch(temporal DATE) → DOUBLE
epoch(temporal TIMESTAMP) → DOUBLE
epoch(temporal TIMESTAMP WITH TIME ZONE) → DOUBLE
epoch(temporal TIME) → DOUBLE
epoch(temporal TIME WITH TIME ZONE) → DOUBLE
epoch(temporal INTERVAL) → DOUBLE
epoch(temporal TIMESTAMP_NS) → DOUBLE
epoch(temporal TIME_NS) → DOUBLE
```

Returns `temporal` as seconds since 1970-01-01 00:00:00 UTC, including any fraction. For an `INTERVAL`, the total length in seconds.

```sql
SELECT epoch(TIMESTAMP '1970-01-02 00:00:01.5');
```

```text
86401.5
```

## epoch_ms

```text
epoch_ms(temporal DATE) → BIGINT
epoch_ms(temporal TIMESTAMP) → BIGINT
epoch_ms(temporal TIMESTAMP WITH TIME ZONE) → BIGINT
epoch_ms(temporal TIMESTAMP_NS) → BIGINT
epoch_ms(temporal BIGINT) → TIMESTAMP
epoch_ms(temporal INTERVAL) → BIGINT
epoch_ms(temporal TIME) → BIGINT
epoch_ms(temporal TIME_NS) → BIGINT
epoch_ms(temporal TIME WITH TIME ZONE) → BIGINT
```

Returns `temporal` as whole milliseconds since 1970-01-01 00:00:00 UTC.

```sql
SELECT epoch_ms(TIMESTAMP '1970-01-01 00:00:02.25');
```

```text
2250
```

## epoch_ns

```text
epoch_ns(temporal DATE) → BIGINT
epoch_ns(temporal TIMESTAMP) → BIGINT
epoch_ns(temporal TIMESTAMP WITH TIME ZONE) → BIGINT
epoch_ns(temporal TIMESTAMP_NS) → BIGINT
epoch_ns(temporal TIMESTAMPTZ_NS) → BIGINT
epoch_ns(temporal INTERVAL) → BIGINT
epoch_ns(temporal TIME) → BIGINT
epoch_ns(temporal TIME_NS) → BIGINT
epoch_ns(temporal TIME WITH TIME ZONE) → BIGINT
```

Returns `temporal` as whole nanoseconds since 1970-01-01 00:00:00 UTC.

```sql
SELECT epoch_ns(TIMESTAMP '1970-01-01 00:00:01');
```

```text
1000000000
```

## epoch_us

```text
epoch_us(temporal DATE) → BIGINT
epoch_us(temporal TIMESTAMP) → BIGINT
epoch_us(temporal TIMESTAMP WITH TIME ZONE) → BIGINT
epoch_us(temporal TIMESTAMP_NS) → BIGINT
epoch_us(temporal INTERVAL) → BIGINT
epoch_us(temporal TIME) → BIGINT
epoch_us(temporal TIME_NS) → BIGINT
epoch_us(temporal TIME WITH TIME ZONE) → BIGINT
```

Returns `temporal` as whole microseconds since 1970-01-01 00:00:00 UTC.

```sql
SELECT epoch_us(TIMESTAMP '1970-01-01 00:00:01');
```

```text
1000000
```

## era

```text
era(ts DATE) → BIGINT
era(ts TIMESTAMP) → BIGINT
era(ts TIMESTAMP WITH TIME ZONE) → BIGINT
era(ts INTERVAL) → BIGINT
```

The era of `ts`: 1 for dates in the Common Era (AD), 0 for dates before it (BC).

```sql
SELECT era(DATE '2024-01-01');
```

```text
1
```

## get_current_timestamp

```text
get_current_timestamp() → TIMESTAMP WITH TIME ZONE
```

Returns the start time of the current transaction as a `TIMESTAMP WITH TIME ZONE`. Every call in the same transaction gives the same value.

Also: `now`, `transaction_timestamp`.

```sql
SELECT get_current_timestamp() = transaction_timestamp();
```

```text,no-check
true
```

## hour

```text
hour(ts DATE) → BIGINT
hour(ts TIMESTAMP) → BIGINT
hour(ts TIMESTAMP WITH TIME ZONE) → BIGINT
hour(ts TIME) → BIGINT
hour(ts TIME WITH TIME ZONE) → BIGINT
hour(ts INTERVAL) → BIGINT
hour(ts TIMESTAMP_NS) → BIGINT
hour(ts TIME_NS) → BIGINT
```

The hour (0 to 23) of `ts`.

```sql
SELECT hour(TIMESTAMP '2024-05-01 07:45:00');
```

```text
7
```

## isodow

```text
isodow(ts DATE) → BIGINT
isodow(ts TIMESTAMP) → BIGINT
isodow(ts TIMESTAMP WITH TIME ZONE) → BIGINT
isodow(ts INTERVAL) → BIGINT
```

The ISO day of the week of `ts`, from 1 for Monday to 7 for Sunday.

```sql
SELECT isodow(DATE '2024-11-03');
```

```text
7
```

## isoyear

```text
isoyear(ts DATE) → BIGINT
isoyear(ts TIMESTAMP) → BIGINT
isoyear(ts TIMESTAMP WITH TIME ZONE) → BIGINT
isoyear(ts INTERVAL) → BIGINT
```

The ISO 8601 week-numbering year of `ts`. Near New Year it can differ from the calendar year: 2021-01-01 belongs to ISO year 2020.

```sql
SELECT isoyear(DATE '2021-01-01');
```

```text
2020
```

## julian

```text
julian(ts DATE) → DOUBLE
julian(ts TIMESTAMP) → DOUBLE
julian(ts TIMESTAMP WITH TIME ZONE) → DOUBLE
julian(ts INTERVAL) → DOUBLE
```

Returns the Julian Day number of `ts` as a `DOUBLE`, with the time of day as a fraction.

```sql
SELECT julian(DATE '2000-01-01');
```

```text
2451545.0
```

## last_day

```text
last_day(ts DATE) → DATE
last_day(ts TIMESTAMP) → DATE
last_day(ts TIMESTAMP WITH TIME ZONE) → DATE
```

Returns the date of the final day of the month that `ts` falls in.

```sql
SELECT last_day(DATE '2024-02-10');
```

```text
2024-02-29
```

## make_date

```text
make_date(year BIGINT, month BIGINT, day BIGINT) → DATE
make_date(INTEGER) → DATE
make_date(date-struct STRUCT("year" BIGINT, "month" BIGINT, "day" BIGINT)) → DATE
```

- `make_date(year BIGINT, month BIGINT, day BIGINT) → DATE`: Builds a `DATE` from the numbers `year`, `month` and `day`.
- `make_date(date-struct STRUCT("year" BIGINT, "month" BIGINT, "day" BIGINT)) → DATE`: Builds a `DATE` from a struct with the fields `year`, `month` and `day`.

```sql
SELECT make_date(2025, 2, 28);
```

```text
2025-02-28
```

```sql
SELECT make_date({'year': 2023, 'month': 6, 'day': 1});
```

```text
2023-06-01
```

## make_time

```text
make_time(hour BIGINT, minute BIGINT, seconds DOUBLE) → TIME
```

Builds a `TIME` from `hour`, `minute` and `seconds`; `seconds` may have a fractional part.

```sql
SELECT make_time(8, 15, 30.5);
```

```text
08:15:30.5
```

## make_timestamp

```text
make_timestamp(year BIGINT, month BIGINT, day BIGINT, hour BIGINT, minute BIGINT, seconds DOUBLE) → TIMESTAMP
make_timestamp(year BIGINT) → TIMESTAMP
```

Builds a `TIMESTAMP` from its six parts; `seconds` may have a fractional part.

```sql
SELECT make_timestamp(2025, 2, 28, 23, 59, 59.75);
```

```text
2025-02-28 23:59:59.75
```

## make_timestamp_ms

```text
make_timestamp_ms(nanos BIGINT) → TIMESTAMP
```

Returns the `TIMESTAMP` that is the given number of milliseconds after 1970-01-01 00:00:00.

```sql
SELECT make_timestamp_ms(1700000000000);
```

```text
2023-11-14 22:13:20
```

## make_timestamp_ns

```text
make_timestamp_ns(nanos BIGINT) → TIMESTAMP_NS
```

Returns the `TIMESTAMP_NS` that is `nanos` nanoseconds after 1970-01-01 00:00:00.

```sql
SELECT make_timestamp_ns(1700000000123456789);
```

```text
2023-11-14 22:13:20.123456789
```

## microsecond

```text
microsecond(ts DATE) → BIGINT
microsecond(ts TIMESTAMP) → BIGINT
microsecond(ts TIMESTAMP WITH TIME ZONE) → BIGINT
microsecond(ts TIME) → BIGINT
microsecond(ts TIME WITH TIME ZONE) → BIGINT
microsecond(ts INTERVAL) → BIGINT
microsecond(ts TIMESTAMP_NS) → BIGINT
microsecond(ts TIME_NS) → BIGINT
```

The seconds of `ts` in microseconds, including the whole seconds: 12.345678 seconds gives 12345678.

```sql
SELECT microsecond(TIMESTAMP '2024-05-01 07:45:12.345678');
```

```text
12345678
```

## millennium

```text
millennium(ts DATE) → BIGINT
millennium(ts TIMESTAMP) → BIGINT
millennium(ts TIMESTAMP WITH TIME ZONE) → BIGINT
millennium(ts INTERVAL) → BIGINT
```

The millennium of `ts`. Millennia start in years ending in 001, so 2000 is in the 2nd and 2001 in the 3rd.

```sql
SELECT millennium(DATE '2001-01-01');
```

```text
3
```

## millisecond

```text
millisecond(ts DATE) → BIGINT
millisecond(ts TIMESTAMP) → BIGINT
millisecond(ts TIMESTAMP WITH TIME ZONE) → BIGINT
millisecond(ts TIME) → BIGINT
millisecond(ts TIME WITH TIME ZONE) → BIGINT
millisecond(ts INTERVAL) → BIGINT
millisecond(ts TIMESTAMP_NS) → BIGINT
millisecond(ts TIME_NS) → BIGINT
```

The seconds of `ts` in milliseconds, including the whole seconds: 12.345 seconds gives 12345.

```sql
SELECT millisecond(TIMESTAMP '2024-05-01 07:45:12.345678');
```

```text
12345
```

## minute

```text
minute(ts DATE) → BIGINT
minute(ts TIMESTAMP) → BIGINT
minute(ts TIMESTAMP WITH TIME ZONE) → BIGINT
minute(ts TIME) → BIGINT
minute(ts TIME WITH TIME ZONE) → BIGINT
minute(ts INTERVAL) → BIGINT
minute(ts TIMESTAMP_NS) → BIGINT
minute(ts TIME_NS) → BIGINT
```

The minute (0 to 59) of `ts`.

```sql
SELECT minute(TIMESTAMP '2024-05-01 07:45:12');
```

```text
45
```

## month

```text
month(ts DATE) → BIGINT
month(ts TIMESTAMP) → BIGINT
month(ts TIMESTAMP WITH TIME ZONE) → BIGINT
month(ts INTERVAL) → BIGINT
```

The month (1 to 12) of `ts`.

```sql
SELECT month(DATE '2024-05-01');
```

```text
5
```

## monthname

```text
monthname(ts DATE) → VARCHAR
monthname(ts TIMESTAMP) → VARCHAR
monthname(ts TIMESTAMP WITH TIME ZONE) → VARCHAR
```

Returns the month of `ts` spelled out in English, e.g. `January`.

```sql
SELECT monthname(DATE '2024-05-01');
```

```text
May
```

## nanosecond

```text
nanosecond(tsns DATE) → BIGINT
nanosecond(tsns TIMESTAMP) → BIGINT
nanosecond(tsns TIMESTAMP WITH TIME ZONE) → BIGINT
nanosecond(tsns TIME) → BIGINT
nanosecond(tsns TIME WITH TIME ZONE) → BIGINT
nanosecond(tsns INTERVAL) → BIGINT
nanosecond(tsns TIMESTAMP_NS) → BIGINT
nanosecond(tsns TIME_NS) → BIGINT
```

The seconds of `tsns` in nanoseconds, including the whole seconds: 12.5 seconds gives 12500000000.

```sql
SELECT nanosecond(TIMESTAMP_NS '2024-05-01 07:45:12.123456789');
```

```text
12123456789
```

## normalized_interval

```text
normalized_interval(interval INTERVAL) → INTERVAL
```

Rewrites `interval` so that excess hours carry into days and excess days into months (30 days to a month), giving an equal but tidier `INTERVAL`.

```sql
SELECT normalized_interval(INTERVAL '50 hours');
```

```text
2 days 02:00:00
```

## quarter

```text
quarter(ts DATE) → BIGINT
quarter(ts TIMESTAMP) → BIGINT
quarter(ts TIMESTAMP WITH TIME ZONE) → BIGINT
quarter(ts INTERVAL) → BIGINT
```

The quarter (1 to 4) of the year that `ts` falls in.

```sql
SELECT quarter(DATE '2024-08-15');
```

```text
3
```

## second

```text
second(ts DATE) → BIGINT
second(ts TIMESTAMP) → BIGINT
second(ts TIMESTAMP WITH TIME ZONE) → BIGINT
second(ts TIME) → BIGINT
second(ts TIME WITH TIME ZONE) → BIGINT
second(ts INTERVAL) → BIGINT
second(ts TIMESTAMP_NS) → BIGINT
second(ts TIME_NS) → BIGINT
```

The seconds (0 to 59) of `ts`, without the fraction.

```sql
SELECT second(TIMESTAMP '2024-05-01 07:45:12.345678');
```

```text
12
```

## strftime

```text
strftime(data DATE, format VARCHAR) → VARCHAR
strftime(data VARCHAR, format DATE) → VARCHAR
strftime(data TIMESTAMP, format VARCHAR) → VARCHAR
strftime(data VARCHAR, format TIMESTAMP) → VARCHAR
strftime(data TIMESTAMP_NS, format VARCHAR) → VARCHAR
strftime(data VARCHAR, format TIMESTAMP_NS) → VARCHAR
strftime(data TIMESTAMP WITH TIME ZONE, format VARCHAR) → VARCHAR
strftime(data VARCHAR, format TIMESTAMP WITH TIME ZONE) → VARCHAR
```

Formats `data` (a date or timestamp) as text, following the `%` specifiers in `format`.

```sql
SELECT strftime(DATE '2023-07-04', '%A %d/%m/%Y');
```

```text
Tuesday 04/07/2023
```

```sql
SELECT strftime(TIMESTAMP '2023-07-04 18:05:00', '%H:%M on %b %-d');
```

```text
18:05 on Jul 4
```

## strptime

```text
strptime(text VARCHAR, format VARCHAR) → TIMESTAMP
strptime(text VARCHAR, format-list VARCHAR[]) → TIMESTAMP
```

- `strptime(text VARCHAR, format VARCHAR) → TIMESTAMP`: Parses `text` into a `TIMESTAMP` using the `%` specifiers in `format`. Text that does not match is an error; `try_strptime` gives `NULL` instead.
- `strptime(text VARCHAR, format-list VARCHAR[]) → TIMESTAMP`: Parses `text` into a `TIMESTAMP`, trying each format in `format-list` in turn and using the first that matches. If none match it is an error; `try_strptime` gives `NULL` instead.

```sql
SELECT strptime('2024-03-15 09:30', '%Y-%m-%d %H:%M');
```

```text
2024-03-15 09:30:00
```

```sql
SELECT strptime('15.03.2024', ['%Y-%m-%d', '%d.%m.%Y']);
```

```text
2024-03-15 00:00:00
```

## time_bucket

```text
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMP WITH TIME ZONE, origin TIMESTAMP WITH TIME ZONE) → TIMESTAMP WITH TIME ZONE
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMPTZ_NS, timezone VARCHAR) → TIMESTAMP WITH TIME ZONE
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMP WITH TIME ZONE, offset INTERVAL) → TIMESTAMP WITH TIME ZONE
time_bucket(bucket_width INTERVAL, timestamp DATE, origin DATE) → DATE
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMP WITH TIME ZONE, timezone VARCHAR) → TIMESTAMP WITH TIME ZONE
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMPTZ_NS) → TIMESTAMP WITH TIME ZONE
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMPTZ_NS, offset INTERVAL) → TIMESTAMP WITH TIME ZONE
time_bucket(bucket_width INTERVAL, timestamp DATE, offset INTERVAL) → DATE
time_bucket(bucket_width INTERVAL, timestamp TIME, offset INTERVAL) → TIME
time_bucket(bucket_width INTERVAL, timestamp TIME, origin TIME) → TIME
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMP) → TIMESTAMP
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMP, offset INTERVAL) → TIMESTAMP
time_bucket(bucket_width INTERVAL, timestamp TIME) → TIME
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMP, origin TIMESTAMP) → TIMESTAMP
time_bucket(bucket_width INTERVAL, timestamp DATE) → DATE
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMPTZ_NS, origin TIMESTAMP WITH TIME ZONE) → TIMESTAMP WITH TIME ZONE
time_bucket(bucket_width INTERVAL, timestamp TIMESTAMP WITH TIME ZONE) → TIMESTAMP WITH TIME ZONE
```

Rounds `timestamp` down to the start of the bucket of size `bucket_width` that holds it. Buckets are counted from `origin`; when it is left out, they start at 2000-01-03 (a Monday), or at 2000-01-01 when `bucket_width` is in months or years.

```sql
SELECT time_bucket(
    INTERVAL '1 hour', TIMESTAMP '2024-05-01 07:52:00',
    TIMESTAMP '2024-05-01 00:30:00'
);
```

```text,no-check
2024-05-01 07:30:00
```

## timetz_byte_comparable

```text
timetz_byte_comparable(time_tz TIME WITH TIME ZONE) → UBIGINT
```

Turns `time_tz` into a `UBIGINT` key whose order is the order of the UTC instant the value stands for, so keys can be compared as plain integers.

```sql
SELECT timetz_byte_comparable(TIMETZ '07:00:00+00:00')
    < timetz_byte_comparable(TIMETZ '10:00:00+02:00');
```

```text
true
```

## timezone

```text
timezone(ts DATE) → BIGINT
timezone(ts TIMESTAMP) → BIGINT
timezone(ts TIMESTAMP WITH TIME ZONE) → BIGINT
timezone(ts TIME) → BIGINT
timezone(ts TIME WITH TIME ZONE) → BIGINT
timezone(ts INTERVAL) → BIGINT
timezone(ts TIMESTAMP_NS) → BIGINT
timezone(ts TIME_NS) → BIGINT
timezone(ts INTERVAL, TIME WITH TIME ZONE) → TIME WITH TIME ZONE
```

The time zone offset of `ts` in seconds east of UTC. A plain `TIMESTAMP` gives 0.

```sql
SELECT timezone(TIMETZ '10:00:00+05:30');
```

```text
19800
```

## timezone_hour

```text
timezone_hour(ts DATE) → BIGINT
timezone_hour(ts TIMESTAMP) → BIGINT
timezone_hour(ts TIMESTAMP WITH TIME ZONE) → BIGINT
timezone_hour(ts TIME) → BIGINT
timezone_hour(ts TIME WITH TIME ZONE) → BIGINT
timezone_hour(ts INTERVAL) → BIGINT
timezone_hour(ts TIMESTAMP_NS) → BIGINT
timezone_hour(ts TIME_NS) → BIGINT
```

The hours part of the time zone offset of `ts`.

```sql
SELECT timezone_hour(TIMETZ '10:00:00+05:30');
```

```text
5
```

## timezone_minute

```text
timezone_minute(ts DATE) → BIGINT
timezone_minute(ts TIMESTAMP) → BIGINT
timezone_minute(ts TIMESTAMP WITH TIME ZONE) → BIGINT
timezone_minute(ts TIME) → BIGINT
timezone_minute(ts TIME WITH TIME ZONE) → BIGINT
timezone_minute(ts INTERVAL) → BIGINT
timezone_minute(ts TIMESTAMP_NS) → BIGINT
timezone_minute(ts TIME_NS) → BIGINT
```

The minutes part of the time zone offset of `ts`; negative for offsets west of UTC.

```sql
SELECT timezone_minute(TIMETZ '10:00:00-03:45');
```

```text
-45
```

## to_centuries

```text
to_centuries(integer INTEGER) → INTERVAL
to_centuries(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` centuries (100 years each).

```sql
SELECT to_centuries(2);
```

```text
200 years
```

## to_days

```text
to_days(integer INTEGER) → INTERVAL
to_days(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` days.

```sql
SELECT to_days(10);
```

```text
10 days
```

## to_decades

```text
to_decades(integer INTEGER) → INTERVAL
to_decades(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` decades (10 years each).

```sql
SELECT to_decades(3);
```

```text
30 years
```

## to_hours

```text
to_hours(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` hours.

```sql
SELECT to_hours(36);
```

```text
36:00:00
```

## to_microseconds

```text
to_microseconds(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` microseconds.

```sql
SELECT to_microseconds(1500);
```

```text
00:00:00.0015
```

## to_millennia

```text
to_millennia(integer INTEGER) → INTERVAL
to_millennia(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` millennia (1000 years each).

```sql
SELECT to_millennia(2);
```

```text
2000 years
```

## to_milliseconds

```text
to_milliseconds(double DOUBLE) → INTERVAL
```

Returns an `INTERVAL` of `double` milliseconds; fractions are kept to the microsecond.

```sql
SELECT to_milliseconds(2500.5);
```

```text
00:00:02.5005
```

## to_minutes

```text
to_minutes(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` minutes.

```sql
SELECT to_minutes(90);
```

```text
01:30:00
```

## to_months

```text
to_months(integer INTEGER) → INTERVAL
to_months(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` months.

```sql
SELECT to_months(18);
```

```text
1 year 6 months
```

## to_quarters

```text
to_quarters(integer INTEGER) → INTERVAL
to_quarters(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` quarters (3 months each).

```sql
SELECT to_quarters(3);
```

```text
9 months
```

## to_seconds

```text
to_seconds(double DOUBLE) → INTERVAL
```

Returns an `INTERVAL` of `double` seconds; fractions are kept to the microsecond.

```sql
SELECT to_seconds(90.25);
```

```text
00:01:30.25
```

## to_timestamp

```text
to_timestamp(sec DOUBLE) → TIMESTAMP WITH TIME ZONE
```

Returns the `TIMESTAMP WITH TIME ZONE` that is `sec` seconds (fractions allowed) after 1970-01-01 00:00:00 UTC.

```sql
SELECT to_timestamp(1700000000.25);
```

```text
2023-11-14 22:13:20.25+00
```

## to_weeks

```text
to_weeks(integer INTEGER) → INTERVAL
to_weeks(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` weeks (7 days each).

```sql
SELECT to_weeks(3);
```

```text
21 days
```

## to_years

```text
to_years(integer INTEGER) → INTERVAL
to_years(integer BIGINT) → INTERVAL
```

Returns an `INTERVAL` of `integer` years.

```sql
SELECT to_years(2);
```

```text
2 years
```

## try_strptime

```text
try_strptime(text VARCHAR, format VARCHAR) → TIMESTAMP
try_strptime(text VARCHAR, format VARCHAR[]) → TIMESTAMP
```

Like `strptime`, parses `text` into a `TIMESTAMP` using `format`, but gives `NULL` when the text does not match instead of raising an error.

```sql
SELECT try_strptime('2024/12/25', '%Y/%m/%d');
```

```text
2024-12-25 00:00:00
```

```sql
SELECT try_strptime('not a date', '%Y-%m-%d');
```

```text
NULL
```

## week

```text
week(ts DATE) → BIGINT
week(ts TIMESTAMP) → BIGINT
week(ts TIMESTAMP WITH TIME ZONE) → BIGINT
week(ts INTERVAL) → BIGINT
```

The ISO 8601 week number (1 to 53) of `ts`. Weeks start on Monday, and the first days of January can fall in the last week of the previous year (and late December in week 1).

```sql
SELECT week(DATE '2024-12-30');
```

```text
1
```

## weekday

```text
weekday(ts DATE) → BIGINT
weekday(ts TIMESTAMP) → BIGINT
weekday(ts TIMESTAMP WITH TIME ZONE) → BIGINT
weekday(ts INTERVAL) → BIGINT
```

The day of the week of `ts`, from 0 for Sunday to 6 for Saturday; the same as `dayofweek`.

```sql
SELECT weekday(DATE '2024-11-03');
```

```text
0
```

## weekofyear

```text
weekofyear(ts DATE) → BIGINT
weekofyear(ts TIMESTAMP) → BIGINT
weekofyear(ts TIMESTAMP WITH TIME ZONE) → BIGINT
weekofyear(ts INTERVAL) → BIGINT
```

The ISO 8601 week number of `ts`; the same as `week`.

```sql
SELECT weekofyear(DATE '2024-01-01');
```

```text
1
```

## year

```text
year(ts DATE) → BIGINT
year(ts TIMESTAMP) → BIGINT
year(ts TIMESTAMP WITH TIME ZONE) → BIGINT
year(ts INTERVAL) → BIGINT
```

The year of `ts`.

```sql
SELECT year(DATE '2024-01-01');
```

```text
2024
```

## yearweek

```text
yearweek(ts DATE) → BIGINT
yearweek(ts TIMESTAMP) → BIGINT
yearweek(ts TIMESTAMP WITH TIME ZONE) → BIGINT
yearweek(ts INTERVAL) → BIGINT
```

The ISO year and ISO week of `ts` as one number, `year * 100 + week`.

```sql
SELECT yearweek(DATE '2024-12-30');
```

```text
202501
```
