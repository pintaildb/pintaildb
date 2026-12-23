//! The pintail engine (the C++ baseline's `src/` beyond `common` and `parser`): the catalog, functions,
//! the binder and planner, execution and storage. It starts as one crate with a module per C++
//! directory; the modules split into crates once their boundaries settle.

pub mod catalog;
pub mod execution;
pub mod function;
pub mod logging;
pub mod optimizer;
pub mod planner;
pub mod storage;

pub use pintaildb_parser::stack;

/// `NotImplementedException` with the C++ baseline's own wording.
pub(crate) fn error_not_implemented(message: &str) -> pintaildb_common::Error {
    pintaildb_common::Error::not_implemented(message)
}

/// The error for SQL that the C++ baseline supports but pintail does not run yet. The wording is kept
/// apart from the C++ baseline's own messages, so that a test expecting an error never passes because
/// of a feature that is missing here.
pub fn unported(what: impl std::fmt::Display) -> pintaildb_common::Error {
    pintaildb_common::Error::not_implemented(format!("{what} is not yet ported to pintaildb"))
}
