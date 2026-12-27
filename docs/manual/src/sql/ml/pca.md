# Principal component analysis

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

`pca(x, k)` finds the `k` directions in which the rows vary most (principal components), and `pca_transform` gives the
place of a row along each. Many inputs that move together become a few, for a model or a chart:

```sql
CREATE TABLE sensors AS
SELECT i, 20 + 5 * sin(i / 50) + i * 37 % 11 / 10 AS inside,
       15 + 9 * sin(i / 50) + i * 53 % 13 / 10 AS outside,
       60 - 12 * sin(i / 50) + i * 31 % 17 / 10 AS humidity
FROM range(1000) t(i);

CREATE TABLE directions AS
SELECT pca([inside, outside, humidity], 2) AS model
FROM sensors;

SELECT list_transform(model.ratio, lambda r: round(r, 3)) AS ratio,
       list_transform(model.components[1], lambda w: round(w, 2)) AS first
FROM directions;

SELECT i,
       list_transform(
           pca_transform(model, [inside, outside, humidity]),
           lambda v: round(v, 1)
       ) AS place
FROM sensors, directions
WHERE i IN (0, 80, 240)
ORDER BY i;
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
  `pca(scale(scaler, x), k)`, with `scaler` from `fit_scaler` ([Preparing inputs](preparation.md)).
- `pca` leaves out rows with a `NULL` in an input, and NaN and infinity are errors. `pca_transform` gives `NULL` for a
  `NULL`, and numbers that aren't finite for NaN and infinity. There can be 1000 inputs at most.
