//! The INET type of IPv4 and IPv6 addresses with their prefix length, its functions, and `html_escape` /
//! `html_unescape`, for PintailDB: a port of the C++ baseline's inet extension
//! (its repository @ fe7f60b, `src/inet_extension.cpp`, with the
//! patches the C++ baseline applies to it).
//!
//! It is compiled in, as excel is: `pintaildb-database` registers it on every new database with the `inet` feature, and
//! `LOAD inet` does nothing more. INET is a STRUCT under the name INET (as the extension's `RegisterType` makes
//! it), so a database file either writes reads in the other; its comparison and order are those of the struct.
//!
//! `ExtensionLoader::RegisterType` is [`UserFunctions::register_type`], the functions are scalar functions of the
//! registry, `+` and `-` overloads of the built-in operators for an INET argument (`AddFunctionOverload`), and the
//! casts to and from VARCHAR are registered for the process
//! ([`pintaildb_common::types::register_extension_type`]), so the casts of nested values and the text of results take
//! them too.

mod charref;
mod escape;
mod functions;
mod ipaddress;

pub use functions::inet_type;

use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_core::function::udf::{
    ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UserFunctions,
};
use std::sync::Arc;

/// A scalar function of the extension: no state, a kernel on the whole chunk.
#[derive(Clone, Copy)]
struct Kernel(fn(&DataChunk, &mut Vector) -> Result<()>);

impl ScalarUdf for Kernel {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(*self))
    }
}

impl ScalarUdfExecutor for Kernel {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        (self.0)(arguments, result)
    }
}

fn overload(
    name: &str,
    arguments: Vec<LogicalType>,
    return_type: LogicalType,
    kernel: fn(&DataChunk, &mut Vector) -> Result<()>,
) -> ScalarUdfOverload {
    ScalarUdfOverload {
        name: name.to_string(),
        arguments,
        varargs: None,
        return_type,
        special_handling: false,
        volatile: false,
        function: Arc::new(Kernel(kernel)),
    }
}

fn set(name: &str, functions: Vec<ScalarUdfOverload>) -> ScalarUdfSet {
    ScalarUdfSet {
        name: name.to_string(),
        functions,
    }
}

/// `LoadInternal`: the INET type, its casts and functions, and the HTML escape functions, in `functions`.
pub fn register(functions: &UserFunctions) -> Result<()> {
    let inet = inet_type();
    functions.register_type("INET", inet.clone())?;
    pintaildb_common::types::register_extension_type(inet.clone(), Arc::new(functions::InetText));
    let unary = |name: &str, return_type: LogicalType, kernel| {
        set(name, vec![overload(name, vec![inet.clone()], return_type, kernel)])
    };
    let binary = |name: &str, right: LogicalType, return_type: LogicalType, kernel| {
        set(
            name,
            vec![overload(name, vec![inet.clone(), right], return_type, kernel)],
        )
    };
    let sets = [
        unary("host", LogicalType::VARCHAR, functions::host),
        unary("family", LogicalType::UTINYINT, functions::family),
        unary("netmask", inet.clone(), functions::netmask),
        unary("network", inet.clone(), functions::network),
        unary("broadcast", inet.clone(), functions::broadcast),
        set(
            "html_escape",
            vec![
                overload(
                    "html_escape",
                    vec![LogicalType::VARCHAR],
                    LogicalType::VARCHAR,
                    escape::html_escape,
                ),
                overload(
                    "html_escape",
                    vec![LogicalType::VARCHAR, LogicalType::BOOLEAN],
                    LogicalType::VARCHAR,
                    escape::html_escape,
                ),
            ],
        ),
        set(
            "html_unescape",
            vec![overload(
                "html_unescape",
                vec![LogicalType::VARCHAR],
                LogicalType::VARCHAR,
                escape::html_unescape,
            )],
        ),
        // overloads of the built-in `-` and `+` (`AddFunctionOverload`)
        binary("-", LogicalType::HUGEINT, inet.clone(), functions::subtract_function),
        binary("+", LogicalType::HUGEINT, inet.clone(), functions::add_function),
        binary("<<=", inet.clone(), LogicalType::BOOLEAN, functions::contains_left),
        binary(">>=", inet.clone(), LogicalType::BOOLEAN, functions::contains_right),
    ];
    for set in sets {
        functions.register_scalar(set)?;
    }
    Ok(())
}
