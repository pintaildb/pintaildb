# Machine learning

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

PintailDB fits models, predicts with them and judges the predictions, all in SQL. The examples use a table of houses whose
price follows from their area, rooms and city, with some noise:

```sql
CREATE TABLE houses AS
SELECT i AS id, 50 + i * 37 % 100 AS area, 1 + i % 5 AS rooms, ['Bern', 'Lyon', 'Oslo'][1 + i % 3] AS city,
       3000.0 * (50 + i * 37 % 100) + 10000 * (1 + i % 5) + 20000 * (i % 3) + (i * 7919 % 2001 - 1000) AS price
FROM range(10000) t(i);
```

## Fit, predict and judge

`linear_regression(y, x)` is an aggregate: it takes the value to predict and a list of inputs, and gives a model. A model is an
ordinary value that a table can keep. `ml_split` holds back some rows, to judge the model on rows it has not seen.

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

The model does not know the city yet. `one_hot` turns a category into a list with a 1 in its place, which joins the other inputs with
`||`:

```sql
CREATE TABLE better AS
SELECT linear_regression(price, [area, rooms] || one_hot(city, ['Bern', 'Lyon', 'Oslo'])) AS model
FROM houses WHERE ml_split(id, 0.8);

SELECT round(rmse(price, p)) AS rmse, round(r2_score(price, p), 3) AS r2
FROM (SELECT price, linear_predict(model, [area, rooms] || one_hot(city, ['Bern', 'Lyon', 'Oslo'])) AS p
      FROM houses, better WHERE NOT ml_split(id, 0.8));
```

```text
rmse|r2
575.0|1.0
```

With `GROUP BY` there is a model for each group:

```sql
SELECT city, round(m.weights[1]) AS per_area, round(m.r2, 3) AS r2
FROM (SELECT city, linear_regression(price, [area, rooms]) AS m FROM houses GROUP BY city)
ORDER BY city;
```

```text
city|per_area|r2
Bern|3000.0|1.0
Lyon|3000.0|1.0
Oslo|3000.0|1.0
```

## Models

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

## Classes

`naive_bayes(label, x)` learns to tell classes apart: the label is a text, a whole number or a `BOOLEAN`, and `x` a list of inputs as
above. `naive_bayes_predict` gives the most likely class, and `naive_bayes_proba` how likely each one is.

```sql
CREATE TABLE fruit(kind VARCHAR, grams DOUBLE, sweetness DOUBLE);
INSERT INTO fruit VALUES ('lemon', 100, 2), ('lemon', 120, 3), ('lemon', 110, 2.5),
                         ('apple', 180, 6), ('apple', 150, 7), ('apple', 165, 5.5);

CREATE TABLE fruit_model AS SELECT naive_bayes(kind, [grams, sweetness]) AS model FROM fruit;

SELECT naive_bayes_predict(model, [130, 4]) AS kind,
       round(naive_bayes_proba(model, [130, 4])['lemon'], 3) AS lemon
FROM fruit_model;
```

```text
kind|lemon
lemon|0.768
```

| Function | What it gives |
|---|---|
| `naive_bayes(label, x)` | a model that takes each input to follow a normal distribution in each class (Gaussian naive Bayes) |
| `naive_bayes_predict(model, x)` | the most likely class |
| `naive_bayes_proba(model, x)` | a `MAP` from each class to its probability |

The model is a `STRUCT` with these fields, each a list with a place for every class:

| Field | Meaning |
|---|---|
| `classes` | the labels, sorted |
| `n` | how many rows the class has; a class with more of them is more likely before the inputs are seen |
| `mean`, `var` | the mean and the variance of each input in the class |

- `naive_bayes` leaves out rows with a `NULL` in the label or in an input, and a prediction gives `NULL` where an input is `NULL`. NaN and
  infinity are errors in both.
- Labels of another type, such as `DOUBLE`, `DECIMAL`, `DATE` or a sum of whole numbers (`HUGEINT`), need a cast:
  `naive_bayes(label::BIGINT, x)`, or `label::VARCHAR`.
- A model has 1000 classes at most.
- With very many groups in `GROUP BY`, the models being fitted have to fit into `memory_limit`; where they don't, the query ends with an
  out-of-memory error.
