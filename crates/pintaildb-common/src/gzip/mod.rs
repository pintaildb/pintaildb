//! gzip and DEFLATE as DuckDB writes them (`src/common/gzip/`).

pub mod deflate;

pub use deflate::DeflateCompressor;
