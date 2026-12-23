//! LIST, ARRAY, STRUCT, TUPLE and MAP to VARCHAR (`NestedToVarcharCast` and the casts of each type): the children are
//! cast to texts as one vector each, and the text of a row is put together from theirs.

use super::cast::to_varchar;
use pintaildb_common::Result;
use pintaildb_common::string_cast::{append_nested_string, escape_nested_string};
use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId, PhysicalType, extension_type_text};
use pintaildb_common::vector::{SelectionVector, UnifiedFormat, Vector, VectorType};

/// The texts of some rows of a child.
struct Texts {
    texts: UnifiedFormat,
    /// Whether they are of a nested type, whose texts need no quotes.
    nested: bool,
}

impl Texts {
    fn of(child: &Vector, rows: Vec<u32>) -> Result<Self> {
        let count = rows.len();
        let ty = child.logical_type();
        let nested = ty.is_nested();
        let mut texts = Vector::new(LogicalType::VARCHAR, 0);
        if count > 0 {
            let mut child = child.clone();
            child.slice(&SelectionVector::from_vec(rows), count);
            match ty.id() == LogicalTypeId::Varchar && extension_type_text(ty).is_none() {
                true => texts = child,
                false => to_varchar(&child, &mut texts, count)?,
            }
        }
        Ok(Self {
            texts: texts.to_unified(count),
            nested,
        })
    }

    #[inline]
    fn append(&self, out: &mut Vec<u8>, at: usize) {
        if !self.texts.is_valid(at) {
            out.extend_from_slice(b"NULL");
            return;
        }
        let text = self.texts.str_at(at);
        if self.nested {
            out.extend_from_slice(text);
        } else if text.is_ascii() {
            append_nested_string(out, text, false);
        } else {
            append_nested_string(out, String::from_utf8_lossy(text).as_bytes(), false);
        }
    }
}

/// Whether a value of type `child` has the same text inside of a nested value as [`Texts`] gives it: a UNION is quoted
/// as its member would be, and a VARIANT as what it holds.
fn plain_child(child: &LogicalType) -> bool {
    !matches!(child.id(), LogicalTypeId::Union | LogicalTypeId::Variant)
}

