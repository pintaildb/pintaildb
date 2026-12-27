# Linear regression

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

Linear regression predicts a number, such as a price, as a sum of the inputs, each times a weight. Ridge regression is the
same with a penalty on large weights, for inputs that say nearly the same.

The examples use a table of houses whose
price follows from their area, rooms and city, with some noise:

```sql
CREATE TABLE houses AS
SELECT i AS id, 50 + i * 37 % 100 AS area, 1 + i % 5 AS rooms,
       ['Bern', 'Lyon', 'Oslo'][1 + i % 3] AS city,
       3000.0 * (50 + i * 37 % 100) + 10000 * (1 + i % 5) + 20000 * (i % 3) + (
           i * 7919 % 2001 - 1000
       ) AS price
FROM range(10000) t(i);
```

## Fit, predict and judge

`linear_regression(y, x)` is an aggregate: it takes the value to predict and a list of inputs, and gives a model. A model
is an ordinary value that a table can keep. `ml_split` holds back some rows, to judge the model on rows it has not seen.

```sql
CREATE TABLE models AS
SELECT 'price' AS name, linear_regression(price, [area, rooms]) AS model
FROM houses WHERE ml_split(id, 0.8);

SELECT round(rmse(price, p)) AS rmse, round(r2_score(price, p), 3) AS r2
FROM (SELECT price, linear_predict(model, [area, rooms]) AS p
      FROM houses, models WHERE name = 'price' AND NOT ml_split(id, 0.8));
```

```text
rmse|r2
16416.0|0.967
```

The model does not know the city yet. `one_hot` turns a category into a list with a 1 in its place, which joins the other
inputs with `||`:

```sql
CREATE TABLE better AS
SELECT linear_regression(
    price, [area, rooms] || one_hot(city, ['Bern', 'Lyon', 'Oslo'])
) AS model
FROM houses
WHERE ml_split(id, 0.8);

SELECT round(rmse(price, p)) AS rmse, round(r2_score(price, p), 3) AS r2
FROM (
    SELECT price,
           linear_predict(
               model, [area, rooms] || one_hot(city, ['Bern', 'Lyon', 'Oslo'])
           ) AS p
    FROM houses, better
    WHERE NOT ml_split(id, 0.8)
);
```

```text
rmse|r2
575.0|1.0
```

With `GROUP BY` there is a model for each group:

```sql
SELECT city, round(m.weights[1]) AS per_area, round(m.r2, 3) AS r2
FROM (
    SELECT city, linear_regression(price, [area, rooms]) AS m
    FROM houses
    GROUP BY city
)
ORDER BY city;
```

```text
city|per_area|r2
Bern|3000.0|1.0
Lyon|3000.0|1.0
Oslo|3000.0|1.0
```

## Functions and model

| Function | What it gives |
|---|---|
| `linear_regression(y, x)` | the model that fits best by least squares |
| `ridge_regression(y, x, alpha)` | the same with `alpha` times the sum of the squared weights as a penalty, for inputs that say nearly the same |
| `linear_predict(model, x)` | `intercept + weights · x` |

A model is a `STRUCT` with these fields:

| Field | Meaning |
|---|---|
| `intercept`, `weights` | the prediction for inputs of 0, and what one more of each input adds to it |
| `n` | how many rows it was fitted on |
| `rank` | how many inputs say something of their own; one that follows from those before it gets the weight 0 |
| `r2` | how much of the variation of `y` it explains on those rows: 1 is all; `NULL` if `y` doesn't vary |

- Rows with a `NULL` in `y` or in an input are left out. NaN and infinity are errors.
- A model has 1000 inputs at most.
- With one input, `regr_slope`, `regr_intercept` and `regr_r2` are much faster.
- A fit gives the same digits on every run, with any number of threads and in any order of the rows.

`ml_split`, `one_hot` and scaling are described in [Preparing inputs](preparation.md), which also has an example of
`ridge_regression`; `rmse` and `r2_score` are in [Metrics](metrics.md).
