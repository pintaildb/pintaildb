//! `iceberg_scan` and the Iceberg metadata functions for PintailDB: a port of the C++ baseline's iceberg extension
//! (its repository @ 4c0c087), for tables read from files and object storage.
//!
//! [`metadata`] finds and reads a table's `metadata.json`, [`manifest`] its manifest list and manifests (Avro, read
//! with [`pintaildb_avro::AvroReader`]), [`scan`] turns a snapshot into a query over `read_parquet` with its deletes,
//! [`puffin`] decodes deletion vectors and [`tables`] gives the metadata table functions. It is compiled in, as avro
//! is: `pintaildb-database` registers it on every new database with the `iceberg` feature. Catalogs (`ATTACH ... (TYPE
//! iceberg)`) and writes are not ported; see `docs/REMAINING_WORK.md`.

mod bounds;
pub mod manifest;
pub mod metadata;
pub mod options;
mod prune;
mod puffin;
mod scan;
mod tables;

use std::sync::Arc;

use pintaildb_common::Result;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_core::function::udf::{
    TableUdf, TableUdfBindInput, TableUdfBinding, TableUdfOverload, TableUdfReplacement, TableUdfSet, UserFunctions,
};

pub use metadata::VERSION_GUESSING_SETTING;
pub use puffin::SKIP_VERIFICATION_SETTING;

/// A setting the extension adds when it loads: its name, description and default.
pub struct Setting {
    pub name: &'static str,
    pub description: &'static str,
    pub default: bool,
}

/// The settings of the extension (`IcebergExtension::Load`), all BOOLEAN.
pub const SETTINGS: &[Setting] = &[
    Setting {
        name: VERSION_GUESSING_SETTING,
        description: "Enable globbing the filesystem (if possible) to find the latest version metadata. This could \
                      result in reading an uncommitted version.",
        default: false,
    },
    Setting {
        name: SKIP_VERIFICATION_SETTING,
        description: "Skip verifying that deletion vectors are stored in valid Puffin files, to read the bare blobs \
                      older versions wrote",
        default: false,
    },
];

/// A function of this extension: each takes the path of a table first.
struct OfTable(Arc<dyn TableUdf>);

impl TableUdf for OfTable {
    fn files(&self, input: &TableUdfBindInput) -> Vec<String> {
        scan::path_parameter(input).into_iter().collect()
    }

    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        self.0.bind(input)
    }

    fn bind_replace(&self, input: &TableUdfBindInput) -> Result<Option<TableUdfReplacement>> {
        self.0.bind_replace(input)
    }
}

fn set(name: &str, named: Vec<(String, LogicalType)>, function: Arc<dyn TableUdf>) -> TableUdfSet {
    TableUdfSet {
        name: name.to_string(),
        functions: vec![Arc::new(TableUdfOverload {
            name: name.to_string(),
            arguments: vec![LogicalType::new(LogicalTypeId::Any)],
            named_parameters: named,
            projection_pushdown: false,
            function: Arc::new(OfTable(function)),
        })],
    }
}

/// `IcebergExtension::Load`: the table functions, on the functions of a database.
pub fn register(functions: &UserFunctions) -> Result<()> {
    let with_snapshot = || options::named_parameters(true);
    let without_snapshot = || options::named_parameters(false);
    functions.register_table(set("iceberg_scan", scan::named_parameters(), scan::function()))?;
    functions.register_table(set("iceberg_metadata", with_snapshot(), Arc::new(tables::Metadata)))?;
    functions.register_table(set(
        "iceberg_snapshots",
        without_snapshot(),
        Arc::new(tables::Snapshots),
    ))?;
    functions.register_table(set("iceberg_history", without_snapshot(), Arc::new(tables::History)))?;
    functions.register_table(set("iceberg_refs", without_snapshot(), Arc::new(tables::Refs)))?;
    functions.register_table(set(
        "iceberg_partition_specs",
        without_snapshot(),
        Arc::new(tables::PartitionSpecs),
    ))?;
    functions.register_table(set("iceberg_manifests", with_snapshot(), Arc::new(tables::Manifests)))?;
    functions.register_table(set("iceberg_files", with_snapshot(), Arc::new(tables::Files)))?;
    Ok(())
}
