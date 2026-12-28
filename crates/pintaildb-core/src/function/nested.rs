// Ported from cpp-baseline/extension/core_functions/scalar/{list/list_value,array/array_value,map/map}.cpp
// and cpp-baseline/src/function/scalar/{struct/struct_pack,struct/struct_extract,list/list_extract}.cpp
// @ rust-port-baseline
//
//! The functions that build nested values and take them apart. Their types depend on their
//! arguments, so the binder hands them to [`bind_nested_function`] instead of resolving an
//! overload. Most run row by row over [`Value`]s.

use super::ScalarFunction;
use super::binder::expression_return_type;
use super::combine_types::{normalize_type, try_max_logical_type};
use crate::planner::expression::{BoundExpr, BoundExprKind};
use pintaildb_common::string_util::{candidates_message, similarity_rating, top_n_strings};
use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, SelectionVector, UnifiedFormat, Vector, VectorType, max_index};
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

fn binder_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Binder, message)
}

fn invalid_input(message: &str) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// Whether [`bind_nested_function`] binds the function `name`.
pub fn is_nested_function(name: &str) -> bool {
    super::json::is_json_function(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "list_value"
                | "list_pack"
                | "unpivot_list"
                | "array_value"
                | "row"
                | "struct_pack"
                | "map"
                | "struct_extract"
                | "struct_extract_at"
                | "list_extract"
                | "list_element"
                | "array_extract"
                | "union_extract"
                | "union_value"
                | "union_tag"
                | "enum_first"
                | "enum_last"
                | "enum_range"
                | "enum_code"
                | "enum_range_boundary"
        )
}

/// Runs `f` on the arguments of each row.
pub(super) fn row_wise(args: &DataChunk, result: &mut Vector, f: impl Fn(&[Value]) -> Result<Value>) -> Result<()> {
    let count = args.len();
    result.prepare_flat(count.max(1));
    let mut row = Vec::with_capacity(args.column_count());
    for i in 0..count {
        row.clear();
        row.extend(args.columns().iter().map(|c| c.get_value(i)));
        let value = f(&row)?;
        result.set_value(i, &value)?;
    }
    Ok(())
}

/// `ListValueFunction`, for `array_value` too: the arguments, whose rows woven into one another are the elements.
fn list_value(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let size = args.column_count();
    let ty = result.logical_type();
    let is_array = ty.physical_type() == PhysicalType::Array;
    let element = ty.child_type().expect("a LIST or ARRAY has an element type");
    if !args.columns().iter().all(|arg| arg.logical_type() == element) {
        return list_value_by_row(args, result);
    }
    let elements = (count > 0 && size > 0).then(|| Vector::interleaved(args.columns(), count));
    result.prepare_flat(count.max(1));
    if is_array {
        if let Some(elements) = elements {
            *result.array_child_mut() = elements;
        }
        return Ok(());
    }
    if let Some(elements) = elements {
        *result.list_child_mut() = elements;
        result.set_list_size(count * size);
    }
    for (row, entry) in result.data_mut::<ListEntry>()[..count].iter_mut().enumerate() {
        *entry = ListEntry::new((row * size) as u64, size as u64);
    }
    Ok(())
}

/// [`list_value`] of arguments that are not of the element type, which is the error of [`Value::new`].
fn list_value_by_row(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        Value::new(ty.clone(), ValueData::List(row.to_vec()))
    })
}

/// `StructPackFunction`: the arguments, flat, as the fields of the STRUCT, which share their data; no row is copied.
fn struct_pack(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let mut packed = Vector::new(result.logical_type().clone(), count.max(1));
    let fields = packed.struct_children_mut();
    let same = fields.len() == args.column_count()
        && fields
            .iter()
            .zip(args.columns())
            .all(|(field, arg)| field.logical_type() == arg.logical_type());
    if !same {
        let ty = result.logical_type().clone();
        return row_wise(args, result, |row| {
            Value::new(ty.clone(), ValueData::Struct(row.to_vec()))
        });
    }
    for (field, arg) in fields.iter_mut().zip(args.columns()) {
        let mut arg = arg.clone();
        arg.flatten(count);
        *field = arg;
    }
    *result = packed;
    Ok(())
}

/// `MapFunction`: the keys and values of a row pairwise, as its entries.
fn map_function(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let entry = ty.child_type().expect("MAP has an entry type").clone();
    row_wise(args, result, |row| {
        let [keys, values] = row else {
            return Value::new(ty.clone(), ValueData::List(Vec::new()));
        };
        if keys.is_null() || values.is_null() {
            return Ok(Value::null(ty.clone()));
        }
        let (ValueData::List(keys), ValueData::List(values)) = (keys.data(), values.data()) else {
            unreachable!("map takes lists");
        };
        if keys.len() != values.len() {
            return Err(invalid_input(
                "The map key list does not align with the map value list.",
            ));
        }
        let mut entries = Vec::with_capacity(keys.len());
        for (i, (key, value)) in keys.iter().zip(values).enumerate() {
            if key.is_null() {
                return Err(invalid_input("Map keys can not be NULL."));
            }
            if keys[..i].contains(key) {
                return Err(invalid_input("Map keys must be unique."));
            }
            entries.push(Value::new(
                entry.clone(),
                ValueData::Struct(vec![key.clone(), value.clone()]),
            )?);
        }
        Value::new(ty.clone(), ValueData::List(entries))
    })
}

/// `struct_extract` with the (0-based) field index as the second argument: the field's vector, NULL where the STRUCT
/// is, for a constant index (as the binder makes it); a value a row otherwise.
fn struct_extract(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let index = args.column(1);
    if index.vector_type() == VectorType::Constant
        && let Some(index) = index.get_value(0).as_i128().and_then(|i| usize::try_from(i).ok())
    {
        let mut input = args.column(0).clone();
        input.flatten(count);
        if let Some(field) = input.struct_children().get(index)
            && field.logical_type() == result.logical_type()
        {
            let mut field = field.clone();
            field.flatten(count);
            if !input.validity().all_valid() {
                for row in 0..count {
                    if !input.validity().is_valid(row) {
                        field.set_null(row, true);
                    }
                }
            }
            *result = field;
            return Ok(());
        }
    }
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        let index = row[1].as_i128().expect("a field index") as usize;
        Ok(match row[0].data() {
            ValueData::Struct(fields) => fields[index].clone(),
            _ => Value::null(ty.clone()),
        })
    })
}

