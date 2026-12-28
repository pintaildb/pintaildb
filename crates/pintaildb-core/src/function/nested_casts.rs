// Ported from cpp-baseline/src/function/cast/{list_casts,array_casts,struct_cast,tuple_cast,map_cast,
// union_casts,string_cast}.cpp @ rust-port-baseline
//
//! Casts of the nested types. Unlike the C++ baseline's they work value by value, recursing into the
//! children: a row of a TRY_CAST loses only what failed, as in the C++ baseline. An ARRAY read as a LIST of the same
//! elements shares them instead ([`array_as_list`]), and most casts of a LIST or an ARRAY to another and of a STRUCT to
//! another cast the elements or a field of all rows as one vector ([`cast_elements`], [`cast_fields`]).

use super::cast::{CastMode, cast_vector, conversion_error};
use super::cast_rules::implicit_cast;
use super::string_nested::{split_list, split_map, split_struct};
use super::variant::{from_variant, to_variant};
use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{SelectionVector, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};

fn unimplemented(source: &LogicalType, target: &LogicalType) -> Error {
    conversion_error(format!("Unimplemented type for cast ({source} -> {target})"))
}

fn is_unnamed(ty: &LogicalType) -> bool {
    ty.id() == LogicalTypeId::Tuple || ty.struct_children().iter().all(|(n, _)| n.is_empty())
}

/// `StructBoundCastData::GetFieldMapping`: for each target field, the source field it takes.
pub(crate) fn field_mapping(source: &LogicalType, target: &LogicalType) -> Result<Vec<Option<usize>>> {
    let (from, to) = (source.struct_children(), target.struct_children());
    if is_unnamed(source) || is_unnamed(target) {
        if from.len() != to.len() {
            return Err(Error::new(
                ErrorKind::MismatchType,
                format!("Type {source} does not match with {target}. Cannot cast STRUCTs of different size"),
            ));
        }
        return Ok((0..to.len()).map(Some).collect());
    }
    let mut mapping: Vec<Option<usize>> = vec![None; to.len()];
    for (i, (name, _)) in to.iter().enumerate() {
        if to[..i].iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            return Err(Error::not_implemented(format!(
                "Error while casting - duplicate name {name} in struct"
            )));
        }
    }
    for (i, (name, _)) in from.iter().enumerate() {
        if let Some(index) = to.iter().position(|(n, _)| n.eq_ignore_ascii_case(name))
            && mapping[index].is_none()
        {
            mapping[index] = Some(i);
        }
    }
    if mapping.iter().all(Option::is_none) {
        return Err(Error::new(
            ErrorKind::Binder,
            format!(
                "STRUCT to STRUCT cast must have at least one matching member, inputs are ({source}) and ({target})"
            ),
        ));
    }
    Ok(mapping)
}

/// One value through the vector casts.
fn cast_scalar(value: &Value, target: &LogicalType, mode: CastMode) -> Result<Value> {
    let source = Vector::constant(value);
    let mut result = Vector::new(target.clone(), 1);
    cast_vector(&source, &mut result, 1, mode)?;
    Ok(result.get_value(0))
}

fn varchar_part(part: Option<Vec<u8>>) -> Value {
    match part {
        Some(bytes) => Value::new(LogicalType::VARCHAR, ValueData::Bytes(bytes)).expect("a VARCHAR value"),
        None => Value::null(LogicalType::VARCHAR),
    }
}

fn string_cast_error(input: &[u8], target: &LogicalType) -> Error {
    conversion_error(format!(
        "Type VARCHAR with value '{}' can't be cast to the destination type {target}",
        String::from_utf8_lossy(input)
    ))
}

