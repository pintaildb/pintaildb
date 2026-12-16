// Ported from cpp-baseline/extension/icu/icu_extension.cpp (`IcuBindData`, `ICUCollateFunction`, `ICUSortKeyBind` and the
// collations of `LoadInternal`) @ rust-port-baseline

//! The functions the ICU collations push into a query: `collate_<name>` writes the sort key as a BLOB, and
//! `icu_collate_<name>` and `icu_sort_key` write it in hexadecimal.

use super::{CollationBuffer, Collator, Settings, Strength};
use crate::function::{ScalarFunction, ScalarFunctionSet};
use pintaildb_common::executor::unary_str_to_str_fallible;
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// `IcuBindData::FUNCTION_PREFIX`: the function a collation pushes into a query.
const FUNCTION_PREFIX: &str = "collate_";
/// `IcuBindData::HEX_FUNCTION_PREFIX`: the function collations used before they wrote blobs.
const HEX_FUNCTION_PREFIX: &str = "icu_collate_";
/// The collation inspired by Postgres' "ignore_accents", and the function it pushes.
const NOACCENT_COLLATION: &str = "icu_noaccent";
const NOACCENT_FUNCTION: &str = "noaccent";

/// `SettingsFromTag("und-u-ks-level1-kc-true")`: compare at the primary level, but keep case differences.
fn noaccent_settings() -> Settings {
    Settings {
        strength: Strength::Primary,
        case_level: true,
        ..Settings::default()
    }
}

/// Whether `name` is an ICU collation.
pub fn is_collation(name: &str) -> bool {
    name.eq_ignore_ascii_case(NOACCENT_COLLATION) || Collator::has_collation(name)
}

/// The names of the ICU collations (`LoadInternal`).
pub fn collation_names() -> impl Iterator<Item = &'static str> {
    Collator::collations().chain(std::iter::once(NOACCENT_COLLATION))
}

/// The function an ICU collation pushes into a query.
pub fn collation_function(name: &str) -> String {
    let name = name.to_lowercase();
    if name == NOACCENT_COLLATION {
        format!("{FUNCTION_PREFIX}{NOACCENT_FUNCTION}")
    } else {
        format!("{FUNCTION_PREFIX}{name}")
    }
}

/// `IcuBindData(language, country)` from a collation name, which `ICUSortKeyBind` splits on `_`.
fn collator_of(collation: &str) -> Result<Collator> {
    if collation.split('_').count() > 2 {
        return Err(Error::new(ErrorKind::InvalidInput, "Expected one or two splits"));
    }
    Ok(Collator::new(collation))
}

/// `HexDigits`.
fn push_hex(key: &[u8], out: &mut Vec<u8>) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    for &byte in key {
        out.push(DIGITS[usize::from(byte >> 4)]);
        out.push(DIGITS[usize::from(byte & 0xF)]);
    }
}

/// `ICUCollateFunction`: the sort key of every string, as a blob or in hexadecimal.
fn sort_keys(collator: &Collator, input: &Vector, result: &mut Vector, count: usize, hex: bool) -> Result<()> {
    let mut buffer = CollationBuffer::default();
    unary_str_to_str_fallible(input, result, count, |text, out| {
        collator.sort_key(text, &mut buffer)?;
        // the trailing null byte is not part of the result
        let key = &buffer.key[..buffer.key.len() - 1];
        if hex {
            push_hex(key, out);
        } else {
            out.extend_from_slice(key);
        }
        Ok(())
    })
}

fn unbound(_: &DataChunk, _: &mut Vector) -> Result<()> {
    Err(Error::new(
        ErrorKind::Internal,
        "a collation function runs with its collator",
    ))
}

/// `GetCollateFunction` / `GetICUCollateFunction`: `name(str)` with the collator that `make` builds the first time
/// it runs, shared by the threads that run it.
fn collate_set(name: String, hex: bool, make: impl Fn() -> Collator + Send + Sync + 'static) -> ScalarFunctionSet {
    let return_type = if hex { LogicalType::VARCHAR } else { LogicalType::BLOB };
    let mut function = ScalarFunction::new(&name, vec![LogicalType::VARCHAR], return_type, unbound);
    let collator = Arc::new(OnceLock::new());
    function.bound = Some(Arc::new(move |args: &DataChunk, result: &mut Vector| {
        let collator = collator.get_or_init(&make);
        sort_keys(collator, args.column(0), result, args.len(), hex)
    }));
    let mut set = ScalarFunctionSet::new(&name);
    set.add(function);
    set
}

/// `icu_sort_key(str, collator)`: the collator is a constant (`GetNonNullConstant`); collators are built once per
/// name.
fn icu_sort_key(args: &DataChunk, result: &mut Vector) -> Result<()> {
    static COLLATORS: OnceLock<Mutex<HashMap<String, Arc<Collator>>>> = OnceLock::new();
    let names = args.column(1);
    let unified = names.to_unified(args.len());
    if names.vector_type() != VectorType::Constant || !unified.is_valid(0) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "icu_sort_key: the collator must be a constant that is not NULL",
        ));
    }
    let name = String::from_utf8_lossy(unified.str_at(0)).into_owned();
    let collator = {
        let mut collators = COLLATORS.get_or_init(Default::default).lock().expect("not poisoned");
        match collators.get(&name) {
            Some(collator) => collator.clone(),
            None => {
                let collator = Arc::new(collator_of(&name)?);
                collators.insert(name, collator.clone());
                collator
            }
        }
    };
    sort_keys(&collator, args.column(0), result, args.len(), true)
}

/// The functions of the ICU collations (`LoadInternal`).
pub fn collation_functions() -> Vec<ScalarFunctionSet> {
    let mut sets = Vec::new();
    for name in Collator::collations() {
        sets.push(collate_set(format!("{FUNCTION_PREFIX}{name}"), false, move || {
            Collator::new(name)
        }));
        sets.push(collate_set(format!("{HEX_FUNCTION_PREFIX}{name}"), true, move || {
            Collator::new(name)
        }));
    }
    for (prefix, hex) in [(FUNCTION_PREFIX, false), (HEX_FUNCTION_PREFIX, true)] {
        sets.push(collate_set(format!("{prefix}{NOACCENT_FUNCTION}"), hex, || {
            Collator::with_settings(noaccent_settings())
        }));
    }
    let mut sort_key = ScalarFunctionSet::new("icu_sort_key");
    sort_key.add(ScalarFunction::new(
        "icu_sort_key",
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
        LogicalType::VARCHAR,
        icu_sort_key,
    ));
    sets.push(sort_key);
    sets
}
