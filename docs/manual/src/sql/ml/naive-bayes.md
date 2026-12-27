# Naive Bayes

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

`naive_bayes(label, x)` learns to tell classes apart: the label is a text, a whole number or a `BOOLEAN`, and `x` a list
of inputs. `naive_bayes_predict` gives the most likely class, and `naive_bayes_proba` how likely each one is.

```sql
CREATE TABLE fruit(kind VARCHAR, grams DOUBLE, sweetness DOUBLE);
INSERT INTO fruit VALUES
    ('lemon', 100, 2), ('lemon', 120, 3), ('lemon', 110, 2.5),
    ('apple', 180, 6), ('apple', 150, 7), ('apple', 165, 5.5);

CREATE TABLE fruit_model AS
SELECT naive_bayes(kind, [grams, sweetness]) AS model
FROM fruit;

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

- `naive_bayes` leaves out rows with a `NULL` in the label or in an input, and a prediction gives `NULL` where an input is
  `NULL`. NaN and infinity are errors in both.
- Labels of another type, such as `DOUBLE`, `DECIMAL`, `DATE` or a sum of whole numbers (`HUGEINT`), need a cast:
  `naive_bayes(label::BIGINT, x)`, or `label::VARCHAR`.
- A model has 1000 classes at most.
- With very many groups in `GROUP BY`, the models being fitted have to fit into `memory_limit`; where they don't, the
  query ends with an out-of-memory error.
- An input that has the same value in all rows is left out when predicting, also where a new row has another value.
- A billionth of each input's variance over all rows is added to its `var` in every class, so that an input that is
  constant in one class doesn't rule out every other value. scikit-learn's `GaussianNB` adds a billionth of the largest
  variance of all inputs instead.
- The inputs need no scaling. Inputs that say nearly the same count twice, which makes the probabilities too sure of
  themselves; the most likely class is often right even so.