/// `union_value`: a UNION of one member.
fn union_value(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        Value::new(ty.clone(), ValueData::Struct(vec![Value::utinyint(0), row[0].clone()]))
    })
}

/// `union_extract` with the (0-based) member index as the second argument: NULL unless the tag
/// selects that member.
fn union_extract(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        let index = row[1].as_i128().expect("a member index") as usize;
        Ok(match row[0].data() {
            ValueData::Struct(fields) if fields[0].as_i128() == Some(index as i128) => fields[index + 1].clone(),
            _ => Value::null(ty.clone()),
        })
    })
}

/// `ExecuteListExtract`, for a LIST or an ARRAY: 1-based, negative from the end, NULL out of range. Finds where the
/// element of each row is among the elements of all lists, and takes those.
fn list_extract(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let [lists, indexes] = args.columns() else {
        unreachable!("bound with a list and an index")
    };
    let rows = lists.to_unified(count);
    let mut stored = lists;
    while let Some((_, inner)) = stored.dictionary() {
        stored = inner;
    }
    let (elements, found) = match lists.logical_type().array_size() {
        Some(size) => {
            let size = u64::from(size);
            let entry = |at: usize| ListEntry::new(at as u64 * size, size);
            (stored.array_child(), find_elements(&rows, entry, indexes, count))
        }
        None => {
            let entries = rows.data::<ListEntry>();
            (
                stored.list_child(),
                find_elements(&rows, |at| entries[at], indexes, count),
            )
        }
    };
    let Some((positions, missing)) = found else {
        *result = Vector::constant_null(result.logical_type().clone());
        return Ok(());
    };
    // copying a STRUCT or an ARRAY copies all it holds, of which the query may read one part (`a[1][2]`): such rows stay
    // where they are, unless they would keep many more elements in memory
    let nested = matches!(elements.physical_type(), PhysicalType::Struct | PhysicalType::Array);
    let in_place = nested && missing.is_empty() && max_index(&positions) as usize / 16 < count;
    let mut taken = elements.clone();
    taken.slice(&SelectionVector::from_vec(positions), count);
    if !in_place {
        taken.flatten(count);
    }
    if nested {
        missing.iter().for_each(|&row| taken.set_null(row, true));
    } else if !missing.is_empty() {
        let validity = taken.validity_mut();
        missing.iter().for_each(|&row| validity.set_invalid(row));
    }
    *result = taken;
    Ok(())
}

/// Where the element that `indexes` asks for is, for each row of lists whose entries `entry` gives, and the rows
/// without one, which have the place of another row's. `None` if no row has one.
fn find_elements(
    lists: &UnifiedFormat,
    entry: impl Fn(usize) -> ListEntry,
    indexes: &Vector,
    count: usize,
) -> Option<(Vec<u32>, Vec<usize>)> {
    let indexes = indexes.to_unified(count);
    let values = indexes.data::<i64>();
    let index_of = |row: usize| indexes.is_valid(row).then(|| values[indexes.sel.get(row)]);
    if count > 0 && matches!(indexes.sel, SelectionVector::Zero) {
        let index = index_of(0)?;
        return find_elements_at(lists, entry, |_| Some(index), count);
    }
    find_elements_at(lists, entry, index_of, count)
}

/// [`find_elements`] by the index of each row, `None` for NULL.
fn find_elements_at(
    lists: &UnifiedFormat,
    entry: impl Fn(usize) -> ListEntry,
    index_of: impl Fn(usize) -> Option<i64>,
    count: usize,
) -> Option<(Vec<u32>, Vec<usize>)> {
    let all_valid = lists.validity.all_valid();
    let mut missing = Vec::new();
    let mut first = None;
    let mut positions: Vec<u32> = (0..count)
        .map(|row| {
            let at = lists.sel.get(row);
            let position = index_of(row)
                .filter(|_| all_valid || lists.validity.is_valid(at))
                .and_then(|index| element_position(entry(at), index));
            match position {
                Some(position) => {
                    first.get_or_insert(position as u32);
                    position as u32
                }
                None => {
                    missing.push(row);
                    0
                }
            }
        })
        .collect();
    let first = first?;
    missing.iter().for_each(|&row| positions[row] = first);
    Some((positions, missing))
}

/// `TryGetChildOffset`: where element `index` of a list is.
#[inline]
fn element_position(list: ListEntry, index: i64) -> Option<u64> {
    let within = match index {
        0 => return None,
        1.. => Some(index as u64 - 1).filter(|&within| within < list.length),
        _ => list.length.checked_sub(index.unsigned_abs()),
    };
    within.map(|within| list.offset + within)
}

/// `array_extract` on a VARCHAR: the character at a position.
fn string_extract(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        let (ValueData::Bytes(bytes), Some(index)) = (row[0].data(), row[1].as_i128()) else {
            return Ok(Value::null(LogicalType::VARCHAR));
        };
        let text = String::from_utf8_lossy(bytes);
        let offset = i64::try_from(index).unwrap_or(if index < 0 { i64::MIN } else { i64::MAX });
        super::strings::check_substring_range(bytes.len(), offset, 1)?;
        let length = text.chars().count() as i128;
        let position = if index < 0 { index + length } else { index - 1 };
        let character = usize::try_from(position)
            .ok()
            .filter(|_| index != 0)
            .and_then(|p| text.chars().nth(p));
        Ok(Value::varchar(character.map(String::from).unwrap_or_default()))
    })
}

