//! gzip and DEFLATE as the C++ baseline writes them (`src/common/gzip/`).

pub mod deflate;

pub use deflate::DeflateCompressor;