- An input that has the same value in all rows is left out when predicting, also where a new row has another value.
- A billionth of each input's variance over all rows is added to its `var` in every class, so that an input that is constant in one class
  doesn't rule out every other value. scikit-learn's `GaussianNB` adds a billionth of the largest variance of all inputs instead.
- The inputs need no scaling. Inputs that say nearly the same count twice, which makes the probabilities too sure of themselves; the
  most likely class is often right even so.

## Classes that share their spread

`lda(label, x)` is linear discriminant analysis. It takes the inputs of each class to lie around a mean of its own, with the same
covariances in every class, so inputs that move together don't count twice, as they do in naive Bayes. It also finds the directions
that tell the classes apart, one less than there are classes, for a model with fewer inputs or a chart.

```sql
CREATE TABLE fruit_lda AS SELECT lda(kind, [grams, sweetness]) AS model FROM fruit;

SELECT lda_predict(model, [130, 4]) AS kind,
       len(lda_transform(model, [130, 4])) AS directions
FROM fruit_lda;
```

```text
kind|directions
lemon|1
```

| Function | What it gives |
|---|---|
| `lda(label, x)` | a model of the classes |
| `lda_predict(model, x)` | the most likely class |
| `lda_proba(model, x)` | a `MAP` from each class to its probability |
| `lda_transform(model, x)` | a list with the place of a row along each direction |

The model is a `STRUCT`:

| Field | Meaning |
|---|---|
| `classes`, `n` | the labels, sorted, and how many rows each has |
| `mean` | the mean of each input in each class |
| `center` | the mean of each input in all rows |
| `weights`, `bias` | the score of a class is `bias + weights · (x - center)` |
| `components` | a list of weights for each direction, one for each input |
| `ratio` | each direction's share of what tells the classes apart |

- The label, the rows that are left out, `NULL`s and the limit of 1000 classes are as for `naive_bayes`.
- The inputs need no scaling. An input that follows from others adds nothing, and one that is constant in every class is left out, also
  where it differs between classes.
- A fit keeps sums for every pair of inputs in every class: with 100 inputs about 0.3 MB for each class, group and thread.

## Yes or no

`logistic_regression(label, x)` learns how likely something is. `logistic_proba` gives the probability, and `logistic_predict` whether it
is at least one half:

```sql
CREATE TABLE visits AS
SELECT i AS id, i * 37 % 60 AS minutes, i * 53 % 7 AS pages,
       (i * 37 % 60) + 5 * (i * 53 % 7) + i * 7919 % 41 > 65 AS bought
FROM range(5000) t(i);

CREATE TABLE buyers AS
SELECT logistic_regression(bought, [minutes, pages]) AS model FROM visits WHERE ml_split(id, 0.8);

SELECT round(logistic_proba(model, [20, 3]), 3) AS short_visit, round(logistic_proba(model, [50, 5]), 3) AS long_visit
FROM buyers;

SELECT round(accuracy(bought, logistic_predict(model, [minutes, pages])), 2) AS accuracy,
       round(roc_auc(bought, logistic_proba(model, [minutes, pages])), 2) AS roc_auc
FROM visits, buyers WHERE NOT ml_split(id, 0.8);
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

- A label that is a number other than 0 and 1 is an error, as it most often stands for a class: `label::VARCHAR` gives a model of several
  classes, and `label > 0` one of yes or no.
- If a line separates the labels without an error and `alpha` is 0, no weights are the best: `converged` is `FALSE`. Give a penalty then.
- The model is `NULL` where all labels are the same.
- A fit leaves out rows with a `NULL` in the label or in an input, and a prediction gives `NULL` where an input is `NULL`. NaN and
  infinity are errors in both. A model has 1000 inputs at most.
- As a window function, `logistic_regression(...) OVER (PARTITION BY ...)` works. With an `ORDER BY` whose frame grows from row to row it
  is an error, as each row would need a fit of its own.
- The penalty treats inputs by their size. Where the units differ, scale the inputs first ([Preparation](#preparation)).
- The rows are read several times. Those that don't fit into half of `memory_limit` wait in the temporary directory, which takes longer.
  The newest rows of each group stay in memory, up to 2048 of them or 1 MB for each thread. So thousands of groups can end with an
  out-of-memory error: raise `memory_limit` or lower `threads` then, or fit fewer groups at a time. On 8 threads, groups too small to
  go to files can need three times the size of their rows, at 8 bytes for the label and for each input.

### Several classes

With texts as labels, `logistic_regression` learns how likely each of them is, for two classes or more:

```sql
CREATE TABLE trips AS
SELECT i AS id, i * 37 % 40 AS km, i * 53 % 5 AS bags,
       CASE WHEN i * 37 % 40 + i * 7919 % 13 < 14 THEN 'walk'
            WHEN i * 37 % 40 + 6 * (i * 53 % 5) + i * 71 % 17 < 40 THEN 'bus' ELSE 'taxi' END AS taken
