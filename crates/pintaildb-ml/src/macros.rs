//! The functions that SQL can say. As macros they have what the functions in them have: threads, spilling to disk, exact
//! sums.

use pintaildb_common::Result;
use pintaildb_core::function::udf::UserFunctions;

/// The name of each macro, and what follows it in `CREATE MACRO`.
///
/// - A metric leaves out the rows where the label or the prediction is NULL: each expression in an aggregate is NULL then.
/// - Those with one aggregate can be used with OVER.
/// - The parameters of lambdas have names that no column of a query has, as an argument is put into the lambda.
const MACROS: &[(&str, &str)] = &[
    (
        "mse",
        "(label, prediction) AS avg((label::DOUBLE - prediction::DOUBLE) * (label::DOUBLE - prediction::DOUBLE))",
    ),
    (
        "rmse",
        "(label, prediction) AS sqrt(avg((label::DOUBLE - prediction::DOUBLE) * (label::DOUBLE - prediction::DOUBLE)))",
    ),
    (
        "mae",
        "(label, prediction) AS avg(abs(label::DOUBLE - prediction::DOUBLE))",
    ),
    ("accuracy", "(label, prediction) AS avg((label = prediction)::INTEGER)"),
    // how many of the rows predicted TRUE are, and how many of those that are TRUE were predicted
    (
        "precision_score",
        "(label, prediction) AS avg(CASE WHEN prediction::BOOLEAN THEN label::BOOLEAN::INTEGER END)",
    ),
    (
        "recall_score",
        "(label, prediction) AS avg(CASE WHEN label::BOOLEAN THEN prediction::BOOLEAN::INTEGER END)",
    ),
    (
        "f1_score",
        "(label, prediction) AS 2 * count_if(label::BOOLEAN AND prediction::BOOLEAN) \
         / nullif(count_if(label::BOOLEAN AND prediction IS NOT NULL) \
         + count_if(prediction::BOOLEAN AND label IS NOT NULL), 0)",
    ),
    // least and greatest pass over NULLs, and NaN is the greatest: both are looked at first
    (
        "log_loss",
        "(label, probability) AS -avg(CASE WHEN label IS NULL OR probability IS NULL THEN NULL \
         WHEN isnan(probability::DOUBLE) THEN probability::DOUBLE \
         WHEN label::BOOLEAN THEN ln(greatest(least(probability::DOUBLE, 1 - 1e-15), 1e-15)) \
         ELSE ln(1 - greatest(least(probability::DOUBLE, 1 - 1e-15), 1e-15)) END)",
    ),
    // the upper 53 bits of the hash as a number from 0 to below 1, which a DOUBLE holds exactly. The hash of two values is
    // that of the first with bits changed by the second: hashed again, so that splits of two seeds have nothing in common
    (
        "ml_split",
        "(key, fraction, seed := 0) AS CASE WHEN fraction BETWEEN 0 AND 1 \
         THEN (hash(hash(key, seed)) // 2048)::DOUBLE / 9007199254740992::DOUBLE < fraction \
         ELSE error('ml_split: the fraction must be between 0 and 1') END",
    ),
    (
        "one_hot",
        "(value, categories) AS CASE WHEN value IS NOT NULL THEN list_transform(categories, \
         lambda __ml_category: (__ml_category IS NOT DISTINCT FROM value)::INTEGER::DOUBLE) END",
    ),
];

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    MACROS
        .iter()
        .try_for_each(|(name, definition)| functions.register_macro(name, definition))
}
