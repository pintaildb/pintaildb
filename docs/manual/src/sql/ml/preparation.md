# Preparing inputs

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

| Function | What it gives |
|---|---|
| `ml_split(key, fraction, seed := 0)` | `TRUE` for about `fraction` (0 to 1) of the keys |
| `one_hot(value, categories)` | a list of 0 and 1 with a place for each category; all 0 for a value that isn't one, `NULL` for `NULL` |
| `fit_scaler(x)` | an aggregate: a `STRUCT` with the `mean` and the `std` (standard deviation) of each input |
| `scale(scaler, x)` | `(x - mean) / std` of each input, and 0 where `std` is 0 |

`ml_split` goes by the key, so a row stays on its side when the query runs again or the table grows. To keep all rows of a
customer together, give the customer as the key. Another `seed` gives another split.

Whole numbers from 0 up are on the same side whatever integer type they have. A negative one can change sides with its
type, and so can a number kept as `DOUBLE` or text. Where a key may have another type, as in an export of the table, give
it the same one in both places: `ml_split(id::BIGINT, 0.8)`.

[Linear regression](linear-regression.md) doesn't need scaled inputs. For ridge regression, scaling makes the penalty the
same for all of them. On a table of houses:

```sql
CREATE TABLE houses AS
SELECT i AS id, 50 + i * 37 % 100 AS area, 1 + i % 5 AS rooms,
       ['Bern', 'Lyon', 'Oslo'][1 + i % 3] AS city,
       3000.0 * (50 + i * 37 % 100) + 10000 * (1 + i % 5) + 20000 * (i % 3) + (
           i * 7919 % 2001 - 1000
       ) AS price
FROM range(10000) t(i);
```

```sql
CREATE TABLE scalers AS SELECT fit_scaler([area, rooms]) AS scaler FROM houses;

SELECT list_transform(
    ridge_regression(price, scale(scaler, [area, rooms]), 1.0).weights,
    lambda w: round(w)
) AS weights
FROM houses, scalers;
```

```text
weights
[86592.0, 14140.0]
```
