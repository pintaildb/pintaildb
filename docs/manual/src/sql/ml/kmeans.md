# k-means clustering

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

`kmeans(x, k)` finds `k` groups of rows that are close to each other (clusters), without a label. `kmeans_predict` gives
the group of a row, the place of its center in the model:

```sql
CREATE TABLE customers AS
SELECT i AS id, [20, 200, 90][1 + i % 3] + i * 37 % 17 AS spent,
       [2, 4, 30][1 + i % 3] + i * 53 % 5 AS orders
FROM range(3000) t(i);

CREATE TABLE segments AS
SELECT kmeans([spent, orders], 3) AS model
FROM customers;

SELECT kmeans_predict(model, [spent, orders]) AS segment, count(*) AS customers,
       round(avg(spent)) AS spent, round(avg(orders)) AS orders
FROM customers, segments
GROUP BY segment
ORDER BY segment;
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

- The result depends on the rows it starts from. For the best of several, fit with different seeds and keep the model with
  the smallest `inertia`.
- Inputs with large numbers dominate the others. Where the units differ, scale them first ([Preparing
  inputs](preparation.md)).
- There are fewer centers where there are fewer different rows than `k`, which is 10,000 at most.
- With more than 32,768 rows, the first centers come from a sample of so many.
- `kmeans` leaves out rows with a `NULL` in an input, and `kmeans_predict` gives `NULL` for them. NaN and infinity are
  errors in both. There can be 1000 inputs at most.
- As a window function, `kmeans` works like [`logistic_regression`](logistic-regression.md): with `PARTITION BY`, but not
  with a frame that grows. What is said there about rows that don't fit in memory, and about many groups, holds here too.