/// `map_extract_value`: the value of a key, or NULL.
fn map_extract(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        if let ValueData::List(entries) = row[0].data() {
            for entry in entries {
                if let ValueData::Struct(fields) = entry.data()
                    && fields[0] == row[1]
                {
                    return Ok(fields[1].clone());
                }
            }
        }
        Ok(Value::null(ty.clone()))
    })
}

pub(crate) fn bound_function(
    name: &str,
    children: Vec<BoundExpr>,
    return_type: LogicalType,
    callback: super::ScalarCallback,
) -> BoundExpr {
    let arguments = children.iter().map(|c| c.return_type.clone()).collect();
    let function = ScalarFunction::new(name, arguments, return_type.clone(), callback);
    BoundExpr::new(
        BoundExprKind::Function {
            function: Arc::new(function),
            children,
            is_operator: false,
        },
        return_type,
    )
}

/// The type of the elements of `list_value` and `array_value`.
fn element_type(name: &str, children: &[BoundExpr]) -> Result<LogicalType> {
    let mut element = LogicalType::SQLNULL;
    for child in children {
        let ty = expression_return_type(child);
        // an aggregate state after only NULLs is the element type (`ResolveTemplate`), which the maximum of the
        // two types does not give
        if element.id() == pintaildb_common::types::LogicalTypeId::SqlNull && ty.is_aggregate_state() {
            element = ty;
            continue;
        }
        element = try_max_logical_type(&element, &ty).ok_or_else(|| {
            let types: Vec<String> = children.iter().map(|c| c.return_type.to_string()).collect();
            binder_error(format!(
                "No function matches the given name and argument types '{name}({})'. You might need to add explicit \
                 type casts.\nCannot deduce template type 'T' in function: '{name}'\nCandidates for 'T': {element}, {ty}",
                types.join(", ")
            ))
        })?;
    }
    Ok(normalize_type(&element))
}

fn bind_list_value(name: &str, children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let element = element_type(name, &children)?;
    let children = children.into_iter().map(|c| c.cast_to(&element, false)).collect();
    Ok(bound_function(name, children, LogicalType::list(element), list_value))
}

/// `UnpivotBind`: a list of columns, whose types have to go together.
fn bind_unpivot_list(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let mut element = LogicalType::SQLNULL;
    for child in &children {
        let ty = expression_return_type(child);
        // an aggregate state after only NULLs is the element type (`ResolveTemplate`), which the maximum of the
        // two types does not give
        if element.id() == pintaildb_common::types::LogicalTypeId::SqlNull && ty.is_aggregate_state() {
            element = ty;
            continue;
        }
        element = try_max_logical_type(&element, &ty).ok_or_else(|| {
            binder_error(format!(
                "Cannot unpivot columns of types {element} and {ty} - an explicit cast is required"
            ))
        })?;
    }
    let element = normalize_type(&element);
    let children = children.into_iter().map(|c| c.cast_to(&element, false)).collect();
    Ok(bound_function(
        "unpivot_list",
        children,
        LogicalType::list(element),
        list_value,
    ))
}

fn bind_array_value(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    if children.is_empty() {
        return Err(invalid_input("array_value requires at least one argument"));
    }
    let element = element_type("array_value", &children)?;
    let size = children.len() as u32;
    let children = children.into_iter().map(|c| c.cast_to(&element, false)).collect();
    Ok(bound_function(
        "array_value",
        children,
        LogicalType::array(element, size),
        list_value,
    ))
}

pub fn bind_struct_pack(names: Vec<String>, children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let mut fields: Vec<(String, LogicalType)> = Vec::with_capacity(children.len());
    // `FunctionBindError::DuplicateArgument`: a name given twice as a named argument
    for (at, name) in names.iter().enumerate() {
        if !name.is_empty() && names[..at].iter().any(|other| other.eq_ignore_ascii_case(name)) {
            return Err(binder_error(format!(
                "Duplicate named argument \"{}\" in 'struct_pack'",
                name.replace('"', "\"\"")
            )));
        }
    }
    for (name, child) in names.into_iter().zip(&children) {
        let name = if name.is_empty() { child.alias.clone() } else { name };
        if name.is_empty() {
            // the overload takes only named arguments (`kwargs`)
            let types: Vec<String> = children
                .iter()
                .map(|c| super::binder::expression_return_type(c).to_string())
                .collect();
            return Err(binder_error(format!(
                "No function matches the given name and argument types 'struct_pack({})'. You might need to add \
                 explicit type casts.",
                types.join(", ")
            )));
        }
        if fields.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
            return Err(binder_error(format!("Duplicate struct entry name \"{name}\"")));
        }
        fields.push((name, child.return_type.clone()));
    }
    Ok(bound_function(
        "struct_pack",
        children,
        LogicalType::struct_type(fields),
        struct_pack,
    ))
}

fn bind_row(children: Vec<BoundExpr>) -> BoundExpr {
    let types = children.iter().map(|c| c.return_type.clone()).collect();
    bound_function("row", children, LogicalType::tuple(types), struct_pack)
}

fn bind_union_value(names: Vec<String>, children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let ([name], [child]) = (names.as_slice(), children.as_slice()) else {
        return Err(binder_error("union_value takes exactly one argument"));
    };
    let name = if name.is_empty() {
        child.alias.clone()
    } else {
        name.clone()
    };
    if name.is_empty() {
        return Err(binder_error(
            "Need named argument for union tag, e.g. UNION_VALUE(a := b)",
        ));
    }
    let ty = LogicalType::union_type(vec![(name, child.return_type.clone())]);
    Ok(bound_function("union_value", children, ty, union_value))
}

/// `union_tag`: the name of the selected member, as an ENUM of the member names.
fn union_tag(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        Ok(match row[0].data() {
            ValueData::Struct(fields) => match fields[0].as_i128() {
                Some(tag) => match usize::try_from(tag) {
                    Ok(tag) if tag < ty.enum_values().len() => Value::enum_value(&ty, tag),
                    _ => return Err(pintaildb_common::value::union_tag_error(tag, ty.enum_values().len())),
                },
                None => Value::null(ty.clone()),
            },
            _ => Value::null(ty.clone()),
        })
    })
}

