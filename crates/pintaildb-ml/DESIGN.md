# pintaildb-ml: design

For people working on the crate. To use it, see [`README.md`](README.md).

A model is an ordinary STRUCT value that an aggregate gives. Most fits keep exact sums of their rows, not the rows, so they have the
same digits on any number of threads and in any order of the rows. Logistic regression, k-means and trees have to read their rows
many times, so they keep them with the engine's `KeptRows`. The reasons are in [`docs/ML_DESIGN.md`](../../docs/ML_DESIGN.md).
`pintaildb-database` registers the functions with its `ml` feature, which is on by default.

## Files

| File | What is in it |
|---|---|
| `src/lib.rs` | `register`: adds the functions to a database |
| `src/linear.rs` | `linear_regression`, `ridge_regression` and `linear_predict` |
| `src/bayes.rs` | `naive_bayes`, `naive_bayes_predict` and `naive_bayes_proba` |
| `src/imported.rs` | `import_model`, `predict`, `predict_class` and `predict_proba` |
| `src/xgboost.rs` | the models that XGBoost saves |
| `src/lightgbm.rs` | the models that LightGBM saves |
| `src/document.rs` | JSON and UBJSON, for model files |
| `src/lda.rs` | `lda`, `lda_predict`, `lda_proba` and `lda_transform` |
| `src/logistic.rs` | `logistic_regression`, `logistic_predict` and `logistic_proba` |
| `src/kmeans.rs` | `kmeans` and `kmeans_predict` |
| `src/forest.rs` | `decision_tree`, `random_forest`, `gradient_boosting`, their forms for numbers, and the functions that use their models |
| `src/boosting.rs` | `boost`: grows trees that each correct those before |
| `src/shards.rs` | `Shards`: the trees of boosting on rows that are all in memory |
| `src/tree.rs` | `grow`: grows one tree or many from rows in memory or in files |
| `src/bins.rs` | `Bins`: the values of an input put into 256 bins at most |
| `src/label.rs` | `Label`: a class, which is a text, a whole number or a BOOLEAN |
| `src/sample.rs` | Random rows and numbers that are the same on every run |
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

The tests through SQL are in `boosting.rs`, `import_model.rs`, `linear_regression.rs`, `logistic_regression.rs`, `logistic_classes.rs`, `kmeans.rs`, `lda.rs`, `ml_metrics.rs`, `naive_bayes.rs`, `pca.rs` and `trees.rs` of `crates/pintaildb/tests`.
