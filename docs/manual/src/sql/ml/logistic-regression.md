# Logistic regression

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

Logistic regression learns how likely something is. `logistic_regression(label, x)` gives the model, `logistic_proba` the
probability, and `logistic_predict` whether it is at least one half:

```sql
CREATE TABLE visits AS
SELECT i AS id, i * 37 % 60 AS minutes, i * 53 % 7 AS pages,
       (i * 37 % 60) + 5 * (i * 53 % 7) + i * 7919 % 41 > 65 AS bought
FROM range(5000) t(i);

CREATE TABLE buyers AS
SELECT logistic_regression(bought, [minutes, pages]) AS model
FROM visits
WHERE ml_split(id, 0.8);

SELECT round(logistic_proba(model, [20, 3]), 3) AS short_visit,
       round(logistic_proba(model, [50, 5]), 3) AS long_visit
FROM buyers;

SELECT round(
    accuracy(bought, logistic_predict(model, [minutes, pages])), 2
) AS accuracy,
       round(
           roc_auc(bought, logistic_proba(model, [minutes, pages])), 2
       ) AS roc_auc
FROM visits, buyers
WHERE NOT ml_split(id, 0.8);
```

```text
short_visit|long_visit
0.188|0.985
accuracy|roc_auc
0.84|0.94
```

| Function | What it gives |
|---|---|
| `logistic_regression(label, x)` | a model of how likely the label is `TRUE`; the label is a `BOOLEAN`, or a number that is 0 or 1. With a text as the label, a model of [several classes](#several-classes) |
| `logistic_regression(label, x, alpha)` | the same with another penalty: `alpha / 2` times the sum of the squared weights. It is 1 if not given, and 0 is none |
| `logistic_predict(model, x)` | `TRUE` or `FALSE`, the more likely one |
| `logistic_proba(model, x)` | the probability of `TRUE` |

| Field | Meaning |
|---|---|
| `intercept`, `weights` | the logarithm of the odds for inputs of 0, and what one more of each input adds to it |
| `n` | how many rows it was fitted on |
| `iterations`, `converged` | how many times the rows were read, and whether the weights settled |

- A label that is a number other than 0 and 1 is an error, as it most often stands for a class: `label::VARCHAR` gives a
  model of several classes, and `label > 0` one of yes or no.
- If a line separates the labels without an error and `alpha` is 0, no weights are the best: `converged` is `FALSE`. Give
  a penalty then.
- The model is `NULL` where all labels are the same.
- A fit leaves out rows with a `NULL` in the label or in an input, and a prediction gives `NULL` where an input is `NULL`.
  NaN and infinity are errors in both. A model has 1000 inputs at most.
- As a window function, `logistic_regression(...) OVER (PARTITION BY ...)` works. With an `ORDER BY` whose frame grows
  from row to row it is an error, as each row would need a fit of its own.
- The penalty treats inputs by their size. Where the units differ, scale the inputs first ([Preparing
  inputs](preparation.md)).
- The rows are read several times. Those that don't fit into half of `memory_limit` wait in the temporary directory, which
  takes longer. The newest rows of each group stay in memory, up to 2048 of them or 1 MB for each thread. So thousands of
  groups can end with an out-of-memory error: raise `memory_limit` or lower `threads` then, or fit fewer groups at a time.
  On 8 threads, groups too small to go to files can need three times the size of their rows, at 8 bytes for the label and
  for each input.

## Several classes

With texts as labels, `logistic_regression` learns how likely each of them is, for two classes or more:

```sql
CREATE TABLE trips AS
SELECT i AS id, i * 37 % 40 AS km, i * 53 % 5 AS bags,
       CASE
         WHEN i * 37 % 40 + i * 7919 % 13 < 14 THEN 'walk'
         WHEN i * 37 % 40 + 6 * (i * 53 % 5) + i * 71 % 17 < 40 THEN 'bus'
         ELSE 'taxi' END AS taken
FROM range(4000) t(i);

CREATE TABLE travellers AS
SELECT logistic_regression(taken, [km, bags]) AS model
FROM trips
WHERE ml_split(id, 0.8);

SELECT logistic_predict(model, [2, 1]) AS near,
       logistic_predict(model, [15, 0]) AS middle,
       round(logistic_proba(model, [22, 2])['taxi'], 2) AS taxi
FROM travellers;
```

```text
near|middle|taxi
walk|bus|0.71
```

| Function | What it gives |
|---|---|
| `logistic_regression(label, x)`, `logistic_regression(label, x, alpha)` | a model of how likely each text is |
| `logistic_predict(model, x)` | the most likely class |
| `logistic_proba(model, x)` | a map from each class to its probability |

| Field | Meaning |
|---|---|
| `classes` | the labels, sorted |
| `intercept`, `weights` | for each class, what an input adds to its score; the class with the highest score is the most likely one. The numbers of an input add up to 0 over the classes |
| `n`, `iterations`, `converged` | as above |

- Whole numbers as classes need a cast: `logistic_regression(grade::VARCHAR, x)`. The predictions are texts then.
- Two texts give the same probabilities as a `BOOLEAN`.
- The number of classes less 1, times the number of inputs plus 1, can be 2000 at most: 20 classes with 100 inputs, for
  example. The time for a row grows with the square of that number.

`ml_split` is described in [Preparing inputs](preparation.md), and `accuracy` and `roc_auc` in [Metrics](metrics.md).