fn bind_union_tag(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let ty = children[0].return_type.clone();
    if ty.id() == LogicalTypeId::SqlNull {
        return Ok(BoundExpr::constant(Value::sql_null()));
    }
    if ty.id() != LogicalTypeId::Union {
        return Err(binder_error(
            "First argument to union_tag function must be a union type.",
        ));
    }
    let names = ty.struct_children()[1..].iter().map(|(n, _)| n.clone()).collect();
    Ok(bound_function(
        "union_tag",
        children,
        LogicalType::enum_type(names),
        union_tag,
    ))
}

/// `enum_code`: the position of a value in its ENUM.
fn enum_code(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        row[0].reinterpret(&ty)
    })
}

/// `enum_first`, `enum_last`, `enum_range` and `enum_code`.
fn bind_enum_function(name: &str, children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let ty = children[0].return_type.clone();
    if ty.id() != LogicalTypeId::Enum {
        return Err(binder_error("This function needs an ENUM as an argument"));
    }
    let values = ty.enum_values();
    let text = |value: Option<&String>| value.map_or(Value::null(LogicalType::VARCHAR), |v| Value::varchar(v.clone()));
    Ok(match name {
        "enum_first" => BoundExpr::constant(text(values.first())),
        "enum_last" => BoundExpr::constant(text(values.last())),
        "enum_range" => {
            let items = values.iter().map(|v| Value::varchar(v.clone())).collect();
            BoundExpr::constant(Value::list(LogicalType::VARCHAR, items)?)
        }
        _ => {
            let code = match ty.physical_type() {
                PhysicalType::UInt8 => LogicalType::UTINYINT,
                PhysicalType::UInt16 => LogicalType::USMALLINT,
                _ => LogicalType::UINTEGER,
            };
            bound_function("enum_code", children, code, enum_code)
        }
    })
}

/// `enum_range_boundary`: the values between two values of an ENUM; NULL leaves that side open.
fn enum_range_boundary(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = args.column(0).logical_type().clone();
    let enum_type = if ty.id() == LogicalTypeId::Enum {
        ty
    } else {
        args.column(1).logical_type().clone()
    };
    let values = enum_type.enum_values();
    let position = |value: &Value| {
        value
            .reinterpret(&LogicalType::new(value_type(&enum_type)))
            .ok()?
            .as_i128()
    };
    row_wise(args, result, |row| {
        let start = position(&row[0]).unwrap_or(0) as usize;
        let end = position(&row[1]).map_or(values.len(), |e| e as usize + 1);
        let items = values
            .iter()
            .take(end)
            .skip(start)
            .map(|v| Value::varchar(v.clone()))
            .collect();
        Value::list(LogicalType::VARCHAR, items)
    })
}

/// The unsigned integer type an ENUM is stored as.
fn value_type(ty: &LogicalType) -> LogicalTypeId {
    match ty.physical_type() {
        PhysicalType::UInt8 => LogicalTypeId::UTinyInt,
        PhysicalType::UInt16 => LogicalTypeId::USmallInt,
        _ => LogicalTypeId::UInteger,
    }
}

fn bind_enum_range_boundary(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let [start, end] = children.as_slice() else {
        return Err(binder_error("This function needs an ENUM as an argument"));
    };
    let is_enum = |c: &BoundExpr| c.return_type.id() == LogicalTypeId::Enum;
    let is_null = |c: &BoundExpr| c.return_type.id() == LogicalTypeId::SqlNull;
    if (!is_enum(start) && !is_null(start)) || (!is_enum(end) && !is_null(end)) || (is_null(start) && is_null(end)) {
        return Err(binder_error("This function needs an ENUM as an argument"));
    }
    if is_enum(start) && is_enum(end) && start.return_type != end.return_type {
        return Err(binder_error("The parameters need to link to ONLY one enum OR be NULL "));
    }
    Ok(bound_function(
        "enum_range_boundary",
        children,
        LogicalType::list(LogicalType::VARCHAR),
        enum_range_boundary,
    ))
}

fn bind_map(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    match <[BoundExpr; 2]>::try_from(children) {
        Ok([keys, values]) => {
            // `MapFun`: (LIST(K), LIST(V)), so anything else matches no overload
            let no_match = || super::lists::no_match("map", &[keys.clone(), values.clone()]);
            let element = |child: &BoundExpr| match child.return_type.id() {
                LogicalTypeId::List | LogicalTypeId::Array => Ok(child.return_type.child_type().unwrap().clone()),
                LogicalTypeId::SqlNull => Ok(LogicalType::SQLNULL),
                _ => Err(no_match()),
            };
            let (key, value) = (element(&keys)?, element(&values)?);
            let keys = keys.cast_to(&LogicalType::list(key.clone()), false);
            let values = values.cast_to(&LogicalType::list(value.clone()), false);
            Ok(bound_function(
                "map",
                vec![keys, values],
                LogicalType::map(key, value),
                map_function,
            ))
        }
        Err(children) if children.is_empty() => Ok(bound_function(
            "map",
            children,
            LogicalType::map(LogicalType::SQLNULL, LogicalType::SQLNULL),
            map_function,
        )),
        Err(children) => {
            let types: Vec<String> = children.iter().map(|c| c.return_type.to_string()).collect();
            Err(binder_error(format!(
                "No function matches the given name and argument types 'map({})'. You might need to add explicit \
                 type casts.",
                types.join(", ")
            )))
        }
    }
}

