// Ported from the C++ baseline's aws extension: src/create_aws_legacy_function_stubs.cpp, at the commit
// ../cpp-baseline pins in .github/config/extensions/aws.cmake.
//
//! `load_aws_credentials`, which the extension no longer has: calling it says to create a `credential_chain` secret.

use crate::LOAD_AWS_CREDENTIALS_REMOVED;
use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{
    TableUdf, TableUdfBindInput, TableUdfBinding, TableUdfOverload, TableUdfSet, UserFunctions,
};
use std::sync::Arc;

/// `LoadAWSCredentialsBind`.
struct LoadAwsCredentials;

impl TableUdf for LoadAwsCredentials {
    fn bind(&self, _input: TableUdfBindInput) -> Result<TableUdfBinding> {
        Err(Error::new(ErrorKind::InvalidInput, LOAD_AWS_CREDENTIALS_REMOVED))
    }
}

/// `CreateAwsLegacyFunctionStubs::Register`: `load_aws_credentials()` and `load_aws_credentials(profile)`, each with
/// the named parameters `set_region` and `redact_secret`.
pub fn register(functions: &UserFunctions) -> Result<()> {
    let overload = |arguments: Vec<LogicalType>| {
        Arc::new(TableUdfOverload {
            name: "load_aws_credentials".to_string(),
            arguments,
            named_parameters: vec![
                ("set_region".to_string(), LogicalType::BOOLEAN),
                ("redact_secret".to_string(), LogicalType::BOOLEAN),
            ],
            projection_pushdown: false,
            function: Arc::new(LoadAwsCredentials),
        })
    };
    functions.register_table(TableUdfSet {
        name: "load_aws_credentials".to_string(),
        functions: vec![overload(Vec::new()), overload(vec![LogicalType::VARCHAR])],
    })
}
