//! Machine learning in SQL for PintailDB (`docs/ML_DESIGN.md`).
//!
//! It is compiled in, as fts is: `pintaildb-database` registers it on every new database with the `ml` feature. What it
//! registers:
//!
//! - `linear_regression(y, x)` and `ridge_regression(y, x, alpha)`, aggregates that give a model of `y` by the inputs `x`,
//! - `linear_predict(model, x)`, the value a model gives for inputs,
//! - `logistic_regression(label, x, alpha)`, an aggregate that gives a model of how likely a label is, with
//!   `logistic_predict` and `logistic_proba` to use it,
//! - `naive_bayes(label, x)`, an aggregate that gives a model of classes, with `naive_bayes_predict` and
//!   `naive_bayes_proba` to use it,
//! - `lda(label, x)`, linear discriminant analysis: an aggregate that gives a model of classes, with `lda_predict`,
//!   `lda_proba` and `lda_transform` to use it,
//! - `decision_tree(label, x)` and `random_forest(label, x)`, aggregates that give one or many trees, their forms with
//!   `_regression` for numbers, and `_predict` and `_proba` to use them,
//! - `gradient_boosting(label, x)`, an aggregate that gives trees that each correct those before, with the same forms,
//! - `kmeans(x, k)`, an aggregate that puts the rows into k groups, and `kmeans_predict(model, x)`,
//! - `import_model(content)`, the model in a file of XGBoost or LightGBM, with `predict`, `predict_class` and `predict_proba` to use it,
//! - `pca(x, k)`, an aggregate that gives the directions in which the rows vary most, and `pca_transform(model, x)`,
//! - `fit_scaler(x)` and `scale(scaler, x)`, which bring inputs to the same size,
//! - `r2_score` and `roc_auc`, aggregates that judge predictions,
//! - the other metrics, `ml_split` and `one_hot`, macros over the functions of the system ([`macros`]).
//!
//! A model is a STRUCT, saved and read as any other value. A fit gives the same digits whatever the order of the rows and
//! the number of threads: it needs only sums ([`moments`]), which are exact, and solves them in one way ([`solve`]). One that
//! goes step by step reads its rows again for each ([`pintaildb_core::execution::kept_rows`]).

#![forbid(unsafe_code)]

mod bayes;
mod bins;
mod boosting;
mod columns;
mod document;
mod eigen;
mod forest;
mod imported;
mod kmeans;
mod label;
mod lda;
mod lightgbm;
mod linear;
mod logistic;
mod macros;
mod metrics;
mod moments;
mod pca;
mod rows;
mod sample;
mod scaler;
mod shards;
mod solve;
mod tree;
mod wide;
mod xgboost;

use pintaildb_common::Result;
use pintaildb_core::function::udf::UserFunctions;

/// The functions of the crate, in `functions`.
pub fn register(functions: &UserFunctions) -> Result<()> {
    linear::register(functions)?;
    forest::register(functions)?;
    kmeans::register(functions)?;
    logistic::register(functions)?;
    metrics::register(functions)?;
    scaler::register(functions)?;
    bayes::register(functions)?;
    lda::register(functions)?;
    pca::register(functions)?;
    imported::register(functions)?;
    macros::register(functions)
}