FROM range(4000) t(i);

CREATE TABLE travellers AS
SELECT logistic_regression(taken, [km, bags]) AS model FROM trips WHERE ml_split(id, 0.8);

SELECT logistic_predict(model, [2, 1]) AS near, logistic_predict(model, [15, 0]) AS middle,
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
- The number of classes less 1, times the number of inputs plus 1, can be 2000 at most: 20 classes with 100 inputs, for example. The time
  for a row grows with the square of that number.

## Trees and forests

`decision_tree(label, x)` learns a tree of questions such as "is `minutes` more than 32?". `random_forest(label, x)` learns many
different trees and takes their average, which is slower and most often better on new rows. Both find effects that a straight line
can't, and the size of the inputs doesn't matter, so there is no need to scale them:

```sql
CREATE TABLE loans AS
SELECT i AS id, 20 + i * 37 % 50 AS age, i * 53 % 90 AS income, i * 71 % 40 AS debt,
       CASE WHEN i * 53 % 90 + i * 7919 % 31 < 40 AND i * 71 % 40 > 10 THEN 'refused'
            WHEN i * 71 % 40 > 30 OR i * 37 % 50 < 5 THEN 'checked' ELSE 'given' END AS answer
FROM range(4000) t(i);

CREATE TABLE judges AS
SELECT decision_tree(answer, [age, income, debt], 5) AS tree, random_forest(answer, [age, income, debt], 50) AS forest
FROM loans WHERE ml_split(id, 0.8);

SELECT decision_tree_predict(tree, [40, 20, 30]) AS poor, decision_tree_predict(tree, [40, 80, 5]) AS rich,
       list_transform(forest.importance, lambda share: round(share, 2)) AS importance
FROM judges;

SELECT round(accuracy(answer, decision_tree_predict(tree, [age, income, debt])), 2) AS tree,
       round(accuracy(answer, random_forest_predict(forest, [age, income, debt])), 2) AS forest
FROM loans, judges WHERE NOT ml_split(id, 0.8);
```

```text
poor|rich|importance
refused|given|[0.21, 0.31, 0.48]
tree|forest
0.95|0.96
```

| Function | What it gives |
|---|---|
| `decision_tree(label, x)` | a tree that tells classes apart; the label is a text, a whole number or a `BOOLEAN` |
| `decision_tree_regression(y, x)` | a tree for a number |
| `random_forest(label, x)`, `random_forest_regression(y, x)` | the same with many trees |
| `decision_tree_predict(model, x)`, `random_forest_predict(model, x)` | the most likely class, or the number |
| `decision_tree_proba(model, x)`, `random_forest_proba(model, x)` | a map from each class to its probability |

Settings follow `x` in this order: `max_depth, min_rows` for a tree, and `trees, max_depth, min_rows, seed` for a forest. Later
ones can be left out.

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

- A single tree with a large `max_depth` learns its rows by heart. Judge it on rows it has not seen, as above.
- An input with more than 256 different values is put into 256 ranges, and a tree only asks for the ends of these.
- A forest is large: 100 trees on many rows can take many megabytes. Fewer trees or a smaller `max_depth` make it smaller and faster.
- Labels of another type, such as `DOUBLE`, `DECIMAL`, `DATE` or a sum of whole numbers (`HUGEINT`), need a cast:
  `decision_tree(label::BIGINT, x)`, or `label::VARCHAR`. The number of a `_regression` can be of any numeric type.
- A fit leaves out rows with a `NULL` in the label or in an input, and a prediction gives `NULL` where an input is `NULL`. NaN and
  infinity are errors in both, and so are numbers to predict beyond 1e280. A model has 1000 inputs and 1000 classes at most.
