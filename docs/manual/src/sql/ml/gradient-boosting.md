# Gradient boosting

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

`gradient_boosting(label, x)` grows many [trees](decision-tree.md), one after another: each corrects what those before got
wrong. With the right settings it is often the best of these models for rows of a table. `gradient_boosting_regression(y,
x)` predicts a number.

The examples use a table of loan requests:

```sql
CREATE TABLE loans AS
SELECT i AS id, 20 + i * 37 % 50 AS age, i * 53 % 90 AS income,
       i * 71 % 40 AS debt,
       CASE
         WHEN i * 53 % 90 + i * 7919 % 31 < 40 AND i * 71 % 40 > 10 THEN 'refused'
         WHEN i * 71 % 40 > 30 OR i * 37 % 50 < 5 THEN 'checked'
         ELSE 'given' END AS answer
FROM range(4000) t(i);
```

```sql
CREATE TABLE boosted AS
SELECT gradient_boosting(answer, [age, income, debt]) AS model
FROM loans
WHERE ml_split(id, 0.8);

SELECT round(
    accuracy(answer, gradient_boosting_predict(model, [age, income, debt])), 2
) AS accuracy
FROM loans, boosted
WHERE NOT ml_split(id, 0.8);

SELECT gradient_boosting_predict(model, [40, 80, 5]) AS answer,
       round(gradient_boosting_proba(model, [40, 80, 5])['given'], 2) AS sure
FROM boosted;
```

```text
accuracy
0.95
answer|sure
given|1.0
```

The settings follow `x` in the order `rounds, learning_rate, max_depth, min_rows`:

| Setting | If not given | Meaning |
|---|---|---|
| `rounds` | 100 | how many times trees are added, 10,000 at most: one tree, or one for each class if there are more than two |
| `learning_rate` | 0.1 | how much of each correction is taken, up to 1; a smaller one needs more rounds and is often better on new rows |
| `max_depth` | 3 | the most questions of a tree one after another |
| `min_rows` | 1 | the fewest rows that an answer of a tree comes from |

Too many rounds learn the rows by heart. Compare a few settings on rows that the model has not seen, as above. With more
than two classes each correction is a smaller one (two thirds of it for three classes), so try a larger `learning_rate` or
more rounds there.

A model has the fields of a [forest](random-forest.md) and one more, `start`: the score of a row before the first tree,
one for a number or for two classes, otherwise one for each class. `value` is what a tree adds to the score.

- The labels, `NULL`, NaN, windows and the limits are as for [trees](decision-tree.md). Rows and what is counted of them
  stay in memory if they take up to a quarter of `memory_limit`. Otherwise they are read again for each level of each
  tree, which takes much longer.
- For two classes the score is the logarithm of the odds of the second. Use `gradient_boosting_proba` for the probabilities.
