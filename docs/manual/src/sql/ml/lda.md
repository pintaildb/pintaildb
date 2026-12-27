# Linear discriminant analysis

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

`lda(label, x)` is linear discriminant analysis. It takes the inputs of each class to lie around a mean of its own, with
the same covariances in every class, so inputs that move together don't count twice, as they do in [naive
Bayes](naive-bayes.md). It also finds the directions that tell the classes apart, one less than there are classes, for a
model with fewer inputs or a chart.

The examples use a table of fruit:

```sql
CREATE TABLE fruit(kind VARCHAR, grams DOUBLE, sweetness DOUBLE);
INSERT INTO fruit VALUES
    ('lemon', 100, 2), ('lemon', 120, 3), ('lemon', 110, 2.5),
    ('apple', 180, 6), ('apple', 150, 7), ('apple', 165, 5.5);
```

```sql
CREATE TABLE fruit_lda AS
SELECT lda(kind, [grams, sweetness]) AS model
FROM fruit;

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

- The label, the rows that are left out, `NULL`s and the limit of 1000 classes are as for [`naive_bayes`](naive-bayes.md).
- The inputs need no scaling. An input that follows from others adds nothing, and one that is constant in every class is
  left out, also where it differs between classes.
- A fit keeps sums for every pair of inputs in every class: with 100 inputs about 0.3 MB for each class, group and thread.
