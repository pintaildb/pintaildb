# pintaildb-ml

Machine learning in SQL. Aggregates fit models: linear, ridge and logistic regression, naive Bayes, linear discriminant analysis, decision trees, random forests,
gradient boosting, k-means and principal components. Other functions use the models, judge the predictions and prepare the
inputs. A model is an ordinary value that a table can keep.

## Do you need this crate?

To use the functions, no: they are built into [`pintaildb`](../pintaildb/) and the `pintaildb` shell. Work here when you
change one of them or add a model.

## Examples

### Fit a model and use it

```sql
CREATE TABLE houses AS
SELECT i AS id, 50 + i % 100 AS area, 1 + i % 5 AS rooms, ['Bern', 'Lyon'][1 + i % 2] AS city,
       3000 * (50 + i % 100) + 10000 * (1 + i % 5) + (i * 7919 % 2001 - 1000) AS price
FROM range(1000) t(i);

CREATE TABLE models AS SELECT linear_regression(price, [area, rooms]) AS model FROM houses;

SELECT round(linear_predict(model, [120, 3])) AS price FROM models;
```

```text
┌──────────┐
│  price   │
│  double  │
├──────────┤
│ 390004.0 │
└──────────┘
```

With `GROUP BY` there is a model for each group:

```sql
SELECT city, round(linear_predict(model, [120, 3])) AS price
FROM (SELECT city, linear_regression(price, [area, rooms]) AS model FROM houses GROUP BY city)
ORDER BY city;
```

```text
┌─────────┬──────────┐
│  city   │  price   │
│ varchar │  double  │
├─────────┼──────────┤
│ Bern    │ 389995.0 │
│ Lyon    │ 390013.0 │
└─────────┴──────────┘
```

### Judge it on rows it has not seen

`ml_split` puts about 80% of the rows on one side, always the same ones:

```sql
CREATE TABLE tested AS
SELECT linear_regression(price, [area, rooms]) AS model FROM houses WHERE ml_split(id, 0.8);

SELECT round(rmse(price, p)) AS rmse, round(r2_score(price, p), 4) AS r2
FROM (SELECT price, linear_predict(model, [area, rooms]) AS p
      FROM houses, tested WHERE NOT ml_split(id, 0.8));
```

```text
┌────────┬────────┐
│  rmse  │   r2   │
│ double │ double │
├────────┼────────┤
│  544.0 │    1.0 │
└────────┴────────┘
```

### Tell classes apart

```sql
CREATE TABLE fruit (kind VARCHAR, grams DOUBLE, sweetness DOUBLE);
INSERT INTO fruit VALUES ('lemon', 100, 2), ('lemon', 120, 3), ('lemon', 110, 2.5),
                         ('apple', 180, 6), ('apple', 150, 7), ('apple', 165, 5.5);
CREATE TABLE fruit_model AS SELECT naive_bayes(kind, [grams, sweetness]) AS model FROM fruit;

SELECT naive_bayes_predict(model, [130, 4]) AS kind FROM fruit_model;
```

```text
┌─────────┐
│  kind   │
│ varchar │
├─────────┤
│ lemon   │
└─────────┘
```

`accuracy` and the other metrics take the true value first and the prediction second:

```sql
SELECT accuracy(kind = 'lemon', naive_bayes_predict(model, [grams, sweetness]) = 'lemon') AS accuracy
FROM fruit, fruit_model;
```

```text
┌──────────┐
│ accuracy │
│  double  │
├──────────┤
│      1.0 │
└──────────┘
```

### Prepare the inputs

`one_hot` turns a category into numbers, and `scale` brings inputs to the same size. A prediction needs the same steps as
the fit:

```sql
SELECT one_hot('Lyon', ['Bern', 'Lyon']) AS lyon;
```

```text
┌────────────┐
│    lyon    │
│  double[]  │
├────────────┤
│ [0.0, 1.0] │
└────────────┘
```

```sql
CREATE TABLE scalers AS SELECT fit_scaler([area, rooms]) AS scaler FROM houses;
CREATE TABLE scaled AS
SELECT ridge_regression(price, scale(scaler, [area, rooms]) || one_hot(city, ['Bern', 'Lyon']), 1.0) AS model
FROM houses, scalers;

SELECT round(linear_predict(model, scale(scaler, [120, 3]) || one_hot('Lyon', ['Bern', 'Lyon']))) AS price
FROM scaled, scalers;
```

```text
┌──────────┐
│  price   │
│  double  │
├──────────┤
│ 389946.0 │
└──────────┘
```

### From Rust

```rust
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE TABLE houses AS SELECT i AS area, i % 5 AS rooms, 3 * i + 10 * (i % 5) AS price FROM range(100) t(i)")?;
    con.query("CREATE TABLE models AS SELECT linear_regression(price, [area, rooms]) AS model FROM houses")?;
    let result = con.query("SELECT round(linear_predict(model, [50, 2]), 6) FROM models")?;
    assert_eq!(result.value(0, 0).try_to_string().unwrap(), "170.0");
    Ok(())
}
```

## Functions

| To | Use |
|---|---|
| predict a number | `linear_regression`, `ridge_regression`, then `linear_predict` |
| tell classes apart | `naive_bayes`, then `naive_bayes_predict` or `naive_bayes_proba` |
| use a model that XGBoost or LightGBM saved | `import_model`, then `predict`, `predict_class` or `predict_proba` |
| tell classes apart whose inputs move together | `lda`, then `lda_predict`, `lda_proba` or `lda_transform` |
| tell how likely a yes is, or each of several classes | `logistic_regression`, then `logistic_proba` or `logistic_predict` |
| learn rules with yes and no questions, for a class or a number | `decision_tree`, `random_forest`, `gradient_boosting`, their `_regression` forms, then `_predict` or `_proba` |
| find groups of similar rows | `kmeans`, then `kmeans_predict` |
| turn many inputs into a few | `pca`, then `pca_transform` |
| judge predictions | `mse`, `rmse`, `mae`, `r2_score`, `accuracy`, `precision_score`, `recall_score`, `f1_score`, `log_loss`, `roc_auc` |
| prepare the inputs | `ml_split`, `one_hot`, `fit_scaler`, `scale` |

## Learn more

- [Machine learning in the manual](https://pintaildb.github.io/pintaildb/sql/machine-learning/), with an example of each function
- [API documentation](https://docs.rs/pintaildb-ml)
- [`DESIGN.md`](DESIGN.md): what each file does