- As window functions, these fits work like `logistic_regression`: with `PARTITION BY`, but not with a frame that grows.
- The rows are read several times. Those that don't fit into half of `memory_limit` wait in the temporary directory, which takes longer.
  With many groups, the newest rows of each stay in memory, as for `logistic_regression`. Choosing the ranges takes up to 25 MB, or up to 100 MB with 1000 inputs. This counts towards `memory_limit`, and without room for it the
  query ends with an out-of-memory error.
- A tree can't go beyond what it has seen: for a number it never predicts more than the largest one.

## Gradient boosting

`gradient_boosting(label, x)` also grows many trees, but one after another: each corrects what those before got wrong. With the right
settings it is often the best of these models for rows of a table. `gradient_boosting_regression(y, x)` predicts a number. On the
loans from above:

```sql
CREATE TABLE boosted AS SELECT gradient_boosting(answer, [age, income, debt]) AS model FROM loans WHERE ml_split(id, 0.8);

SELECT round(accuracy(answer, gradient_boosting_predict(model, [age, income, debt])), 2) AS accuracy
FROM loans, boosted WHERE NOT ml_split(id, 0.8);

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

Too many rounds learn the rows by heart. Compare a few settings on rows that the model has not seen, as above. With more than two
classes each correction is a smaller one (two thirds of it for three classes), so try a larger `learning_rate` or more rounds there.

A model has the fields of a forest and one more, `start`: the score of a row before the first tree, one for a number or for two
classes, otherwise one for each class. `value` is what a tree adds to the score.

- The labels, `NULL`, NaN, windows and the limits are as for trees. Rows and what is counted of them stay in memory if they take up to a
  quarter of `memory_limit`. Otherwise they are read again for each level of each tree, which takes much longer.
- For two classes the score is the logarithm of the odds of the second. Use `gradient_boosting_proba` for the probabilities.

## Groups of rows

`kmeans(x, k)` finds `k` groups of rows that are close to each other (clusters), without a label. `kmeans_predict` gives the group of a
row, the place of its center in the model:

```sql
CREATE TABLE customers AS
SELECT i AS id, [20, 200, 90][1 + i % 3] + i * 37 % 17 AS spent, [2, 4, 30][1 + i % 3] + i * 53 % 5 AS orders
FROM range(3000) t(i);

CREATE TABLE segments AS SELECT kmeans([spent, orders], 3) AS model FROM customers;

SELECT kmeans_predict(model, [spent, orders]) AS segment, count(*) AS customers, round(avg(spent)) AS spent,
       round(avg(orders)) AS orders
FROM customers, segments GROUP BY segment ORDER BY segment;
```

```text
segment|customers|spent|orders
1|1000|28.0|4.0
2|1000|98.0|32.0
3|1000|208.0|6.0
```

| Function | What it gives |
|---|---|
| `kmeans(x, k)`, `kmeans(x, k, seed)` | a model with `k` centers; another `seed` starts from other rows |
| `kmeans_predict(model, x)` | which center is nearest, from 1 on: `model.centers[...]` is that center |

| Field | Meaning |
|---|---|
| `centers` | the middle of each group, sorted |
| `n` | how many rows each group has |
| `inertia` | the sum of the squared distances of the rows to their centers |
| `iterations`, `converged` | how many times the rows were read, and whether the centers settled |

- The result depends on the rows it starts from. For the best of several, fit with different seeds and keep the model with the smallest
  `inertia`.
- Inputs with large numbers dominate the others. Where the units differ, scale them first ([Preparation](#preparation)).
- There are fewer centers where there are fewer different rows than `k`, which is 10,000 at most.
- With more than 32,768 rows, the first centers come from a sample of so many.
- `kmeans` leaves out rows with a `NULL` in an input, and `kmeans_predict` gives `NULL` for them. NaN and infinity are errors in both.
  There can be 1000 inputs at most.
- As a window function, `kmeans` works like `logistic_regression`: with `PARTITION BY`, but not with a frame that grows. What is said there
  about rows that don't fit in memory, and about many groups, holds here too.

## Fewer inputs

`pca(x, k)` finds the `k` directions in which the rows vary most (principal components), and `pca_transform` gives the place of a row
along each. Many inputs that move together become a few, for a model or a chart:

```sql
CREATE TABLE sensors AS
SELECT i, 20 + 5 * sin(i / 50) + i * 37 % 11 / 10 AS inside, 15 + 9 * sin(i / 50) + i * 53 % 13 / 10 AS outside,
       60 - 12 * sin(i / 50) + i * 31 % 17 / 10 AS humidity
