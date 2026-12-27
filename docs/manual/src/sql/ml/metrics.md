# Metrics

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

Metrics judge the predictions of a model. They are aggregates.

The true value comes first and the prediction second. Rows with a `NULL` in either are left out, and a metric that would
divide by zero is `NULL`.

| Function | What it gives |
|---|---|
| `mse(y, p)`, `rmse(y, p)` | the average squared error, and its square root |
| `mae(y, p)` | the average error without its sign |
| `r2_score(y, p)` | the share of the variation of `y` that the prediction explains |
| `accuracy(label, p)` | the share of the rows predicted right |
| `precision_score(label, p)` | of the rows predicted `TRUE`, the share that is |
| `recall_score(label, p)` | of the rows that are `TRUE`, the share predicted so |
| `f1_score(label, p)` | the harmonic mean of these two |
| `log_loss(label, probability)` | the average of `-ln` of the probability given to what is true, which is kept 1e-15 away from 0 and 1 |
| `roc_auc(label, score)` | how likely a `TRUE` row has a higher score than a `FALSE` one |

Labels are `BOOLEAN`, or numbers of any type where 0 is `FALSE`.

```sql
CREATE TABLE answers(spam BOOLEAN, score DOUBLE);
INSERT INTO answers VALUES
    (true, 0.9), (true, 0.6), (true, 0.3), (false, 0.4), (false, 0.2),
    (false, 0.1);

SELECT round(accuracy(spam, score > 0.5), 3) AS accuracy,
       precision_score(spam, score > 0.5) AS precision,
       round(recall_score(spam, score > 0.5), 3) AS recall,
       round(roc_auc(spam, score), 3) AS roc_auc
FROM answers;
```

```text
accuracy|precision|recall|roc_auc
0.833|1.0|0.667|0.889
```

A confusion matrix is a count of each pair:

```sql
SELECT spam, score > 0.5 AS predicted, count(*) AS rows
FROM answers
GROUP BY ALL
ORDER BY ALL;
```

```text
spam|predicted|rows
false|false|3
true|false|1
true|true|2
```

- Of these functions only `r2_score` and `roc_auc` take `FILTER`. For the others, give `CASE WHEN condition THEN y END` as
  the first argument.
- All but `f1_score` work with `OVER`.
- `roc_auc` keeps all scores in memory.
