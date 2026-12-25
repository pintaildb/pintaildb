# pintaildb-ml

Machine learning in SQL: `linear_regression` and `ridge_regression` fit a model as an aggregate, and `linear_predict` uses it;
`naive_bayes` and `logistic_regression` do the same for classes, `decision_tree`, `random_forest` and `gradient_boosting` for classes or numbers, and `kmeans` finds groups of rows. A model is an ordinary STRUCT value. Metrics judge the predictions, and a few
functions prepare the inputs. `pintaildb-main` registers the functions with the `ml` feature, which is on by default.

The design, with the reasons for exact sums, is in [`docs/ML_DESIGN.md`](../../docs/ML_DESIGN.md).

## Files

| File | What is in it |
|---|---|
| `src/lib.rs` | `register`: adds the functions to a database |
| `src/linear.rs` | `linear_regression`, `ridge_regression` and `linear_predict` |
| `src/bayes.rs` | `naive_bayes`, `naive_bayes_predict` and `naive_bayes_proba` |
| `src/logistic.rs` | `logistic_regression`, `logistic_predict` and `logistic_proba` |
| `src/forest.rs` | `decision_tree`, `random_forest`, `gradient_boosting`, their forms for numbers, and the functions that use their models |
| `src/boosting.rs` | `boost`: grows trees that each correct those before |
| `src/shards.rs` | `Shards`: the trees of boosting on rows that are all in memory |
| `src/tree.rs` | `grow`: grows one tree or many from rows in memory or in files |
| `src/bins.rs` | `Bins`: the values of an input put into 256 bins at most |
| `src/label.rs` | `Label`: a class, which is a text, a whole number or a BOOLEAN |
| `src/sample.rs` | Random rows and numbers that are the same on every run |
| `src/kmeans.rs` | `kmeans` and `kmeans_predict` |
| `src/pca.rs` | `pca` and `pca_transform` |
| `src/eigen.rs` | `eigen`: the eigenvalues and eigenvectors of a symmetric matrix |
| `src/macros.rs` | The functions that are SQL macros: most metrics, `ml_split` and `one_hot` |
| `src/metrics.rs` | `r2_score` and `roc_auc` |
| `src/scaler.rs` | `fit_scaler` and `scale` |
| `src/columns.rs` | `Columns`: the sums of each input alone, for those that need no pairs |
| `src/rows.rs` | Reading lists of inputs and checking their values |
| `src/moments.rs` | `Moments`: the exact sums of the columns and their products, which is all a fit needs of its rows |
| `src/wide.rs` | `Wide`: exact arithmetic on those sums, rounded once at the end |
| `src/solve.rs` | `fit`: scales the matrix and solves it by its Cholesky factorization |

The tests through SQL are in `boosting.rs`, `linear_regression.rs`, `logistic_regression.rs`, `kmeans.rs`, `ml_metrics.rs`, `naive_bayes.rs`, `pca.rs` and `trees.rs` of `crates/pintaildb/tests`.