/// `ResolveStructEntryByName`.
fn struct_field_by_name(ty: &LogicalType, key: &str) -> Result<usize> {
    if key.is_empty() {
        return Err(binder_error("Key name for struct_extract must not be empty"));
    }
    let children = ty.struct_children();
    if let Some(index) = children.iter().position(|(n, _)| n.eq_ignore_ascii_case(key)) {
        return Ok(index);
    }
    let scored: Vec<(String, f64)> = children
        .iter()
        .map(|(n, _)| (n.clone(), similarity_rating(n, key)))
        .collect();
    let message = candidates_message(&top_n_strings(scored), "Candidate Entries");
    Err(binder_error(format!("Could not find key {key} in struct\n{message}")))
}

/// `ResolveStructEntryByIndex`: a 1-based index, as a 0-based one.
fn struct_field_by_index(ty: &LogicalType, index: i64) -> Result<usize> {
    let size = ty.struct_children().len();
    if index <= 0 || index as usize > size {
        return Err(binder_error(format!(
            "Key index {index} for struct_extract out of range - expected an index between 1 and {size}"
        )));
    }
    Ok(index as usize - 1)
}

/// `union_extract` with a constant key.
fn bind_union_extract(child: BoundExpr, key: &BoundExpr) -> Result<BoundExpr> {
    // a NULL constant folds before the bind callback resolves the return type
    let null_constant = |e: &BoundExpr| matches!(&e.kind, BoundExprKind::Constant(value) if value.is_null());
    if null_constant(&child) || matches!(&child.kind, BoundExprKind::Cast { child, .. } if null_constant(child)) {
        return Ok(BoundExpr::constant(Value::sql_null()));
    }
    let ty = child.return_type.clone();
    let BoundExprKind::Constant(key) = &key.kind else {
        return Err(binder_error("Key name for union_extract needs to be a constant string"));
    };
    let key = key.try_to_string()?;
    let members = &ty.struct_children()[1..];
    let Some(index) = members.iter().position(|(n, _)| n.eq_ignore_ascii_case(&key)) else {
        let scored: Vec<(String, f64)> = members
            .iter()
            .map(|(n, _)| (n.clone(), similarity_rating(n, &key)))
            .collect();
        let message = candidates_message(&top_n_strings(scored), "Candidate Entries");
        return Err(binder_error(format!(
            "Could not find key \"{key}\" in union\n{message}"
        )));
    };
    let member = members[index].1.clone();
    let index = BoundExpr::constant(Value::bigint(index as i64));
    Ok(bound_function(
        "union_extract",
        vec![child, index],
        member,
        union_extract,
    ))
}

/// `struct_extract` of the field at `index` of a STRUCT.
pub(crate) fn struct_extract_at_index(child: BoundExpr, index: usize) -> Option<BoundExpr> {
    let member = child.return_type.struct_children().get(index)?.1.clone();
    let index = BoundExpr::constant(Value::bigint(index as i64));
    Some(bound_function(
        "struct_extract",
        vec![child, index],
        member,
        struct_extract,
    ))
}

/// `StructExtractResolveTypes` with a constant key.
fn bind_struct_extract(child: BoundExpr, key: BoundExpr) -> Result<BoundExpr> {
    bind_struct_extract_with(child, key, false)
}

fn bind_struct_extract_with(child: BoundExpr, key: BoundExpr, at: bool) -> Result<BoundExpr> {
    let ty = child.return_type.clone();
    if ty.id() == LogicalTypeId::Union {
        return bind_union_extract(child, &key);
    }
    if ty.id() == LogicalTypeId::Variant {
        return super::variant::bind_extract(child, key);
    }
    // `BindOperatorExpression`: `g.x` of a GEOMETRY is `vertex_extract(g, 'x')`
    if ty.id() == LogicalTypeId::Geometry {
        return Ok(super::geometry::bind_vertex_extract(child, key));
    }
    if super::json::is_json_type(&ty) {
        return super::json::bind_function("json_extract", vec![child, key], &|_| Ok(LogicalType::VARCHAR));
    }
    // the overloads take a STRUCT, which no other type casts to
    if !matches!(ty.id(), LogicalTypeId::Struct | LogicalTypeId::Tuple) {
        return Err(super::lists::no_match("struct_extract", &[child, key]));
    }
    if ty.struct_children().is_empty() {
        return Err(binder_error("Can't extract something from an empty struct"));
    }
    // a foldable key (`(-1)::BIGINT`) is a constant
    let key = if key.is_foldable() && !matches!(key.kind, BoundExprKind::Constant(_)) {
        match crate::execution::expression_executor::evaluate_scalar(&key) {
            Ok(value) => BoundExpr::constant(value),
            Err(_) => key,
        }
    } else {
        key
    };
    let BoundExprKind::Constant(key) = &key.kind else {
        return Err(binder_error(
            "Argument #2 in function struct_extract must be a constant expression",
        ));
    };
    let index = if key.logical_type().id() == LogicalTypeId::Varchar {
        if ty.id() == LogicalTypeId::Tuple {
            return Err(binder_error(
                "struct_extract with a string key cannot be used on an unnamed struct, use a numeric index instead",
            ));
        }
        struct_field_by_name(&ty, &key.try_to_string()?)?
    } else {
        if ty.id() != LogicalTypeId::Tuple && !at {
            return Err(binder_error(
                "struct_extract with an integer key can only be used on unnamed structs, use a string key instead",
            ));
        }
        struct_field_by_index(&ty, key.as_i128().unwrap_or(0) as i64)?
    };
    let member = ty.struct_children()[index].1.clone();
    let index = BoundExpr::constant(Value::bigint(index as i64));
    Ok(bound_function(
        "struct_extract",
        vec![child, index],
        member,
        struct_extract,
    ))
}

/// The type a template takes from two of its occurrences (`FunctionBinder` template deduction): the type
/// both have in common, where a VARCHAR next to a type that is not a string has none.
pub(crate) fn deduce_template(first: &LogicalType, second: &LogicalType) -> Option<LogicalType> {
    let varchar = |t: &LogicalType| t.id() == LogicalTypeId::Varchar;
    let stringy = |t: &LogicalType| {
        matches!(
            t.id(),
            LogicalTypeId::Varchar | LogicalTypeId::StringLiteral | LogicalTypeId::SqlNull | LogicalTypeId::Enum
        )
    };
    if (varchar(first) && !stringy(second)) || (varchar(second) && !stringy(first)) {
        return None;
    }
    try_max_logical_type(first, second).map(|t| normalize_type(&t))
}

