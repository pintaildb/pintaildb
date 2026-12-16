// Ported from cpp-baseline/src/main/extension/extension_loader.cpp (`ExtensionLoader::RegisterType`,
// `ExtensionLoader::RegisterCastFunction`) and cpp-baseline/src/function/cast/cast_function_set.cpp
// (`CastFunctionSet::GetCastFunction` consulting `map_info`) @ rust-port-baseline
//
//! Types an extension adds: a type of the engine under an alias of its own (the inet extension's INET is a
//! `STRUCT(ip_type UTINYINT, address HUGEINT, mask USMALLINT)` named INET), whose casts to and from VARCHAR only
//! the extension knows.
//!
//! The C++ baseline keeps those casts in the cast function set of the database, which every cast consults, the
//! casts of nested values and the text of a result included. Here the casts of a database's clients
//! ([`UserCast`](../../pintaildb_core/function/udf/struct.UserCast.html)) are only seen where a statement binds, so
//! the text casts of an extension's type are registered here instead, once for the process: the engine's vector
//! casts take them (`cast_vector`, and through it the casts of lists and structs of the type), and so does
//! [`Value::try_to_string`](crate::value::Value::try_to_string), which every result renderer uses.
//!
//! An extension compiled in registers its types in every database, so one registry for the process is what each
//! database would have.

use crate::Result;
use crate::types::LogicalType;
use crate::vector::Vector;
use parking_lot::RwLock;
use std::sync::Arc;

/// The casts between VARCHAR and a type an extension adds.
pub trait ExtensionTypeText: Send + Sync {
    /// The cast to VARCHAR of the `count` rows of `source`, of the extension's type, into `result`, a VARCHAR
    /// vector.
    fn cast_to_varchar(&self, source: &Vector, result: &mut Vector, count: usize) -> Result<()>;

    /// The cast of the `count` rows of `source`, a VARCHAR vector, into `result`, of the extension's type. With
    /// `try_cast` (TRY_CAST) a row that does not cast is NULL; else it is the error of the cast.
    fn cast_from_varchar(&self, source: &Vector, result: &mut Vector, count: usize, try_cast: bool) -> Result<()>;
}

/// The types extensions registered, each with its text casts. Few: a list is enough.
static TYPES: RwLock<Vec<(LogicalType, Arc<dyn ExtensionTypeText>)>> = RwLock::new(Vec::new());

/// Registers the text casts of `ty`, an extension's type (which has an alias), in place of any it had.
pub fn register_extension_type(ty: LogicalType, text: Arc<dyn ExtensionTypeText>) {
    debug_assert!(ty.alias().is_some(), "an extension's type has a name of its own");
    let mut types = TYPES.write();
    match types.iter_mut().find(|(registered, _)| *registered == ty) {
        Some(slot) => slot.1 = text,
        None => types.push((ty, text)),
    }
}

/// The text casts of `ty`, if it is a type an extension registered.
pub fn extension_type_text(ty: &LogicalType) -> Option<Arc<dyn ExtensionTypeText>> {
    // a type without an alias is the engine's own: no lock for it
    ty.alias()?;
    TYPES
        .read()
        .iter()
        .find(|(registered, _)| registered == ty)
        .map(|(_, text)| text.clone())
}
