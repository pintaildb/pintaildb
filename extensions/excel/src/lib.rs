//! The excel extension as a library that `LOAD` takes: `pintaildb-excel`, which PintailDB also links in, behind the
//! extension's entry point.

pintaildb_extension::export_extension!(name: "excel", version: env!("CARGO_PKG_VERSION"), init: pintaildb_excel::init);
