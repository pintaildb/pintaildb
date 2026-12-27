# Random forests

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

A random forest learns many different [decision trees](decision-tree.md) and takes their average, which is slower than one
tree and most often better on new rows. The inputs need no scaling. `random_forest(label, x)` learns one.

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
CREATE TABLE judge AS
SELECT random_forest(answer, [age, income, debt], 50) AS forest
FROM loans WHERE ml_split(id, 0.8);

SELECT list_transform(
    forest.importance, lambda share: round(share, 2)
) AS importance
FROM judge;

SELECT round(
    accuracy(answer, random_forest_predict(forest, [age, income, debt])), 2
) AS accuracy
FROM loans, judge
WHERE NOT ml_split(id, 0.8);
```

```text
importance
[0.21, 0.31, 0.48]
accuracy
0.96
```

| Function | What it gives |
|---|---|
| `random_forest(label, x)` | a forest that tells classes apart; the label is a text, a whole number or a `BOOLEAN` |
| `random_forest_regression(y, x)` | a forest for a number |
| `random_forest_predict(model, x)` | the most likely class, or the number |
| `random_forest_proba(model, x)` | a map from each class to its probability |

Settings follow `x` in this order: `trees, max_depth, min_rows, seed`. Later ones can be left out.

| Setting | If not given | Meaning |
|---|---|---|
| `trees` | 100 | how many trees, 1000 at most |
| `max_depth` | 12 | the most questions one after another, 50 at most |
| `min_rows` | 1 | the fewest rows that an answer comes from; more make a tree smaller and less sure of rare cases |
| `seed` | 0 | another one gives other trees |

| Field | Meaning |
|---|---|
| `classes` | the labels, sorted; not in a model of numbers |
| `trees` | for each tree four lists with a place for each node: `input` (which input it looks at, 0 for an answer), `threshold` (rows up to it go on to the next node), `above` (the node for the others) and `value` (the share of each class, or the average) |
| `importance` | how much each input helps to tell the rows apart; adds up to 1 |
| `n` | how many rows it was fitted on |

- A forest is large: 100 trees on many rows can take many megabytes. Fewer trees or a smaller `max_depth` make it smaller
  and faster.
- An input with more than 256 different values is put into 256 ranges, and a tree only asks for the ends of these.
- Labels of another type, such as `DOUBLE`, `DECIMAL`, `DATE` or a sum of whole numbers (`HUGEINT`), need a cast:
  `decision_tree(label::BIGINT, x)`, or `label::VARCHAR`. The number of a `_regression` can be of any numeric type.
- A fit leaves out rows with a `NULL` in the label or in an input, and a prediction gives `NULL` where an input is `NULL`.
  NaN and infinity are errors in both, and so are numbers to predict beyond 1e280. A model has 1000 inputs and 1000
  classes at most.
- As window functions, these fits work like [`logistic_regression`](logistic-regression.md): with `PARTITION BY`, but not
  with a frame that grows.
- The rows are read several times. Those that don't fit into half of `memory_limit` wait in the temporary directory, which
  takes longer. With many groups, the newest rows of each stay in memory, as for
  [`logistic_regression`](logistic-regression.md). Choosing the ranges takes up to 25 MB, or up to 100 MB with 1000
  inputs. This counts towards `memory_limit`, and without room for it the query ends with an out-of-memory error.
- A forest can't go beyond what it has seen: for a number it never predicts more than the largest one.
