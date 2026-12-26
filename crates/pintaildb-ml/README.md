# pintaildb-ml

Machine learning in SQL. Aggregates fit models: linear, ridge and logistic regression, naive Bayes, k-means and principal components.
Other functions use the models, judge the predictions and prepare the inputs. A model is an ordinary value that a table can keep.

## Do you need this crate?

To use the functions, no: they are built into [`pintaildb`](../pintaildb/) and the `pintaildb` shell. Work here when you
change one of them or add a model.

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

With `GROUP BY` there is a model for each group, here for each city of a table that has one:

```sql
SELECT city, linear_regression(price, [area, rooms]) AS model FROM houses GROUP BY city;
```

## Functions

| To | Use |
|---|---|
| predict a number | `linear_regression`, `ridge_regression`, then `linear_predict` |
| tell classes apart | `naive_bayes`, then `naive_bayes_predict` or `naive_bayes_proba` |
| tell how likely a yes is | `logistic_regression`, then `logistic_proba` or `logistic_predict` |
| find groups of similar rows | `kmeans`, then `kmeans_predict` |
| turn many inputs into a few | `pca`, then `pca_transform` |
| judge predictions | `mse`, `rmse`, `mae`, `r2_score`, `accuracy`, `precision_score`, `recall_score`, `f1_score`, `log_loss`, `roc_auc` |
| prepare the inputs | `ml_split`, `one_hot`, `fit_scaler`, `scale` |

## Learn more

- [Machine learning in the manual](https://pintaildb.github.io/pintaildb/sql/machine-learning/), with an example of each function
- [API documentation](https://docs.rs/pintaildb-ml)
- [`DESIGN.md`](DESIGN.md): what each file does
