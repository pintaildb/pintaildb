# pintaildb-ml

Machine learning in SQL: `linear_regression` and `ridge_regression` fit a model as an aggregate, and `linear_predict` uses it. A
model is an ordinary STRUCT value. `pintaildb-main` registers the functions with the `ml` feature, which is on by default.

The design, with the reasons for exact sums, is in [`docs/ML_DESIGN.md`](../../docs/ML_DESIGN.md).

## Files

| File | What is in it |
|---|---|
| `src/lib.rs` | `register`: adds the functions to a database |
| `src/linear.rs` | The SQL functions: reading lists, checking values, writing models |
| `src/moments.rs` | `Moments`: the exact sums of the columns and their products, which is all a fit needs of its rows |
| `src/wide.rs` | `Wide`: exact arithmetic on those sums, rounded once at the end |
| `src/solve.rs` | `fit`: scales the matrix and solves it by its Cholesky factorization |

The tests through SQL are in `crates/pintaildb/tests/linear_regression.rs`.