/// Casts `source` to VARCHAR. `false`, with nothing written, for the types and vectors it doesn't know.
pub(super) fn nested_to_varchar(source: &Vector, result: &mut Vector, count: usize) -> Result<bool> {
    let ty = source.logical_type();
    if extension_type_text(ty).is_some() {
        return Ok(false);
    }
    let known = match ty.id() {
        LogicalTypeId::List | LogicalTypeId::Array => ty.child_type().is_some_and(|child| {
            // the documents of a JSON[] are not quoted
            plain_child(child) && !(child.id() == LogicalTypeId::Varchar && child.alias() == Some("JSON"))
        }),
        LogicalTypeId::Map => ty
            .child_type()
            .is_some_and(|entry| entry.struct_children().iter().all(|(_, part)| plain_child(part))),
        LogicalTypeId::Struct | LogicalTypeId::Tuple => ty.struct_children().iter().all(|(_, part)| plain_child(part)),
        _ => false,
    };
    // what holds the rows, whose children can be reached
    let base = source.dictionary().map_or(source, |(_, child)| child);
    let reachable = |vector: &Vector| matches!(vector.vector_type(), VectorType::Flat | VectorType::Constant);
    if !known || !reachable(base) {
        return Ok(false);
    }
    let constant = source.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let data = source.to_unified(rows);
    match base.physical_type() {
        PhysicalType::List => {
            let lists = data.data::<ListEntry>();
            let child = base.list_child();
            let is_map = ty.id() == LogicalTypeId::Map;
            if is_map && !reachable(child) {
                return Ok(false);
            }
            let mut items = Vec::new();
            for row in (0..rows).filter(|&row| data.is_valid(row)) {
                let list = lists[data.sel.get(row)];
                items.extend((list.offset..list.offset + list.length).map(|item| item as u32));
            }
            let (keys, values) = if is_map {
                let parts = base_children(child, &items)?;
                let mut parts = parts.into_iter();
                (parts.next(), parts.next())
            } else {
                (Some(Texts::of(child, items)?), None)
            };
            let Some(keys) = keys else {
                return Ok(false);
            };
            let (open, close) = if is_map { (b'{', b'}') } else { (b'[', b']') };
            let mut at = 0;
            write_rows(result, constant, rows, &data, |index, out| {
                out.push(open);
                for item in 0..lists[index].length {
                    if item > 0 {
                        out.extend_from_slice(b", ");
                    }
                    keys.append(out, at);
                    if let Some(values) = &values {
                        out.push(b'=');
                        values.append(out, at);
                    }
                    at += 1;
                }
                out.push(close);
            });
        }
        PhysicalType::Array => {
            let size = ty.array_size().expect("ARRAY has a size") as usize;
            let mut items = Vec::new();
            for row in (0..rows).filter(|&row| data.is_valid(row)) {
                let start = data.sel.get(row) * size;
                items.extend((start..start + size).map(|item| item as u32));
            }
            let texts = Texts::of(base.array_child(), items)?;
            let mut at = 0;
            write_rows(result, constant, rows, &data, |_, out| {
                out.push(b'[');
                for item in 0..size {
                    if item > 0 {
                        out.extend_from_slice(b", ");
                    }
                    texts.append(out, at);
                    at += 1;
                }
                out.push(b']');
            });
        }
        PhysicalType::Struct => {
            let used: Vec<u32> = (0..rows)
                .filter(|&row| data.is_valid(row))
                .map(|row| data.sel.get(row) as u32)
                .collect();
            let fields = base_children(base, &used)?;
            let tuple = ty.id() == LogicalTypeId::Tuple;
            let names: Vec<String> = ty
                .struct_children()
                .iter()
                .map(|(name, _)| match tuple {
                    true => String::new(),
                    false => escape_nested_string(name, true) + ": ",
                })
                .collect();
            let (open, close): (u8, &[u8]) = match (tuple, fields.len()) {
                // a tuple of one element has a comma after it
                (true, 1) => (b'(', b",)"),
                (true, _) => (b'(', b")"),
                (false, _) => (b'{', b"}"),
            };
            let mut at = 0;
            write_rows(result, constant, rows, &data, |_, out| {
                out.push(open);
                for (i, (name, field)) in names.iter().zip(&fields).enumerate() {
                    if i > 0 {
                        out.extend_from_slice(b", ");
                    }
                    out.extend_from_slice(name.as_bytes());
                    field.append(out, at);
                }
                out.extend_from_slice(close);
                at += 1;
            });
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// The texts of `rows` of each child of a flat STRUCT vector.
fn base_children(parent: &Vector, rows: &[u32]) -> Result<Vec<Texts>> {
    let children = parent.struct_children().iter();
    // the one row of a constant is that of each of its children
    children.map(|child| Texts::of(child, rows.to_vec())).collect()
}

/// Writes the text `write` appends for each row that is not NULL, given where its data is; the rows come in order.
fn write_rows(
    result: &mut Vector,
    constant: bool,
    rows: usize,
    data: &UnifiedFormat,
    mut write: impl FnMut(usize, &mut Vec<u8>),
) {
    result.prepare_flat(rows.max(1));
    result.write_strs(rows, |row, out| {
        let valid = data.is_valid(row);
        if valid {
            write(data.sel.get(row), out);
        }
        valid
    });
    if constant {
        result.set_constant();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::value::Value;

    /// The rows of `source` have the texts that `Value::try_to_string` gives, whatever the vector is.
    fn check(source: &Vector, count: usize) {
        let expected = |vector: &Vector, row: usize| {
            let value: Value = vector.get_value(row);
            (!value.is_null()).then(|| value.try_to_string().unwrap().into_bytes())
        };
        let mut backwards = source.clone();
        let rows = (0..count as u32).rev().filter(|row| row % 3 != 1).collect::<Vec<_>>();
        let sliced = rows.len();
        backwards.slice(&SelectionVector::from_vec(rows), sliced);
        let constant = Vector::constant(&source.get_value(0));
        for (vector, count) in [(source, count), (&backwards, sliced), (&constant, 3)] {
            let mut result = Vector::new(LogicalType::VARCHAR, 0);
            assert!(nested_to_varchar(vector, &mut result, count).unwrap());
            let texts = result.to_unified(count);
            for row in 0..count {
                let text = texts.is_valid(row).then(|| texts.str_at(row).to_vec());
                assert_eq!(text, expected(vector, row), "{} row {row}", vector.logical_type());
            }
        }
    }

    fn vector(ty: &LogicalType, rows: &[Value]) -> Vector {
        let mut vector = Vector::new(ty.clone(), rows.len());
        for (row, value) in rows.iter().enumerate() {
            vector.set_value(row, value).unwrap();
        }
        vector
    }

    #[test]
    fn nested_texts_are_those_of_the_values() {
        use pintaildb_common::value::ValueData;
        let words = [
            "plain",
            "",
            " led",
            "a,b",
            "it's",
            "back\\slash",
            "NuLL",
            "é",
            "x:y",
            "[1]",
        ];
        let word = |i: usize| match i % 11 {
            10 => Value::null(LogicalType::VARCHAR),
            i => Value::varchar(words[i]),
        };
        let list_type = LogicalType::list(LogicalType::VARCHAR);
        let list = |i: usize| match i % 5 {
            4 => Value::null(list_type.clone()),
            length => {
                let items = (0..length).map(|item| word(i + item)).collect();
                Value::new(list_type.clone(), ValueData::List(items)).unwrap()
            }
        };
        let struct_type = LogicalType::struct_type(vec![
            ("a".to_string(), LogicalType::INTEGER),
            ("it's".to_string(), list_type.clone()),
        ]);
        let of_both = |i: usize| match i % 7 {
            6 => Value::null(struct_type.clone()),
            _ => {
                let fields = vec![Value::integer(i as i32 - 3), list(i)];
                Value::new(struct_type.clone(), ValueData::Struct(fields)).unwrap()
            }
        };
        let deep_type = LogicalType::list(struct_type.clone());
        let deep = |i: usize| {
            let items = (0..i % 3).map(|item| of_both(i + item)).collect();
            Value::new(deep_type.clone(), ValueData::List(items)).unwrap()
        };
        check(&vector(&list_type, &(0..60).map(list).collect::<Vec<_>>()), 60);
        check(&vector(&struct_type, &(0..60).map(of_both).collect::<Vec<_>>()), 60);
        check(&vector(&deep_type, &(0..60).map(deep).collect::<Vec<_>>()), 60);
    }
}
