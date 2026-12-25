//! Machine learning in SQL for PintailDB (`docs/ML_DESIGN.md`).
//!
//! It is compiled in, as fts is: `pintaildb-main` registers it on every new database with the `ml` feature. What it
//! registers:
//!
//! - `linear_regression(y, x)` and `ridge_regression(y, x, alpha)`, aggregates that give a model of `y` by the inputs `x`,
//! - `linear_predict(model, x)`, the value a model gives for inputs.
//!
//! A model is a STRUCT, saved and read as any other value. A fit gives the same digits whatever the order of the rows and
//! the number of threads: it needs only sums ([`moments`]), which are exact, and solves them in one way ([`solve`]).

#![forbid(unsafe_code)]

mod linear;
mod moments;
mod solve;
mod wide;

use pintaildb_common::Result;
use pintaildb_core::function::udf::UserFunctions;

/// The functions of the crate, in `functions`.
pub fn register(functions: &UserFunctions) -> Result<()> {
    linear::register(functions)
}
