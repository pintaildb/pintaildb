# pintaildb-ml

Fits models in SQL: linear, ridge and logistic regression, naive Bayes, linear discriminant analysis, decision trees, random forests, gradient boosting, k-means and
principal components as aggregates, with functions that use the models they give. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

## What it adds

- `linear_regression(y, x)`, a model of `y` by the list of inputs `x`
- `ridge_regression(y, x, alpha)`, the same with a penalty on large weights
- `linear_predict(model, x)`, the value a model gives
- `naive_bayes(label, x)`, a model that tells classes apart, with `naive_bayes_predict` and `naive_bayes_proba` to use it
- `import_model(content)`, the model in a file of XGBoost or LightGBM, with `predict`, `predict_class` and `predict_proba` to use it
- `lda(label, x)`, linear discriminant analysis, with `lda_predict`, `lda_proba` and `lda_transform` to use it
- `logistic_regression(label, x)`, how likely a label is `TRUE`, or each of several texts, with `logistic_predict` and `logistic_proba` to use it
- `decision_tree(label, x)` and `random_forest(label, x)`, one tree or many of them, for classes; with `_regression` for numbers, and with
  `_predict` and `_proba` to use them
- `gradient_boosting(label, x)`, trees that each correct those before, with the same forms
- `kmeans(x, k)`, groups of rows that are close to each other, and `kmeans_predict(model, x)`, the group of a row
- `pca(x, k)`, the directions in which the rows vary most, and `pca_transform(model, x)`, the place of a row along them
- metrics: `mse`, `rmse`, `mae`, `r2_score`, `accuracy`, `precision_score`, `recall_score`, `f1_score`, `log_loss`, `roc_auc`
- preparation: `ml_split`, `one_hot`, `fit_scaler`, `scale`

## Example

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

With `GROUP BY` there is a model for each group. A fit gives the same digits on every run, with any number of threads.

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation. These functions
are PintailDB's own.

## Links

- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-ml)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