FROM range(1000) t(i);

CREATE TABLE directions AS SELECT pca([inside, outside, humidity], 2) AS model FROM sensors;

SELECT list_transform(model.ratio, lambda r: round(r, 3)) AS ratio,
       list_transform(model.components[1], lambda w: round(w, 2)) AS first
FROM directions;

SELECT i, list_transform(pca_transform(model, [inside, outside, humidity]), lambda v: round(v, 1)) AS place
FROM sensors, directions WHERE i IN (0, 80, 240) ORDER BY i;
```

```text
ratio|first
[0.998, 0.001]|[-0.32, -0.57, 0.76]
i|place
0|[0.4, -1.1]
80|[-14.5, 0.1]
240|[16.5, 0.1]
```

One number holds nearly all of what the three sensors say.

| Function | What it gives |
|---|---|
| `pca(x)`, `pca(x, k)` | a model of all components, or of the first `k` |
| `pca_transform(model, x)` | a list with a number for each component of the model |

| Field | Meaning |
|---|---|
| `mean` | the mean of each input, which `pca_transform` takes away |
| `components` | a list of weights for each component, one for each input |
| `variance`, `ratio` | how much the rows vary along each component, and its share of the whole |
| `n` | how many rows it was fitted on |

- An input in small units has large numbers and dominates the others. Where the units differ, scale the inputs first:
  `pca(scale(scaler, x), k)`, with `scaler` from `fit_scaler` ([Preparation](#preparation)).
- `pca` leaves out rows with a `NULL` in an input, and NaN and infinity are errors. `pca_transform` gives `NULL` for a `NULL`, and numbers that
  aren't finite for NaN and infinity. There can be 1000 inputs at most.

## Metrics

The true value comes first and the prediction second. Rows with a `NULL` in either are left out, and a metric that would divide by
zero is `NULL`.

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
INSERT INTO answers VALUES (true, 0.9), (true, 0.6), (true, 0.3), (false, 0.4), (false, 0.2), (false, 0.1);

SELECT round(accuracy(spam, score > 0.5), 3) AS accuracy, precision_score(spam, score > 0.5) AS precision,
       round(recall_score(spam, score > 0.5), 3) AS recall, round(roc_auc(spam, score), 3) AS roc_auc
FROM answers;
```

```text
accuracy|precision|recall|roc_auc
0.833|1.0|0.667|0.889
```

A confusion matrix is a count of each pair:

```sql
SELECT spam, score > 0.5 AS predicted, count(*) AS rows FROM answers GROUP BY ALL ORDER BY ALL;
```

```text
spam|predicted|rows
false|false|3
true|false|1
true|true|2
```

- Of these functions only `r2_score` and `roc_auc` take `FILTER`. For the others, give `CASE WHEN condition THEN y END` as the first
  argument.
- All but `f1_score` work with `OVER`.
- `roc_auc` keeps all scores in memory.

## Preparation

| Function | What it gives |
|---|---|
| `ml_split(key, fraction, seed := 0)` | `TRUE` for about `fraction` (0 to 1) of the keys |
| `one_hot(value, categories)` | a list of 0 and 1 with a place for each category; all 0 for a value that isn't one, `NULL` for `NULL` |
| `fit_scaler(x)` | an aggregate: a `STRUCT` with the `mean` and the `std` (standard deviation) of each input |
| `scale(scaler, x)` | `(x - mean) / std` of each input, and 0 where `std` is 0 |

`ml_split` goes by the key, so a row stays on its side when the query runs again or the table grows. To keep all rows of a customer
together, give the customer as the key. Another `seed` gives another split.

Whole numbers from 0 up are on the same side whatever integer type they have. A negative one can change sides with its type, and so can a
number kept as `DOUBLE` or text. Where a key may have another type, as in an export of the table, give it the same one in both places:
`ml_split(id::BIGINT, 0.8)`.

Linear regression doesn't need scaled inputs. For ridge regression, scaling makes the penalty the same for all of them:

```sql
CREATE TABLE scalers AS SELECT fit_scaler([area, rooms]) AS scaler FROM houses;

SELECT list_transform(ridge_regression(price, scale(scaler, [area, rooms]), 1.0).weights, lambda w: round(w)) AS weights
FROM houses, scalers;
```

```text
weights
[86592.0, 14140.0]
```
