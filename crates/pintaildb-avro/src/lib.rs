//! `read_avro` and COPY TO avro for PintailDB: a port of the C++ baseline's avro extension
//! (its repository @ 4d95356: `src/avro_reader.cpp`, `avro_type.cpp`,
//! `avro_multi_file_info.cpp`, `avro_copy.cpp`, `field_ids.cpp`, `avro_metadata.cpp`).
//!
//! The extension reads and writes the container format with avro-c; this crate does both itself: [`container`]
//! is the file (header, blocks, codecs), [`schema`] the JSON schema, [`types`] what a schema is read as, and the
//! decoders put values straight into typed vectors. It is compiled in, as excel is: `pintaildb-database` registers it on
//! every new database with the `avro` feature.
//!
//! From Rust, [`AvroReader`] reads the chunks of one file (the iceberg manifests are read so).

pub mod container;
mod decode;
mod read;
pub mod schema;
pub mod types;
mod write;

use std::sync::Arc;

use pintaildb_common::Result;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::Value;
use pintaildb_core::function::udf::{TableUdfOverload, TableUdfSet, UserCopyFunction, UserFunctions};
use pintaildb_core::planner::binder::{Replacement, ReplacementScan};

pub use container::{AvroFile, Codec};
pub use read::{AvroReader, FileColumns};
pub use write::WriteAvroBound;

fn overload(
    name: &str,
    arguments: Vec<LogicalType>,
    named: Vec<(String, LogicalType)>,
    function: Arc<dyn pintaildb_core::function::udf::TableUdf>,
) -> Arc<TableUdfOverload> {
    Arc::new(TableUdfOverload {
        name: name.to_string(),
        arguments,
        named_parameters: named,
        projection_pushdown: true,
        function,
    })
}

/// `read_avro(path or list of paths, ...)`, with the named parameters of a multi-file reader.
pub fn read_avro_function() -> TableUdfSet {
    TableUdfSet {
        name: "read_avro".to_string(),
        functions: vec![overload(
            "read_avro",
            vec![LogicalType::new(LogicalTypeId::Any)],
            read::read_avro_named_parameters(),
            Arc::new(read::ReadAvro),
        )],
    }
}

/// `AvroReplacementScan`: a table named like a file that ends in ".avro" is `read_avro` of that file. (The
/// extension does not register one; see `docs/REMAINING_WORK.md`.)
pub fn replacement_scan() -> ReplacementScan {
    Arc::new(|name: &str| {
        let lower = name.to_lowercase();
        if !(lower.ends_with(".avro") || lower.ends_with(".avro.gz")) {
            return None;
        }
        Some(Ok(Replacement::TableFunction {
            name: "read_avro".to_string(),
            parameters: vec![Value::varchar(name)],
        }))
    })
}

/// `AvroCopyFunction`: the copy function "avro", COPY TO a new file and COPY FROM with `read_avro`.
pub fn copy_function() -> UserCopyFunction {
    UserCopyFunction {
        name: "avro".to_string(),
        copy_to: Some(Arc::new(write::WriteAvro)),
        copy_from: read_avro_function().functions.into_iter().next(),
    }
}

/// `AvroExtension::Load`: the table functions and the copy function, on the functions of a database.
pub fn register(functions: &UserFunctions) -> Result<()> {
    functions.register_table(read_avro_function())?;
    functions.register_table(TableUdfSet {
        name: "read_single_avro_file".to_string(),
        functions: vec![overload(
            "read_single_avro_file",
            vec![LogicalType::new(LogicalTypeId::Any)],
            Vec::new(),
            Arc::new(read::ReadSingleAvroFile),
        )],
    })?;
    functions.register_table(TableUdfSet {
        name: "avro_metadata".to_string(),
        functions: vec![overload(
            "avro_metadata",
            vec![LogicalType::VARCHAR],
            Vec::new(),
            Arc::new(read::AvroMetadata),
        )],
    })?;
    functions.register_copy(copy_function());
    Ok(())
}