/// `StringToNestedTypeCast`.
fn string_to_nested(input: &[u8], target: &LogicalType, mode: CastMode) -> Result<Value> {
    let error = || string_cast_error(input, target);
    match target.id() {
        LogicalTypeId::List | LogicalTypeId::Array => {
            let child = target.child_type().expect("a child type");
            let parts = split_list(input).ok_or_else(error)?;
            // a child type with an alias (JSON) casts as the type it is of: the items are of the alias
            let items = parts
                .into_iter()
                .map(|p| {
                    let item = cast_value(&varchar_part(p), child, mode)?;
                    if item.logical_type() != child && item.logical_type().id() == child.id() {
                        item.reinterpret(child)
                    } else {
                        Ok(item)
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            if let Some(size) = target.array_size().filter(|_| target.id() == LogicalTypeId::Array)
                && items.len() != size as usize
            {
                return Err(conversion_error(format!(
                    "Type VARCHAR with value '{}' can't be cast to the destination type {target}, the size of the \
                     array must match the destination type",
                    String::from_utf8_lossy(input)
                )));
            }
            Value::new(target.clone(), ValueData::List(items))
        }
        LogicalTypeId::Map => {
            let entry = target.child_type().expect("an entry type");
            let fields = entry.struct_children();
            let entries = split_map(input).ok_or_else(error)?;
            let mut items = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                // keys of type NULL are NULL: "Map keys can not be NULL."
                let null_keys = fields[0].1.id() == LogicalTypeId::SqlNull;
                let key = if null_keys {
                    Value::sql_null()
                } else {
                    cast_value(&varchar_part(Some(key)), &fields[0].1, mode)?
                };
                if key.is_null() {
                    if null_keys && mode == CastMode::Strict {
                        return Err(Error::new(ErrorKind::InvalidInput, "Map keys can not be NULL."));
                    }
                    return Err(error());
                }
                let value = cast_value(&varchar_part(value), &fields[1].1, mode)?;
                items.push(Value::new(entry.clone(), ValueData::Struct(vec![key, value]))?);
            }
            check_unique_keys(&items)?;
            Value::new(target.clone(), ValueData::List(items))
        }
        _ => {
            let names: Vec<String> = target.struct_children().iter().map(|(n, _)| n.clone()).collect();
            let parts = split_struct(input, &names).ok_or_else(error)?;
            let fields = parts
                .into_iter()
                .zip(target.struct_children())
                .map(|(p, (_, ty))| cast_value(&varchar_part(p), ty, mode))
                .collect::<Result<Vec<_>>>()?;
            Value::new(target.clone(), ValueData::Struct(fields))
        }
    }
}

fn check_unique_keys(items: &[Value]) -> Result<()> {
    for (i, item) in items.iter().enumerate() {
        if items[..i].iter().any(|other| map_key(other) == map_key(item)) {
            return Err(Error::new(ErrorKind::InvalidInput, "Map keys must be unique."));
        }
    }
    Ok(())
}

fn map_key(entry: &Value) -> &Value {
    match entry.data() {
        ValueData::Struct(fields) => &fields[0],
        _ => unreachable!("a map entry is a STRUCT"),
    }
}

/// The items of a LIST or ARRAY as `target`'s children.
fn cast_items(items: &[Value], target: &LogicalType, mode: CastMode) -> Result<Vec<Value>> {
    let child = target.child_type().expect("a child type");
    items.iter().map(|v| cast_value(v, child, mode)).collect()
}

/// `StructToMapCast`: the names of a STRUCT as keys.
fn struct_to_map(value: &Value, fields: &[Value], target: &LogicalType, mode: CastMode) -> Result<Value> {
    let entry = target.child_type().expect("an entry type");
    let entry_fields = entry.struct_children();
    let mut items = Vec::with_capacity(fields.len());
    for ((name, _), field) in value.logical_type().struct_children().iter().zip(fields) {
        let key = cast_value(&Value::varchar(name.clone()), &entry_fields[0].1, mode)?;
        let member = cast_value(field, &entry_fields[1].1, mode)?;
        items.push(Value::new(entry.clone(), ValueData::Struct(vec![key, member]))?);
    }
    Value::new(target.clone(), ValueData::List(items))
}

/// The value of a UNION as `member` of `target`.
fn union_value(target: &LogicalType, member: usize, value: Value) -> Result<Value> {
    let mut fields: Vec<Value> = target.struct_children()[1..]
        .iter()
        .map(|(_, ty)| Value::null(ty.clone()))
        .collect();
    fields[member] = value;
    fields.insert(0, Value::utinyint(member as u8));
    Value::new(target.clone(), ValueData::Struct(fields))
}

/// `BindToUnionMemberCast`: the member of `target` a value of type `source` casts to.
fn union_member(source: &LogicalType, target: &LogicalType) -> Result<usize> {
    let members = &target.struct_children()[1..];
    let mut best = i64::MAX;
    let mut candidates: Vec<usize> = Vec::new();
    for (i, (_, member)) in members.iter().enumerate() {
        let cost = implicit_cast(source, member);
        if cost >= 0 && cost <= best {
            if cost != best {
                candidates.clear();
                best = cost;
            }
            candidates.push(i);
        }
    }
    match candidates.as_slice() {
        [member] => Ok(*member),
        [] => {
            let types: Vec<String> = members.iter().map(|(_, t)| t.to_string()).collect();
            Err(conversion_error(format!(
                "Type {source} can't be cast as {target}. {source} can't be implicitly cast to any of the union \
                 member types: {}",
                types.join(", ")
            )))
        }
        candidates => {
            let list: Vec<String> = candidates
                .iter()
                .map(|&i| format!("'{} ({})'", members[i].0, members[i].1))
                .collect();
            Err(conversion_error(format!(
                "Type {source} can't be cast as {target}. The cast is ambiguous, multiple possible members in \
                 target: {}. Disambiguate the target type by using the 'union_value(<tag> := <arg>)' function to \
                 promote the source value to a single member union before casting.",
                list.join(", ")
            )))
        }
    }
}

/// `StructToUnionCast::AllowImplicitCastFromStruct`: a STRUCT laid out like the UNION.
fn struct_matches_union(source: &LogicalType, target: &LogicalType) -> bool {
    let (from, to) = (source.struct_children(), target.struct_children());
    source.id() == LogicalTypeId::Struct
        && from.len() == to.len()
        && from[0].1 == to[0].1
        && from[1..]
            .iter()
            .zip(&to[1..])
            .all(|((from_name, from_type), (to_name, to_type))| {
                from_name.eq_ignore_ascii_case(to_name) && (from_type == to_type || *from_type == LogicalType::VARCHAR)
            })
}

/// `StructToUnionCast` + `UnionVector::CheckUnionValidity`.
fn struct_to_union(fields: &[Value], target: &LogicalType, mode: CastMode) -> Result<Value> {
    let error = |message: &str| conversion_error(message.to_string());
    let casted = fields
        .iter()
        .zip(target.struct_children())
        .map(|(field, (_, ty))| {
            let value = cast_value(field, ty, mode)?;
            // a VARCHAR is a JSON as it is: the value takes the member's type
            if value.logical_type() != ty {
                return Value::new(ty.clone(), value.data().clone());
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    let Some(tag) = casted[0].as_i128() else {
        return Err(error("One or more rows in the produced UNION have a NULL tag"));
    };
    let tag = tag as usize;
    let members = &casted[1..];
    if tag >= members.len() {
        return Err(error("One or more of the tags do not point to a valid union member"));
    }
    let valid: Vec<usize> = (0..members.len()).filter(|&i| !members[i].is_null()).collect();
    match valid.as_slice() {
        [] => {}
        [member] if *member == tag => {}
        [_] => {
            return Err(error(
                "One or more rows in the produced UNION have tags that don't point to the valid member",
            ));
        }
        _ => {
            return Err(error(
                "One or more rows in the produced UNION have validity set for more than 1 member",
            ));
        }
    }
    Value::new(target.clone(), ValueData::Struct(casted))
}

/// UNION to UNION, if every source member is a member of the target.
fn union_to_union(value: &Value, fields: &[Value], target: &LogicalType, mode: CastMode) -> Option<Result<Value>> {
    let source = value.logical_type();
    let (from, to) = (&source.struct_children()[1..], &target.struct_children()[1..]);
    let mut tags = Vec::with_capacity(from.len());
    for (name, ty) in from {
        let Some(index) = to.iter().position(|(n, _)| n.eq_ignore_ascii_case(name)) else {
            // the source may still cast to a member of the target as a whole
            if union_member(source, target).is_ok() {
                return None;
            }
            return Some(Err(conversion_error(format!(
                "Type {source} can't be cast as {target}. The member {name} is not present in target union"
            ))));
        };
        if !super::cast::has_cast(ty, &to[index].1) {
            return None;
        }
        tags.push(index);
    }
    let Some(tag) = fields[0].as_i128() else {
        return Some(Ok(Value::null(target.clone())));
    };
    let tag = match usize::try_from(tag) {
        Ok(tag) if tag < tags.len() => tag,
        _ => return Some(Err(pintaildb_common::value::union_tag_error(tag, tags.len()))),
    };
    // the member is cast strictly: a TRY_CAST that fails on it loses the whole UNION
    let member = cast_inner(&fields[tag + 1], &to[tags[tag]].1, CastMode::Strict);
    Some(match member {
        // a TRY_CAST that fails on the member loses the whole UNION
        Err(_) if mode == CastMode::Try => Ok(Value::null(target.clone())),
        member => member.and_then(|v| union_value(target, tags[tag], v)),
    })
}

/// Casts one value, which may be nested on either side. A TRY_CAST loses only what failed.
pub(super) fn cast_value(value: &Value, target: &LogicalType, mode: CastMode) -> Result<Value> {
    match cast_inner(value, target, mode) {
        Err(_) if mode == CastMode::Try => Ok(Value::null(target.clone())),
        result => result,
    }
}

fn cast_inner(value: &Value, target: &LogicalType, mode: CastMode) -> Result<Value> {
    use LogicalTypeId as L;
    // there is no TYPE to VARIANT cast: only a NULL casts
    if target.id() == L::Variant && super::cast::contains_type(value.logical_type()) {
        if value.is_null() {
            return Ok(Value::null(target.clone()));
        }
        return Err(super::cast::conversion_error(format!(
            "Unimplemented type for cast ({} -> VARIANT)",
            value.logical_type()
        )));
    }
    if value.is_null() {
        // `ToUnionMemberCast` keeps the tag of a NULL of a member's type: the member is NULL
        let source = value.logical_type();
        if target.id() == L::Union
            && !matches!(source.id(), L::SqlNull | L::Union)
            && let Ok(member) = union_member(source, target)
        {
            let member_type = target.struct_children()[member + 1].1.clone();
            return union_value(target, member, Value::null(member_type));
        }
        return Ok(Value::null(target.clone()));
    }
    let source = value.logical_type();
    if source == target {
        return Ok(value.clone());
    }
    if target.id() == L::Variant {
        return to_variant(value);
    }
    if source.id() == L::Variant {
        return from_variant(value, target);
    }
    if target.id() == L::Union {
        if let (L::Union, ValueData::Struct(fields)) = (source.id(), value.data())
            && let Some(result) = union_to_union(value, fields, target, mode)
        {
            return result;
        }
        if let ValueData::Struct(fields) = value.data()
            && struct_matches_union(source, target)
        {
            return struct_to_union(fields, target, mode);
        }
        let member = union_member(source, target)?;
        let cast = cast_value(value, &target.struct_children()[member + 1].1, mode)?;
        return union_value(target, member, cast);
    }
    if super::aggregates::is_sum_state_cast(source, target) {
        return cast_scalar(value, target, mode);
    }
    // JSON is a VARCHAR with an alias: values become JSON through its cast, which checks them
    if super::json::is_json_type(target) {
        return cast_scalar(value, target, mode);
    }
    // an extension's type (INET) is cast from VARCHAR by the extension, not as the type it is of
    if super::cast::extension_text_cast(source, target).is_some() {
        return cast_scalar(value, target, mode);
    }
    if target.id() == L::Varchar {
        return Ok(Value::varchar(value.try_to_string()?));
    }
    match (source.id(), value.data(), target.id()) {
        (L::Varchar, ValueData::Bytes(bytes), L::List | L::Array | L::Map | L::Struct | L::Tuple) => {
            string_to_nested(bytes, target, mode)
        }
        (L::List | L::Array, ValueData::List(items), L::List) => {
            Value::new(target.clone(), ValueData::List(cast_items(items, target, mode)?))
        }
        (L::List | L::Array, ValueData::List(items), L::Array) => {
            let size = target.array_size().unwrap_or(0) as usize;
            if items.len() != size {
                let message = if source.id() == L::List {
                    format!(
                        "Cannot cast list with length {} to array with length {size}",
                        items.len()
                    )
                } else {
                    format!("Cannot cast array of size {} to array of size {size}", items.len())
                };
                return Err(conversion_error(message));
            }
            Value::new(target.clone(), ValueData::List(cast_items(items, target, mode)?))
        }
        (L::Map, ValueData::List(items), L::Map) => {
            let items = cast_items(items, target, mode)?;
            if items.iter().any(|item| item.is_null() || map_key(item).is_null()) {
                return Err(Error::new(ErrorKind::InvalidInput, "Map keys can not be NULL."));
            }
            check_unique_keys(&items)?;
            Value::new(target.clone(), ValueData::List(items))
        }
        (L::Struct | L::Tuple, ValueData::Struct(fields), L::Struct | L::Tuple) => {
            let mapping = field_mapping(source, target)?;
            let casted = mapping
                .into_iter()
                .zip(target.struct_children())
                .map(|(from, (_, ty))| match from {
                    Some(from) => cast_value(&fields[from], ty, mode),
                    None => Ok(Value::null(ty.clone())),
                })
                .collect::<Result<Vec<_>>>()?;
            Value::new(target.clone(), ValueData::Struct(casted))
        }
        (L::Struct, ValueData::Struct(fields), L::Map) => struct_to_map(value, fields, target, mode),
        (L::Tuple, _, L::Map) => Err(conversion_error("Cannot cast unnamed STRUCTs to MAP".to_string())),
        (L::Enum, _, _) if target.is_nested() => cast_inner(&Value::varchar(value.try_to_string()?), target, mode),
        _ if source.is_nested() || target.is_nested() => Err(unimplemented(source, target)),
        _ => cast_scalar(value, target, mode),
    }
}

/// Whether every type inside of `ty` is `ported`.
fn all_leaves(ty: &LogicalType, ported: &dyn Fn(&LogicalType) -> bool) -> bool {
    match ty.id() {
        LogicalTypeId::List | LogicalTypeId::Array | LogicalTypeId::Map => {
            ty.child_type().is_some_and(|child| all_leaves(child, ported))
        }
        LogicalTypeId::Struct | LogicalTypeId::Tuple | LogicalTypeId::Union => {
            ty.has_params() && ty.struct_children().iter().all(|(_, child)| all_leaves(child, ported))
        }
        LogicalTypeId::SqlNull => true,
        _ => ported(ty),
    }
}

/// Whether [`nested_cast`] handles a cast of ported leaf types with a nested side.
pub(super) fn has_nested_cast(
    source: &LogicalType,
    target: &LogicalType,
    ported: &dyn Fn(&LogicalType) -> bool,
) -> bool {
    (source.is_nested() || target.is_nested()) && all_leaves(source, ported) && all_leaves(target, ported)
}

/// `ArrayToArrayCast`: arrays of different sizes don't cast, whatever the values, also where a cast of nested types
/// casts them (the member of a UNION no row uses too); the sizes of the first such pair.
fn array_size_mismatch(source: &LogicalType, target: &LogicalType) -> Option<(u32, u32)> {
    use LogicalTypeId as L;
    match (source.id(), target.id()) {
        (L::Array, L::Array) => match (source.array_size(), target.array_size()) {
            (Some(from), Some(to)) if from != to => Some((from, to)),
            _ => array_size_mismatch(source.child_type()?, target.child_type()?),
        },
        (L::List | L::Array, L::List | L::Array) => array_size_mismatch(source.child_type()?, target.child_type()?),
        (L::Struct | L::Union, L::Struct | L::Union) if source.id() == target.id() => {
            source.struct_children().iter().find_map(|(name, from)| {
                let (_, to) = target
                    .struct_children()
                    .iter()
                    .find(|(other, _)| !name.is_empty() && other.eq_ignore_ascii_case(name))?;
                array_size_mismatch(from, to)
            })
        }
        _ => None,
    }
}

pub(super) fn nested_cast(source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let target = result.logical_type().clone();
    if count > 0
        && let Some((from, to)) = array_size_mismatch(source.logical_type(), &target)
    {
        if mode == CastMode::Strict {
            return Err(conversion_error(format!(
                "Cannot cast array of size {from} to array of size {to}"
            )));
        }
        // every row fails
        *result = Vector::constant_null(target);
        return Ok(());
    }
    if source.logical_type().id() == LogicalTypeId::Array
        && target.id() == LogicalTypeId::List
        && source.logical_type().child_type() == target.child_type()
    {
        array_as_list(source, result, count);
        return Ok(());
    }
    // where an element fails, the cast of each value says which error it is, or that it is none
    if casts_elements(source.logical_type(), &target) && cast_elements(source, result, count, mode).is_ok() {
        return Ok(());
    }
    if casts_fields(source.logical_type(), &target) && cast_fields(source, result, count, mode).is_ok() {
        return Ok(());
    }
    cast_by_value(source, result, count, mode)
}

/// Whether [`cast_vector`] gives what [`cast_inner`] does for each of the values: of types that are not nested, which
/// [`cast_inner`] casts one by one with [`cast_vector`] or as their text, and of lists and STRUCTs of what casts so.
fn casts_as_vector(from: &LogicalType, to: &LogicalType) -> bool {
    use LogicalTypeId as L;
    let single = |ty: &LogicalType| !ty.is_nested() && !matches!(ty.id(), L::Variant | L::Type);
    from == to
        || from.id() == L::SqlNull
        || (single(from) && single(to))
        || casts_elements(from, to)
        || casts_fields(from, to)
}

/// Whether [`cast_elements`] gives what the cast of each value does: for a LIST or an ARRAY cast to another.
fn casts_elements(source: &LogicalType, target: &LogicalType) -> bool {
    use LogicalTypeId as L;
    if !matches!(source.id(), L::List | L::Array) || !matches!(target.id(), L::List | L::Array) {
        return false;
    }
    let (Some(from), Some(to)) = (source.child_type(), target.child_type()) else {
        return false;
    };
    casts_as_vector(from, to)
}

/// Whether [`cast_fields`] gives what the cast of each value does: for a STRUCT cast to another.
fn casts_fields(source: &LogicalType, target: &LogicalType) -> bool {
    use LogicalTypeId as L;
    if !matches!(source.id(), L::Struct | L::Tuple) || !matches!(target.id(), L::Struct | L::Tuple) {
        return false;
    }
    let (from, to) = (source.struct_children(), target.struct_children());
    field_mapping(source, target).is_ok_and(|mapping| {
        let mut fields = mapping.into_iter().zip(to);
        fields.all(|(index, (_, to))| index.is_none_or(|index| casts_as_vector(&from[index].1, to)))
    })
}

/// `StructBoundCastData::StructToStructCast`: each field is cast as one vector; one that the source does not have is
/// NULL. Only the rows that a dictionary has are cast, as others may fail.
fn cast_fields(source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let constant = source.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    result.prepare_flat(rows.max(1));
    if rows == 0 {
        return Ok(());
    }
    let mut flat;
    let (sel, structs) = match source.dictionary() {
        Some((sel, structs)) if structs.vector_type() == VectorType::Flat => (Some(sel), structs),
        None => (None, source),
        Some(_) => {
            flat = source.clone();
            flat.flatten(rows);
            (None, &flat)
        }
    };
    let mapping = field_mapping(source.logical_type(), result.logical_type())?;
    for (field, from) in result.struct_children_mut().iter_mut().zip(mapping) {
        let mut cast = Vector::constant_null(field.logical_type().clone());
        if let Some(from) = from {
            let from = &structs.struct_children()[from];
            match sel {
                Some(sel) => {
                    let mut taken = from.clone();
                    taken.slice(sel, rows);
                    cast_vector(&taken, &mut cast, rows, mode)?;
                }
                None => cast_vector(from, &mut cast, rows, mode)?,
            }
        }
        cast.flatten(rows);
        *field = cast;
    }
    let validity = structs.validity();
    if !validity.all_valid() {
        // the fields of a NULL are NULL too
        for row in 0..rows {
            if !validity.is_valid(sel.map_or(row, |sel| sel.get(row))) {
                result.set_null(row, true);
            }
        }
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// `ListCast::ListToListCast` and `ListToArrayCast`, `ArrayCast` of an ARRAY to another type of elements: the elements
/// the rows have are cast as one vector. Those that no row has (a filter left its row out, or a slice of the list the
/// element) are not cast, as they may fail.
fn cast_elements(source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let target = result.logical_type().child_type().expect("a child type").clone();
    // how many elements a row has to have, if the result is an ARRAY
    let size = (result.logical_type().id() == LogicalTypeId::Array)
        .then(|| u64::from(result.logical_type().array_size().expect("ARRAY has a size")));
    if source.logical_type().id() == LogicalTypeId::Array {
        let elements = source.logical_type().child_type().expect("ARRAY has a child").clone();
        let mut lists = Vector::new(LogicalType::list(elements), 1);
        array_as_list(source, &mut lists, count);
        return cast_elements(&lists, result, count, mode);
    }
    let constant = source.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let mut flat;
    let (sel, lists) = match source.dictionary() {
        Some((sel, lists)) if lists.vector_type() == VectorType::Flat => (sel, lists),
        None => (&SelectionVector::Identity, source),
        Some(_) => {
            flat = source.clone();
            flat.flatten(rows);
            (&SelectionVector::Identity, &flat)
        }
    };
    let (validity, from) = (lists.validity(), lists.data::<ListEntry>());

    // where the elements of each row go: one after another, and those of a dictionary's repeated row only once
    let used = (0..rows).map(|row| sel.get(row) + 1).max().unwrap_or(0);
    let mut placed = vec![
        None;
        if source.dictionary().is_some() && used <= rows {
            used
        } else {
            0
        }
    ];
    let mut entries = Vec::with_capacity(rows);
    let mut taken: Vec<ListEntry> = Vec::with_capacity(rows);
    let mut total = 0;
    let mut side_by_side = true;
    let mut wrong_size = false;
    for row in 0..rows {
        let at = sel.get(row);
        if !validity.is_valid(at) || from[at].length == 0 {
            wrong_size |= size.is_some() && validity.is_valid(at);
            entries.push(ListEntry::default());
            continue;
        }
        if size.is_some_and(|size| from[at].length != size) {
            wrong_size = true;
            entries.push(ListEntry::default());
            continue;
        }
        if let Some(Some(entry)) = placed.get(at) {
            entries.push(*entry);
            continue;
        }
        let entry = ListEntry::new(total, from[at].length);
        side_by_side &= taken
            .first()
            .is_none_or(|first| from[at].offset == first.offset + total);
        taken.push(from[at]);
        total += entry.length;
        entries.push(entry);
        if let Some(place) = placed.get_mut(at) {
            *place = Some(entry);
        }
    }
    let total = total as usize;
    if wrong_size && mode == CastMode::Strict {
        // (the cast of each value says which row it is)
        return Err(conversion_error(
            "Cannot cast a list to an array of another length".to_string(),
        ));
    }

    let mut cast = Vector::new(target, total);
    if total > 0 {
        let first = taken[0].offset as usize;
        let mut part;
        let elements = if side_by_side && first == 0 {
            lists.list_child()
        } else if side_by_side {
            part = lists.list_child().range(first, total);
            &part
        } else {
            let mut indices = Vec::with_capacity(total);
            for entry in &taken {
                indices.extend(entry.offset as u32..(entry.offset + entry.length) as u32);
            }
            part = lists.list_child().clone();
            part.slice(&SelectionVector::from_vec(indices), total);
            &part
        };
        cast_vector(elements, &mut cast, total, mode)?;
        cast.flatten(total);
    }

    result.prepare_flat(rows.max(1));
    if let Some(size) = size {
        place_in_arrays(cast, &entries, size as usize, result);
        if constant {
            result.set_constant();
        }
        return Ok(());
    }
    *result.list_child_mut() = cast;
    result.set_list_size(total);
    result.data_mut::<ListEntry>()[..rows].copy_from_slice(&entries);
    if !validity.all_valid() {
        result
            .validity_mut()
            .set_range(0, rows, |row| validity.is_valid(sel.get(row)));
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// Makes the elements that `entries` names, `size` for each row, the ARRAYs of `result`; a row without any is NULL.
fn place_in_arrays(mut elements: Vector, entries: &[ListEntry], size: usize, result: &mut Vector) {
    let in_place = |(row, entry): (usize, &ListEntry)| entry.length != 0 && entry.offset == (row * size) as u64;
    if entries.iter().enumerate().all(in_place) {
        if !entries.is_empty() {
            *result.array_child_mut() = elements;
        }
        return;
    }
    if entries.iter().any(|entry| entry.length != 0) {
        // (a NULL row takes the first elements, and is made NULL below, with its elements)
        let mut rows = Vec::with_capacity(entries.len() * size);
        for entry in entries {
            rows.extend(entry.offset as u32..entry.offset as u32 + size as u32);
        }
        elements.slice(&SelectionVector::from_vec(rows), entries.len() * size);
        elements.flatten(entries.len() * size);
        *result.array_child_mut() = elements;
    }
    for (row, entry) in entries.iter().enumerate() {
        if entry.length == 0 {
            result.set_null(row, true);
        }
    }
}

/// `ArrayToListCast` of an ARRAY to a LIST of the same elements: the LIST takes the ARRAY's elements as they lie, and
/// row `i` is the `size` of them from `i * size` on. An entry of a NULL row is empty.
fn array_as_list(source: &Vector, result: &mut Vector, count: usize) {
    let size = source.logical_type().array_size().expect("ARRAY has a size") as usize;
    let constant = source.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    // the rows of a dictionary that has no more of them than the result; of a larger one, only the rows in use are
    // taken, so that what reads the LIST's elements does not go through the others
    let shared = source.dictionary().and_then(|(sel, arrays)| {
        let used = (0..rows).map(|row| sel.get(row) + 1).max().unwrap_or(0);
        (arrays.vector_type() == VectorType::Flat && used <= rows).then_some((sel, arrays, used))
    });
    let mut flat;
    let (sel, arrays, used) = match shared {
        Some(shared) => shared,
        None => {
            flat = source.clone();
            if !constant {
                flat.flatten(rows);
            }
            (&SelectionVector::Identity, &flat, rows)
        }
    };
    let mut elements = arrays.array_child().clone();
    elements.flatten(used * size);
    result.prepare_flat(rows.max(1));
    *result.list_child_mut() = elements;
    result.set_list_size(used * size);
    let validity = arrays.validity();
    let all_valid = validity.all_valid();
    for (row, entry) in result.data_mut::<ListEntry>()[..rows].iter_mut().enumerate() {
        let at = sel.get(row);
        *entry = if all_valid || validity.is_valid(at) {
            ListEntry::new((at * size) as u64, size as u64)
        } else {
            ListEntry::default()
        };
    }
    if !all_valid {
        result
            .validity_mut()
            .set_range(0, rows, |row| validity.is_valid(sel.get(row)));
    }
    if constant {
        result.set_constant();
    }
}

/// Casts row by row, through [`cast_value`].
fn cast_by_value(source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let target = result.logical_type().clone();
    let constant = source.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    result.prepare_flat(rows.max(1));
    for i in 0..rows {
        result.set_value(i, &cast_value(&source.get_value(i), &target, mode)?)?;
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::types::Interval;

    const ROWS: usize = 40;

    /// Element `i` of `ty`, every fifth NULL.
    fn element(ty: &LogicalType, i: usize) -> Value {
        use LogicalTypeId as L;
        if i % 5 == 3 {
            return Value::null(ty.clone());
        }
        match ty.id() {
            L::Interval => Value::new(ty.clone(), ValueData::Interval(Interval::new(i as i32, 1, 2))).unwrap(),
            // texts that are inlined and texts that are not
            L::Varchar | L::Blob => cast_value(
                &Value::varchar(format!("text {}", "x".repeat(i % 20))),
                ty,
                CastMode::Strict,
            )
            .unwrap(),
            L::List | L::Array => {
                let length = ty.array_size().map_or(i % 4, |size| size as usize);
                let child = ty.child_type().unwrap();
                let items = (0..length).map(|k| element(child, i + k)).collect();
                Value::new(ty.clone(), ValueData::List(items)).unwrap()
            }
            L::Struct => {
                let fields = ty.struct_children().iter().enumerate();
                let fields = fields.map(|(k, (_, field))| element(field, i + k)).collect();
                Value::new(ty.clone(), ValueData::Struct(fields)).unwrap()
            }
            L::Boolean => Value::boolean(i.is_multiple_of(2)),
            _ => cast_value(&Value::integer(i as i32 % 100), ty, CastMode::Strict).unwrap(),
        }
    }

    fn assert_same_cast(source: &Vector, count: usize, what: &str) {
        let list = LogicalType::list(source.logical_type().child_type().unwrap().clone());
        for mode in [CastMode::Strict, CastMode::Try] {
            let mut typed = Vector::new(list.clone(), 1);
            nested_cast(source, &mut typed, count, mode).unwrap();
            let mut by_value = Vector::new(list.clone(), 1);
            cast_by_value(source, &mut by_value, count, mode).unwrap();
            assert_eq!(typed.vector_type(), by_value.vector_type(), "{what}");
            for row in 0..count {
                assert_eq!(typed.get_value(row), by_value.get_value(row), "{what}, row {row}");
            }
            // and as what reads the entries and the elements by themselves sees it
            typed.flatten(count);
            let elements = typed.list_size();
            assert!(elements <= typed.list_child().capacity(), "{what}");
            for entry in &typed.data::<ListEntry>()[..count] {
                assert!((entry.offset + entry.length) as usize <= elements, "{what}");
            }
        }
    }

    /// An ARRAY read as a LIST of its elements is what the cast of each value gives: over types of elements, sizes,
    /// NULL rows and NULL elements, in flat, constant and dictionary vectors.
    #[test]
    fn arrays_as_lists_like_each_value() {
        let types = [
            LogicalType::BOOLEAN,
            LogicalType::TINYINT,
            LogicalType::SMALLINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
            LogicalType::FLOAT,
            LogicalType::DOUBLE,
            LogicalType::decimal(9, 2),
            LogicalType::VARCHAR,
            LogicalType::BLOB,
            LogicalType::INTERVAL,
            LogicalType::list(LogicalType::VARCHAR),
            LogicalType::array(LogicalType::INTEGER, 2),
            LogicalType::struct_type(vec![
                ("a".to_string(), LogicalType::BIGINT),
                ("b".to_string(), LogicalType::list(LogicalType::VARCHAR)),
            ]),
        ];
        for ty in types {
            for size in [1, 3] {
                for nulls in [false, true] {
                    let what = format!("{ty}[{size}], NULL rows: {nulls}");
                    let array = LogicalType::array(ty.clone(), size as u32);
                    let mut flat = Vector::new(array.clone(), ROWS);
                    for row in 0..ROWS {
                        let items = (0..size).map(|k| element(&ty, row * size + k)).collect();
                        let value = Value::new(array.clone(), ValueData::List(items)).unwrap();
                        flat.set_value(row, &value).unwrap();
                        if nulls && row % 4 == 1 {
                            // the elements of the row stay what they were
                            flat.validity_mut().set_invalid(row);
                        }
                    }
                    for count in [0, 1, ROWS] {
                        assert_same_cast(&flat, count, &format!("{what}, flat"));
                    }
                    // more rows than the dictionary has, fewer, and none
                    for (count, step) in [(2 * ROWS, 7), (9, 7), (ROWS, 1), (0, 1)] {
                        let rows = (0..count).map(|row| (row * step % ROWS) as u32).collect();
                        let mut dictionary = flat.clone();
                        dictionary.slice(&SelectionVector::from_vec(rows), count);
                        assert_same_cast(&dictionary, count, &format!("{what}, dictionary of {count}"));
                    }
                    for row in [0, 1] {
                        let constant = Vector::constant(&flat.get_value(row));
                        assert_same_cast(&constant, ROWS, &format!("{what}, constant"));
                        let mut dictionary = Vector::new(array.clone(), 1);
                        dictionary.set_value(0, &flat.get_value(row)).unwrap();
                        dictionary.slice(&SelectionVector::from_vec(vec![0; ROWS]), ROWS);
                        assert_same_cast(&dictionary, ROWS, &format!("{what}, one row repeated"));
                    }
                }
            }
        }
    }

    /// The LIST shares the elements of a flat ARRAY and of a dictionary with few rows; of one with many rows it has
    /// only the elements in use.
    #[test]
    fn arrays_as_lists_share_elements() {
        let array = LogicalType::array(LogicalType::INTEGER, 3);
        let mut flat = Vector::new(array, ROWS);
        flat.array_child_mut().data_mut::<i32>().fill(7);
        let cast = |source: &Vector, count| {
            let mut result = Vector::new(LogicalType::list(LogicalType::INTEGER), 1);
            nested_cast(source, &mut result, count, CastMode::Strict).unwrap();
            result
        };
        let list = cast(&flat, ROWS);
        assert!(list.list_child().same_values(flat.array_child()));
        let mut few = flat.clone();
        few.slice(&SelectionVector::from_vec(vec![1; ROWS]), ROWS);
        let list = cast(&few, ROWS);
        assert!(list.list_child().same_values(flat.array_child()));
        assert_eq!(list.list_size(), 6);
        let mut many = flat.clone();
        many.slice(&SelectionVector::from_vec(vec![30, 2]), 2);
        assert_eq!(cast(&many, 2).list_size(), 6);
    }
    /// A NULL row whose elements are still in the ARRAY's child has an entry of no elements, so what goes by the entries
    /// without looking at the validity does not see them either.
    #[test]
    fn null_arrays_have_no_elements() {
        let mut flat = Vector::new(LogicalType::array(LogicalType::INTEGER, 3), ROWS);
        flat.array_child_mut().data_mut::<i32>().fill(7);
        flat.validity_mut().set_invalid(1);
        let mut dictionary = flat.clone();
        dictionary.slice(&SelectionVector::from_vec(vec![1, 0, 1]), 3);
        let mut constant = flat.clone();
        constant.validity_mut().set_invalid(0);
        constant.set_constant();
        for (source, count, nulls) in [
            (&flat, ROWS, vec![1]),
            (&dictionary, 3, vec![0, 2]),
            (&constant, 1, vec![0]),
        ] {
            let mut list = Vector::new(LogicalType::list(LogicalType::INTEGER), 1);
            nested_cast(source, &mut list, count, CastMode::Strict).unwrap();
            for row in 0..count {
                let null = nulls.contains(&row);
                assert_eq!(list.is_valid(row), !null, "row {row}");
                assert_eq!(
                    list.data::<ListEntry>()[row].length,
                    if null { 0 } else { 3 },
                    "row {row}"
                );
            }
        }
    }

    /// What is written to the LIST, or cast into the same vector for the next chunk, changes neither the ARRAY whose
    /// elements it shares nor a LIST kept from before.
    #[test]
    fn shared_elements_are_not_written_to() {
        let array = |value: &str| {
            let mut array = Vector::new(LogicalType::array(LogicalType::VARCHAR, 2), 2);
            for at in 0..4 {
                array.array_child_mut().set_str(at, value.as_bytes());
            }
            array
        };
        let texts = |lists: &Vector| -> Vec<String> {
            let rows = (0..2).map(|row| lists.get_value(row).try_to_string().unwrap());
            rows.collect()
        };
        let (first, second) = (array("the first chunk's text"), array("the second chunk's text"));
        let before = texts(&first);
        let mut list = Vector::new(LogicalType::list(LogicalType::VARCHAR), 2);
        nested_cast(&first, &mut list, 2, CastMode::Strict).unwrap();
        assert!(list.list_child().same_values(first.array_child()));
        let kept = list.clone();
        list.list_child_mut().set_str(0, b"written over, and not inlined");
        list.list_child_mut().set_null(3, true);
        assert_eq!(texts(&first), before);
        assert_eq!(texts(&kept), before);
        nested_cast(&second, &mut list, 2, CastMode::Strict).unwrap();
        assert_eq!(texts(&list), texts(&second));
        assert_eq!(texts(&first), before);
        assert_eq!(texts(&kept), before);
    }

    /// Compares the cast of `source` to `target` with the cast of each of its values: what the rows hold, or the error.
    fn assert_same_list_cast(source: &Vector, target: &LogicalType, count: usize, what: &str) {
        let what = format!("{} to {target}, {what}", source.logical_type());
        assert!(casts_elements(source.logical_type(), target), "{what}");
        for mode in [CastMode::Strict, CastMode::Try] {
            let (mut whole, mut by_value) = (Vector::new(target.clone(), 1), Vector::new(target.clone(), 1));
            let expected = cast_by_value(source, &mut by_value, count, mode);
            let failed = expected.is_err();
            // by itself too: `nested_cast` would hide that it fails where no value does
            if !failed {
                cast_elements(source, &mut whole, count, mode).unwrap_or_else(|e| panic!("{what}: {e}"));
            }
            let cast = nested_cast(source, &mut whole, count, mode);
            assert_eq!(
                cast.map_err(|e| e.to_string()),
                expected.map_err(|e| e.to_string()),
                "{what}"
            );
            for row in 0..if failed { 0 } else { count } {
                assert_eq!(whole.get_value(row), by_value.get_value(row), "{what}, row {row}");
            }
        }
    }

    /// Lists of `items(row)`, `None` for a NULL one; NULL rows keep an entry of elements, as a filter's can.
    fn lists(element: &LogicalType, rows: usize, items: impl Fn(usize) -> Option<Vec<Value>>) -> Vector {
        let ty = LogicalType::list(element.clone());
        let mut lists = Vector::new(ty.clone(), rows);
        for row in 0..rows {
            let some = items(row).unwrap_or_else(|| vec![Value::null(element.clone())]);
            let value = Value::new(ty.clone(), ValueData::List(some)).unwrap();
            lists.set_value(row, &value).unwrap();
            if items(row).is_none() {
                lists.validity_mut().set_invalid(row);
            }
        }
        lists
    }

    /// `flat` itself, parts of it as dictionaries, and rows of it as constants.
    fn assert_same_in_all_vectors(flat: &Vector, target: &LogicalType, rows: usize) {
        for count in [0, 1, rows] {
            assert_same_list_cast(flat, target, count, "flat");
        }
        for (count, step) in [(2 * rows, 7), (9, 7), (rows, 1), (0, 1)] {
            let taken = (0..count).map(|row| (row * step % rows) as u32).collect();
            let mut dictionary = flat.clone();
            dictionary.slice(&SelectionVector::from_vec(taken), count);
            assert_same_list_cast(&dictionary, target, count, "dictionary");
        }
        for row in 0..4 {
            assert_same_list_cast(&Vector::constant(&flat.get_value(row)), target, rows, "constant");
        }
        // rows whose elements start within the child, and lists cut to some of their elements, which leaves gaps
        let mut later = flat.clone();
        let entries = later.data::<ListEntry>().to_vec();
        later.data_mut::<ListEntry>()[..rows - 6].copy_from_slice(&entries[6..rows]);
        assert_same_list_cast(&later, target, rows - 6, "later rows");
        let mut cut = flat.clone();
        for entry in &mut cut.data_mut::<ListEntry>()[..rows] {
            if entry.length > 1 {
                *entry = ListEntry::new(entry.offset + 1, entry.length - 1);
            }
        }
        assert_same_list_cast(&cut, target, rows, "cut lists");
    }

    #[test]
    fn lists_cast_like_each_value() {
        let numbers = [
            LogicalType::BOOLEAN,
            LogicalType::TINYINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
            LogicalType::DOUBLE,
            LogicalType::decimal(9, 2),
            LogicalType::VARCHAR,
        ];
        for from in &numbers {
            let flat = lists(from, ROWS, |row| {
                (row % 7 != 4).then(|| (0..row % 4).map(|k| element(from, row + k)).collect())
            });
            for to in &numbers {
                if from != to {
                    assert_same_in_all_vectors(&flat, &LogicalType::list(to.clone()), ROWS);
                }
            }
            // lists of lists and of arrays, and arrays read as lists of another type
            let to = if *from == LogicalType::INTEGER {
                LogicalType::DOUBLE
            } else {
                LogicalType::INTEGER
            };
            for inner in [LogicalType::list(from.clone()), LogicalType::array(from.clone(), 2)] {
                let flat = lists(&inner, ROWS, |row| {
                    (row % 7 != 4).then(|| (0..row % 4).map(|k| element(&inner, row + k)).collect())
                });
                let target = LogicalType::list(LogicalType::list(to.clone()));
                assert_same_in_all_vectors(&flat, &target, ROWS);
            }
            let array = LogicalType::array(from.clone(), 3);
            let mut arrays = Vector::new(array.clone(), ROWS);
            for row in 0..ROWS {
                arrays.set_value(row, &element(&array, row)).unwrap();
            }
            assert_same_list_cast(&arrays, &LogicalType::list(to), ROWS, "arrays");
        }
        let nulls = lists(&LogicalType::SQLNULL, ROWS, |row| {
            Some(vec![Value::null(LogicalType::SQLNULL); row % 3])
        });
        for to in [
            LogicalType::INTEGER,
            LogicalType::list(LogicalType::VARCHAR),
            LogicalType::struct_type(vec![("a".to_string(), LogicalType::BIGINT)]),
        ] {
            assert_same_in_all_vectors(&nulls, &LogicalType::list(to), ROWS);
        }
    }

    /// Texts of which some are no numbers: TRY_CAST makes those elements NULL, a cast fails for the first of them.
    #[test]
    fn lists_with_elements_that_fail_cast_like_each_value() {
        let text = |i: usize| match i % 6 {
            4 => Value::varchar(format!("no number {i}")),
            5 => Value::null(LogicalType::VARCHAR),
            _ => Value::varchar(i.to_string()),
        };
        let texts = lists(&LogicalType::VARCHAR, ROWS, |row| {
            (row % 7 != 4).then(|| (0..row % 4).map(|k| text(row + k)).collect())
        });
        for to in [
            LogicalType::INTEGER,
            LogicalType::DOUBLE,
            LogicalType::BOOLEAN,
            LogicalType::decimal(4, 1),
            LogicalType::DATE,
        ] {
            assert_same_in_all_vectors(&texts, &LogicalType::list(to), ROWS);
        }
        let large = lists(&LogicalType::BIGINT, ROWS, |row| {
            Some((0..row % 4).map(|k| Value::bigint(((row + k) * 10) as i64)).collect())
        });
        assert_same_in_all_vectors(&large, &LogicalType::list(LogicalType::TINYINT), ROWS);
    }

    /// `rows` rows of `ty`, some of them NULL with fields that are not, as a filter can leave them.
    fn structs(ty: &LogicalType, rows: usize) -> Vector {
        let mut structs = Vector::new(ty.clone(), rows);
        for row in 0..rows {
            let fields = ty.struct_children().iter().enumerate();
            let fields = fields.map(|(k, (_, field))| element(field, row + k)).collect();
            let value = Value::new(ty.clone(), ValueData::Struct(fields)).unwrap();
            structs.set_value(row, &value).unwrap();
            match row % 7 {
                4 => structs.set_null(row, true),
                5 => structs.validity_mut().set_invalid(row),
                _ => {}
            }
        }
        structs
    }

    /// [`cast_fields`] alone and [`nested_cast`] against the cast of each value.
    fn assert_same_struct_cast(source: &Vector, target: &LogicalType, count: usize, what: &str) {
        let what = format!("{} to {target}, {what}", source.logical_type());
        assert!(casts_fields(source.logical_type(), target), "{what}");
        for mode in [CastMode::Strict, CastMode::Try] {
            let (mut whole, mut by_value) = (Vector::new(target.clone(), 1), Vector::new(target.clone(), 1));
            let expected = cast_by_value(source, &mut by_value, count, mode).map_err(|e| e.to_string());
            if expected.is_ok() {
                cast_fields(source, &mut whole, count, mode).unwrap_or_else(|e| panic!("{what}: {e}"));
                for row in 0..count {
                    assert_eq!(whole.get_value(row), by_value.get_value(row), "{what}, row {row}");
                }
            }
            let cast = nested_cast(source, &mut whole, count, mode).map_err(|e| e.to_string());
            assert_eq!(cast, expected, "{what}");
            if expected.is_err() {
                continue;
            }
            whole.flatten(count);
            for row in 0..count {
                assert_eq!(whole.get_value(row), by_value.get_value(row), "{what}, row {row}");
                // what reads a field without looking at the STRUCT finds a NULL as well
                for field in whole.struct_children() {
                    assert!(whole.is_valid(row) || !field.is_valid(row), "{what}, row {row}");
                }
            }
        }
    }

    fn named(fields: &[(&str, LogicalType)]) -> LogicalType {
        LogicalType::struct_type(fields.iter().map(|(n, ty)| (n.to_string(), ty.clone())).collect())
    }

    #[test]
    fn structs_cast_like_each_value() {
        use LogicalType as T;
        let inner = |ty: &T| named(&[("x", ty.clone()), ("y", T::VARCHAR)]);
        let source = named(&[
            ("a", T::INTEGER),
            ("b", T::VARCHAR),
            ("c", T::list(T::INTEGER)),
            ("d", inner(&T::BIGINT)),
            ("e", T::list(inner(&T::INTEGER))),
        ]);
        let targets = [
            // other types, another order, other cases of the names, fields left out, and fields that are not there
            named(&[("a", T::BIGINT), ("b", T::VARCHAR)]),
            named(&[("B", T::BLOB), ("A", T::VARCHAR), ("new", T::list(T::DATE))]),
            named(&[
                ("c", T::list(T::DOUBLE)),
                ("a", T::decimal(9, 2)),
                ("none", inner(&T::DATE)),
            ]),
            named(&[("d", inner(&T::DOUBLE)), ("c", T::list(T::VARCHAR))]),
            named(&[("d", named(&[("y", T::VARCHAR), ("z", T::DATE)])), ("a", T::TINYINT)]),
            named(&[("e", T::list(inner(&T::DOUBLE))), ("a", T::INTEGER)]),
            // lists of a length that no ARRAY of this size has, and texts that are no numbers
            named(&[("c", T::array(T::INTEGER, 2)), ("a", T::INTEGER)]),
            named(&[("b", T::INTEGER), ("a", T::INTEGER)]),
        ];
        let flat = structs(&source, ROWS);
        for target in &targets {
            for count in [0, 1, ROWS] {
                assert_same_struct_cast(&flat, target, count, "flat");
            }
            for (count, step) in [(2 * ROWS, 7), (9, 7), (ROWS, 1), (0, 1)] {
                let taken = (0..count).map(|row| (row * step % ROWS) as u32).collect();
                let mut dictionary = flat.clone();
                dictionary.slice(&SelectionVector::from_vec(taken), count);
                assert_same_struct_cast(&dictionary, target, count, "dictionary");
            }
            for row in 0..7 {
                let constant = Vector::constant(&flat.get_value(row));
                assert_same_struct_cast(&constant, target, ROWS, "constant");
                assert_same_struct_cast(&constant, target, 0, "constant without rows");
            }
            // lists and arrays of them
            let some = |row: usize| (row % 7 != 4).then(|| (0..row % 4).map(|k| element(&source, row + k)).collect());
            assert_same_in_all_vectors(&lists(&source, ROWS, some), &T::list(target.clone()), ROWS);
            let two = |row: usize| (row % 7 != 4).then(|| (0..2).map(|k| element(&source, row + k)).collect());
            assert_same_in_all_vectors(&lists(&source, ROWS, two), &T::array(target.clone(), 2), ROWS);
        }
    }

    /// Fields without names are cast by their place, and rows that a filter left out are not cast.
    #[test]
    fn unnamed_and_filtered_structs_cast_like_each_value() {
        use LogicalType as T;
        let source = named(&[("", T::INTEGER), ("", T::VARCHAR)]);
        let target = named(&[("p", T::BIGINT), ("q", T::BLOB)]);
        assert_same_struct_cast(&structs(&source, ROWS), &target, ROWS, "unnamed");
        let texts = named(&[("a", T::VARCHAR)]);
        let mut flat = Vector::new(texts.clone(), 3);
        for (row, text) in ["1", "x", "3"].into_iter().enumerate() {
            let value = Value::new(texts.clone(), ValueData::Struct(vec![Value::varchar(text)])).unwrap();
            flat.set_value(row, &value).unwrap();
        }
        let mut result = Vector::new(named(&[("a", T::INTEGER)]), 1);
        assert!(cast_fields(&flat, &mut result, 3, CastMode::Strict).is_err());
        flat.slice(&SelectionVector::from_vec(vec![0, 2, 2]), 3);
        cast_fields(&flat, &mut result, 3, CastMode::Strict).unwrap();
        assert_eq!(result.struct_children()[0].data::<i32>()[..3], [1, 3, 3]);
    }

    #[test]
    fn arrays_cast_like_each_value() {
        let types = [
            LogicalType::BOOLEAN,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::DOUBLE,
            LogicalType::decimal(9, 2),
            LogicalType::VARCHAR,
        ];
        for from in &types {
            // lists of three, and lists of other lengths among them; NULL rows in both
            let threes = |row: usize| (row % 7 != 4).then(|| (0..3).map(|k| element(from, row + k)).collect());
            let mixed = |row: usize| (row % 7 != 4).then(|| (0..row % 4).map(|k| element(from, row + k)).collect());
            let full = |row: usize| Some((0..3).map(|k| element(from, row + k)).collect());
            let from_lists = [
                lists(from, ROWS, threes),
                lists(from, ROWS, mixed),
                lists(from, ROWS, full),
            ];
            let array = LogicalType::array(from.clone(), 3);
            let mut arrays = Vector::new(array.clone(), ROWS);
            for row in 0..ROWS {
                arrays.set_value(row, &element(&array, row)).unwrap();
            }
            for to in &types {
                let target = LogicalType::array(to.clone(), 3);
                for flat in &from_lists {
                    assert_same_in_all_vectors(flat, &target, ROWS);
                }
                if from != to {
                    assert_same_list_cast(&arrays, &target, ROWS, "arrays");
                    let mut some = arrays.clone();
                    some.slice(&SelectionVector::from_vec(vec![5, 3, 3, 0]), 4);
                    assert_same_list_cast(&some, &target, 4, "a dictionary of arrays");
                }
            }
            // arrays in lists, lists in arrays, and arrays of arrays
            let to = if *from == LogicalType::INTEGER {
                LogicalType::DOUBLE
            } else {
                LogicalType::INTEGER
            };
            let list = |ty: &LogicalType| LogicalType::list(ty.clone());
            let two = |ty: &LogicalType| LogicalType::array(ty.clone(), 2);
            for (inner, target) in [
                (list(from), list(&two(&to))),
                (list(from), two(&list(&to))),
                (list(from), two(&two(&to))),
                (two(from), two(&two(&to))),
                (two(from), two(&list(&to))),
            ] {
                let flat = lists(&inner, ROWS, |row| {
                    (row % 7 != 4).then(|| {
                        (0..2)
                            .map(|k| {
                                let items = (0..2).map(|j| element(from, row + k + j)).collect();
                                Value::new(inner.clone(), ValueData::List(items)).unwrap()
                            })
                            .collect()
                    })
                });
                assert_same_in_all_vectors(&flat, &target, ROWS);
            }
        }
        let nulls = lists(&LogicalType::SQLNULL, ROWS, |_| {
            Some(vec![Value::null(LogicalType::SQLNULL); 2])
        });
        for to in [
            LogicalType::INTEGER,
            LogicalType::struct_type(vec![("a".to_string(), LogicalType::BIGINT)]),
        ] {
            assert_same_in_all_vectors(&nulls, &LogicalType::array(to, 2), ROWS);
        }
        // texts of which some are no numbers
        let texts = lists(&LogicalType::VARCHAR, ROWS, |row| {
            let text = |k: usize| match (row + k) % 6 {
                4 => format!("no number {row}"),
                other => other.to_string(),
            };
            Some((0..2).map(|k| Value::varchar(text(k))).collect())
        });
        assert_same_in_all_vectors(&texts, &LogicalType::array(LogicalType::INTEGER, 2), ROWS);
    }

    /// The elements of an ARRAY that is NULL are NULL, also those of a list of another length that TRY_CAST gives up.
    #[test]
    fn elements_of_null_arrays_are_null() {
        let source = lists(&LogicalType::INTEGER, 4, |row| {
            (row != 1).then(|| vec![Value::integer(7); if row == 2 { 3 } else { 2 }])
        });
        let mut arrays = Vector::new(LogicalType::array(LogicalType::BIGINT, 2), 1);
        cast_elements(&source, &mut arrays, 4, CastMode::Try).unwrap();
        for row in 0..4 {
            let valid = row == 0 || row == 3;
            assert_eq!(arrays.is_valid(row), valid);
            assert_eq!(arrays.array_child().is_valid(row * 2 + 1), valid);
        }
    }

    /// Elements that no row has are not cast: they fail nothing, and are not in the result.
    #[test]
    fn unused_elements_are_not_cast() {
        let texts = |row: usize| {
            let items = if row == 1 { ["1", "x", "3"] } else { ["4", "5", "6"] };
            items.map(Value::varchar).to_vec()
        };
        let flat = lists(&LogicalType::VARCHAR, 3, |row| Some(texts(row)));
        let cast = |source: &Vector, count| {
            let mut result = Vector::new(LogicalType::list(LogicalType::INTEGER), 1);
            cast_elements(source, &mut result, count, CastMode::Strict).map(|()| result)
        };
        assert!(cast(&flat, 3).is_err());
        let mut filtered = flat.clone();
        filtered.slice(&SelectionVector::from_vec(vec![0, 2]), 2);
        assert_eq!(cast(&filtered, 2).unwrap().list_size(), 6);
        let mut null = flat.clone();
        null.validity_mut().set_invalid(1);
        assert_eq!(cast(&null, 3).unwrap().list_size(), 6);
        let mut cut = flat.clone();
        cut.data_mut::<ListEntry>()[1] = ListEntry::new(5, 1);
        assert_eq!(cast(&cut, 3).unwrap().list_size(), 7);
        // a row that is there many times is cast once
        let mut repeated = flat.clone();
        repeated.slice(&SelectionVector::from_vec(vec![2; ROWS]), ROWS);
        assert_eq!(cast(&repeated, ROWS).unwrap().list_size(), 3);
    }
}