/// `list_extract` and `array_extract`, on anything that can be indexed.
fn bind_extract(name: &str, child: BoundExpr, key: BoundExpr) -> Result<BoundExpr> {
    let ty = child.return_type.clone();
    match ty.id() {
        LogicalTypeId::Struct | LogicalTypeId::Tuple | LogicalTypeId::Union | LogicalTypeId::Variant => {
            bind_struct_extract(child, key)
        }
        // of list_extract's `(LIST, BIGINT)` and `(VARCHAR, BIGINT)`, a NULL takes the string one
        LogicalTypeId::SqlNull if name == "list_extract" => Ok(BoundExpr::constant(Value::null(LogicalType::VARCHAR))),
        LogicalTypeId::SqlNull => Ok(BoundExpr::constant(Value::sql_null())),
        LogicalTypeId::List | LogicalTypeId::Array => {
            let element = ty.child_type().expect("a child type").clone();
            let key = key.cast_to(&LogicalType::BIGINT, false);
            Ok(bound_function(name, vec![child, key], element, list_extract))
        }
        LogicalTypeId::Map => {
            let children = ty.child_type().expect("an entry type").struct_children();
            let (key_type, value_type) = (children[0].1.clone(), children[1].1.clone());
            // the key of an empty map is no type to cast to: the template `K` is the key's type
            if key_type.id() == LogicalTypeId::SqlNull {
                return Ok(bound_function(name, vec![child, key], value_type, map_extract));
            }
            let arg = expression_return_type(&key);
            let Some(common) = deduce_template(&key_type, &arg) else {
                return Err(binder_error(format!(
                    "No function matches the given name and argument types '{name}({ty}, {arg})'. You might need \
                     to add explicit type casts.\n\tCannot deduce template type 'K', it was inferred to be:\n  - \
                     '{key_type}', from first occurrence\n  - '{arg}', which is incompatible with the previously \
                     inferred type"
                )));
            };
            let child = if common == key_type {
                child
            } else {
                child.cast_to(&LogicalType::map(common.clone(), value_type.clone()), false)
            };
            let key = key.cast_to(&common, false);
            Ok(bound_function(name, vec![child, key], value_type, map_extract))
        }
        _ if ty.physical_type() == PhysicalType::Varchar => {
            let key = key.cast_to(&LogicalType::BIGINT, false);
            Ok(bound_function(
                name,
                vec![child, key],
                LogicalType::VARCHAR,
                string_extract,
            ))
        }
        // with `old_implicit_casting`, anything casts to the string overload
        _ if super::cast_rules::implicit_cast(&ty, &LogicalType::VARCHAR) >= 0 && ty.id() != LogicalTypeId::Blob => {
            bind_extract(name, child.cast_to(&LogicalType::VARCHAR, false), key)
        }
        _ => Err(binder_error(format!(
            "No function matches the given name and argument types '{name}({ty}, {})'. You might need to add \
             explicit type casts.",
            key.return_type
        ))),
    }
}

/// Binds a function of [`is_nested_function`]; `names` are the names of its arguments.
pub fn bind_nested_function(name: &str, names: Vec<String>, children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "list_value" | "list_pack" => bind_list_value(&lower, children),
        "unpivot_list" => bind_unpivot_list(children),
        "array_value" => bind_array_value(children),
        "row" => Ok(bind_row(children)),
        "struct_pack" => bind_struct_pack(names, children),
        "map" => bind_map(children),
        "union_value" => bind_union_value(names, children),
        "union_tag" | "enum_first" | "enum_last" | "enum_range" | "enum_code" if children.len() != 1 => {
            Err(binder_error(format!(
                "No function matches the given name and argument types of '{lower}'. You might need to add explicit \
                 type casts."
            )))
        }
        "union_tag" => bind_union_tag(children),
        "enum_first" | "enum_last" | "enum_range" | "enum_code" => bind_enum_function(&lower, children),
        "enum_range_boundary" => bind_enum_range_boundary(children),
        _ => {
            let Ok([child, key]) = <[BoundExpr; 2]>::try_from(children) else {
                return Err(binder_error(format!(
                    "No function matches the given name and argument types of '{lower}'. You might need to add \
                     explicit type casts."
                )));
            };
            match lower.as_str() {
                "union_extract" if !matches!(child.return_type.id(), LogicalTypeId::Union | LogicalTypeId::Unknown) => {
                    Err(binder_error("union_extract can only take a union parameter"))
                }
                "struct_extract" | "struct_extract_at" if child.return_type.id() == LogicalTypeId::Variant => Err(
                    binder_error("struct_extract can only be used on a STRUCT, not on VARIANT"),
                ),
                // `GetExtractAtFunction`: a position into any struct
                "struct_extract_at" => bind_struct_extract_with(child, key, true),
                "struct_extract" | "union_extract" => bind_struct_extract(child, key),
                _ => bind_extract(&lower, child, key),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: usize = 90;

    /// Row `i` of a column of `ty`: every sixth is NULL.
    fn value(ty: &LogicalType, i: usize) -> Value {
        if i % 6 == 4 {
            return Value::null(ty.clone());
        }
        let nested = |ty: &LogicalType, count: usize| (0..count).map(|k| value(ty, i + k)).collect();
        let data = match ty.physical_type() {
            PhysicalType::Bool => ValueData::Bool(i.is_multiple_of(2)),
            PhysicalType::Int32 => ValueData::Int32(i as i32),
            PhysicalType::Int64 => ValueData::Int64(-(i as i64)),
            PhysicalType::Int128 => ValueData::Int128(i as i128),
            PhysicalType::Double => ValueData::Double(i as f64 / 4.0),
            PhysicalType::UInt8 => ValueData::UInt8((i % 3) as u8),
            PhysicalType::Varchar if i.is_multiple_of(2) => ValueData::Bytes(format!("{i}").into_bytes()),
            PhysicalType::Varchar => ValueData::Bytes(format!("a string not inlined, {i}").into_bytes()),
            PhysicalType::List => ValueData::List(nested(ty.child_type().unwrap(), i % 4)),
            PhysicalType::Array => ValueData::List(nested(ty.child_type().unwrap(), ty.array_size().unwrap() as usize)),
            PhysicalType::Struct => ValueData::Struct(
                ty.struct_children()
                    .iter()
                    .map(|(_, field)| value(field, i + 1))
                    .collect(),
            ),
            other => unreachable!("{other}"),
        };
        Value::new(ty.clone(), data).unwrap()
    }

    /// A flat, a constant, a constant NULL and a dictionary column.
    fn columns(ty: &LogicalType) -> [Vector; 4] {
        let mut flat = Vector::new(ty.clone(), ROWS);
        for row in 0..ROWS {
            flat.set_value(row, &value(ty, row)).unwrap();
        }
        let mut dictionary = flat.clone();
        dictionary.slice(
            &SelectionVector::from_vec((0..ROWS as u32).map(|i| i * 7 % ROWS as u32).collect()),
            ROWS,
        );
        [
            flat,
            Vector::constant(&value(ty, 3)),
            Vector::constant_null(ty.clone()),
            dictionary,
        ]
    }

    fn assert_as_by_row(args: Vec<Vector>, count: usize, ty: LogicalType) {
        let args = DataChunk::from_columns(args, count);
        let mut typed = Vector::new(ty.clone(), count.max(1));
        list_value(&args, &mut typed).unwrap();
        let mut by_row = Vector::new(ty.clone(), count.max(1));
        list_value_by_row(&args, &mut by_row).unwrap();
        for row in 0..count {
            assert_eq!(typed.get_value(row), by_row.get_value(row), "{ty} row {row} of {count}");
        }
    }

    #[test]
    fn lists_of_typed_vectors_are_those_of_values() {
        let pair = LogicalType::struct_type(vec![
            ("a".to_string(), LogicalType::INTEGER),
            ("b".to_string(), LogicalType::list(LogicalType::VARCHAR)),
        ]);
        for element in [
            LogicalType::BOOLEAN,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
            LogicalType::DOUBLE,
            LogicalType::DATE,
            LogicalType::TIMESTAMP,
            LogicalType::VARCHAR,
            LogicalType::BLOB,
            LogicalType::list(LogicalType::INTEGER),
            LogicalType::array(LogicalType::VARCHAR, 2),
            LogicalType::list(pair.clone()),
            LogicalType::map(LogicalType::INTEGER, LogicalType::VARCHAR),
            pair,
        ] {
            let kinds = columns(&element);
            for size in 1..=5 {
                for first in 0..kinds.len() {
                    let args: Vec<Vector> = (0..size).map(|at| kinds[(first + at) % 4].clone()).collect();
                    for count in [0, 1, ROWS] {
                        assert_as_by_row(args.clone(), count, LogicalType::list(element.clone()));
                        assert_as_by_row(args.clone(), count, LogicalType::array(element.clone(), size as u32));
                    }
                }
            }
        }
    }

    #[test]
    fn lists_without_elements_are_empty() {
        let ty = LogicalType::list(LogicalType::INTEGER);
        let mut result = Vector::new(ty.clone(), 3);
        list_value(&DataChunk::from_columns(Vec::new(), 3), &mut result).unwrap();
        for row in 0..3 {
            assert_eq!(
                result.get_value(row),
                Value::new(ty.clone(), ValueData::List(Vec::new())).unwrap()
            );
        }
    }

    /// The binder casts the arguments to the element type; others are an error, NULLs too, as [`Value::new`] has it.
    #[test]
    fn arguments_of_another_type_are_an_error() {
        let ty = LogicalType::list(LogicalType::BIGINT);
        for argument in [Value::null(LogicalType::INTEGER), Value::integer(1)] {
            let args = DataChunk::from_columns(vec![Vector::constant(&argument)], 2);
            let mut typed = Vector::new(ty.clone(), 2);
            let mut by_row = Vector::new(ty.clone(), 2);
            let error = list_value(&args, &mut typed).unwrap_err().to_string();
            assert_eq!(error, list_value_by_row(&args, &mut by_row).unwrap_err().to_string());
        }
    }

    /// [`list_extract`] by the values of each row.
    fn list_extract_by_row(args: &DataChunk, result: &mut Vector) -> Result<()> {
        let ty = result.logical_type().clone();
        row_wise(args, result, |row| {
            let (ValueData::List(items), Some(index)) = (row[0].data(), row[1].as_i128()) else {
                return Ok(Value::null(ty.clone()));
            };
            let position = match index {
                0 => None,
                i if i > 0 => Some(i - 1),
                i => Some(i + items.len() as i128),
            };
            let item = position
                .and_then(|p| usize::try_from(p).ok())
                .and_then(|p| items.get(p));
            Ok(item.cloned().unwrap_or_else(|| Value::null(ty.clone())))
        })
    }

    fn assert_extracts_as_by_row(lists: &Vector, indexes: &Vector, count: usize, what: &str) {
        let element = lists.logical_type().child_type().unwrap().clone();
        let args = DataChunk::from_columns(vec![lists.clone(), indexes.clone()], count);
        let mut typed = Vector::new(element.clone(), count.max(1));
        list_extract(&args, &mut typed).unwrap();
        let mut by_row = Vector::new(element.clone(), count.max(1));
        list_extract_by_row(&args, &mut by_row).unwrap();
        assert_eq!(typed.logical_type(), &element);
        for flat in [false, true] {
            if flat {
                typed.flatten(count);
            }
            for row in 0..count {
                let context = || format!("{what}, row {row} of {count}, flat: {flat}");
                assert_eq!(typed.get_value(row), by_row.get_value(row), "{}", context());
                assert_eq!(typed.is_valid(row), by_row.is_valid(row), "{}", context());
            }
        }
    }

    fn bigints(values: impl Iterator<Item = Option<i64>>) -> Vector {
        let values: Vec<_> = values.collect();
        let mut vector = Vector::new(LogicalType::BIGINT, values.len());
        for (row, value) in values.iter().enumerate() {
            let value = value.map_or(Value::null(LogicalType::BIGINT), Value::bigint);
            vector.set_value(row, &value).unwrap();
        }
        vector
    }

    /// Elements of all kinds, from lists and arrays with NULL rows, NULL elements and empty lists, by indexes in range
    /// and out of it, NULL, 0 and the ends of BIGINT; each argument flat, constant and a dictionary.
    #[test]
    fn extracted_elements_are_those_of_values() {
        let pair = LogicalType::struct_type(vec![
            ("a".to_string(), LogicalType::INTEGER),
            ("b".to_string(), LogicalType::list(LogicalType::VARCHAR)),
        ]);
        let some = [
            Some(1),
            Some(-1),
            Some(2),
            None,
            Some(-3),
            Some(0),
            Some(3),
            Some(4),
            Some(-4),
        ];
        let mut indexes: Vec<Vector> = [1, 2, 3, 4, -1, -3, -4, 0, i64::MAX, i64::MIN]
            .iter()
            .map(|&index| Vector::constant(&Value::bigint(index)))
            .collect();
        indexes.push(Vector::constant_null(LogicalType::BIGINT));
        indexes.push(bigints((0..ROWS).map(|row| some[row % some.len()])));
        // in range of every list that is not empty
        indexes.push(bigints((0..ROWS).map(|row| Some(if row % 2 == 0 { 1 } else { -1 }))));
        indexes.push(bigints((0..ROWS).map(|_| None)));
        indexes.push(Vector::sequence(LogicalType::BIGINT, -4, 1).unwrap());
        let mut dictionary = bigints(some.into_iter());
        dictionary.slice(
            &SelectionVector::from_vec((0..ROWS as u32).map(|row| row * 5 % some.len() as u32).collect()),
            ROWS,
        );
        indexes.push(dictionary);
        for element in [
            LogicalType::BOOLEAN,
            LogicalType::UTINYINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
            LogicalType::DOUBLE,
            LogicalType::DATE,
            LogicalType::VARCHAR,
            LogicalType::BLOB,
            LogicalType::list(LogicalType::VARCHAR),
            LogicalType::array(LogicalType::VARCHAR, 2),
            LogicalType::list(pair.clone()),
            LogicalType::array(pair.clone(), 2),
            LogicalType::map(LogicalType::INTEGER, LogicalType::VARCHAR),
            pair,
        ] {
            for ty in [
                LogicalType::list(element.clone()),
                LogicalType::array(element.clone(), 3),
                LogicalType::array(element.clone(), 1),
            ] {
                for (kind, lists) in columns(&ty).iter().enumerate() {
                    for (at, index) in indexes.iter().enumerate() {
                        for count in [0, 1, ROWS] {
                            assert_extracts_as_by_row(lists, index, count, &format!("{ty} {kind}, index {at}"));
                        }
                    }
                }
            }
        }
    }

    /// Without NULLs, and with elements that are themselves a dictionary or a constant; a few rows of many.
    #[test]
    fn elements_extracted_from_shared_vectors() {
        let pair = LogicalType::struct_type(vec![("a".to_string(), LogicalType::VARCHAR)]);
        for element in [LogicalType::INTEGER, LogicalType::VARCHAR, pair] {
            let elements = columns(&element);
            for (kind, elements) in elements.into_iter().enumerate() {
                let rows = ROWS / 3;
                let mut lists = Vector::new(LogicalType::list(element.clone()), rows);
                *lists.list_child_mut() = elements.clone();
                for (row, entry) in lists.data_mut::<ListEntry>().iter_mut().enumerate() {
                    // out of order, and some overlap
                    *entry = ListEntry::new((rows - 1 - row) as u64 * 2, 3);
                }
                let mut arrays = Vector::new(LogicalType::array(element.clone(), 3), rows);
                *arrays.array_child_mut() = elements;
                for lists in [lists, arrays] {
                    let mut last = lists.clone();
                    last.slice(&SelectionVector::from_vec(vec![rows as u32 - 1]), 1);
                    for index in [1, 3, -2] {
                        let index = Vector::constant(&Value::bigint(index));
                        let what = format!("{} {kind}", lists.logical_type());
                        assert_extracts_as_by_row(&lists, &index, rows, &what);
                        assert_extracts_as_by_row(&last, &index, 1, &what);
                    }
                }
            }
        }
    }

    /// A STRUCT stays in the vector of the elements, but not for a few rows of many; numbers are always taken out.
    #[test]
    fn few_rows_do_not_keep_many_elements() {
        let pair = LogicalType::struct_type(vec![("a".to_string(), LogicalType::INTEGER)]);
        let kind_of = |element: &LogicalType, rows: Vec<u32>| {
            let mut arrays = Vector::new(LogicalType::array(element.clone(), 3), 1000);
            let count = rows.len();
            arrays.slice(&SelectionVector::from_vec(rows), count);
            let args = DataChunk::from_columns(vec![arrays, Vector::constant(&Value::bigint(1))], count);
            let mut result = Vector::new(element.clone(), count);
            list_extract(&args, &mut result).unwrap();
            result.vector_type()
        };
        assert_eq!(kind_of(&pair, (0..1000).collect()), VectorType::Dictionary);
        assert_eq!(kind_of(&pair, vec![998, 999]), VectorType::Flat);
        assert_eq!(kind_of(&LogicalType::INTEGER, (0..1000).collect()), VectorType::Flat);
    }
}
