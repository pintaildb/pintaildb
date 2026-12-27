// Ported from cpp-baseline/src/common/vector_operations/vector_copy.cpp (VectorOperations::Copy)
// @ rust-port-baseline

use super::{Repr, SelectionVector, Vector};
use crate::types::{Interval, ListEntry, PhysicalType, StringT};

/// How copied strings keep their bytes alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringCopy {
    /// Copy the bytes of long strings into the target's own string buffer. The target then owns
    /// everything it references (as a `ColumnDataCollection` must).
    Deep,
    /// Copy only the 16-byte strings and keep the source's buffer alive from the target.
    Reference,
}

impl Vector {
    /// Copies rows `start..start + count` of `source` into rows `target_offset..` of this flat
    /// vector: [`Self::copy_from`] with a contiguous selection, which a flat source of a fixed-width
    /// type copies as one slice, without looking at the validity of rows that are all valid.
    pub fn copy_range_from(
        &mut self,
        source: &Vector,
        start: usize,
        count: usize,
        target_offset: usize,
        strings: StringCopy,
    ) {
        if count == 0 {
            return;
        }
        let shared_strings = source.physical_type() == PhysicalType::Varchar && strings == StringCopy::Reference;
        let fixed = !matches!(
            source.physical_type(),
            PhysicalType::Varchar | PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
        );
        if fixed && source.vector_type() != super::VectorType::Flat && source.logical_type() == self.logical_type() {
            return self.copy_selected_range(source, start, count, target_offset);
        }
        if !(fixed || shared_strings)
            || source.vector_type() != super::VectorType::Flat
            || source.logical_type() != self.logical_type()
        {
            let sel = SelectionVector::from_vec((start..start + count).map(|i| i as u32).collect());
            return self.copy_from(source, &sel, count, target_offset, strings);
        }
        let end = target_offset + count;
        // rows that go to the end, into room kept for them, are written there once; others over what is there
        let append = self.starts_append(target_offset, count);
        if !append && self.capacity() < end {
            self.resize(end.next_power_of_two());
        }
        if !source.validity().all_valid() || !self.validity().all_valid() {
            let validity = source.validity();
            self.validity_mut()
                .set_range(target_offset, count, |i| validity.is_valid(start + i));
        }
        macro_rules! copy {
            ($t:ty) => {{
                let input = &source.data::<$t>()[start..start + count];
                if append {
                    self.appended(count).append_slice(input);
                } else {
                    self.data_mut::<$t>()[target_offset..end].copy_from_slice(input);
                }
            }};
        }
        match self.physical_type() {
            PhysicalType::Bool => copy!(bool),
            PhysicalType::Int8 => copy!(i8),
            PhysicalType::Int16 => copy!(i16),
            PhysicalType::Int32 => copy!(i32),
            PhysicalType::Int64 => copy!(i64),
            PhysicalType::Int128 => copy!(i128),
            PhysicalType::UInt8 => copy!(u8),
            PhysicalType::UInt16 => copy!(u16),
            PhysicalType::UInt32 => copy!(u32),
            PhysicalType::UInt64 => copy!(u64),
            PhysicalType::UInt128 => copy!(u128),
            PhysicalType::Float => copy!(f32),
            PhysicalType::Double => copy!(f64),
            PhysicalType::Interval => copy!(Interval),
            PhysicalType::Varchar => {
                self.keep_strings_alive(source);
                let input = &source.data::<StringT>()[start..start + count];
                if append {
                    // the strings stay valid, as below
                    return self.appended(count).append_slice(input);
                }
                // SAFETY: the copied strings point into `source`'s string buffer (or are inlined),
                // which keep_strings_alive just registered with this vector.
                let out = unsafe { self.string_data_mut() };
                out[target_offset..end].copy_from_slice(input);
            }
            _ => {
                let sel = SelectionVector::from_vec((start..start + count).map(|i| i as u32).collect());
                self.copy_from(source, &sel, count, target_offset, strings);
            }
        }
    }

    /// [`Self::copy_range_from`] of a fixed-width source that is not flat (a dictionary, a constant): the rows
    /// are read through its selection, whose kind is looked at once rather than per row.
    fn copy_selected_range(&mut self, source: &Vector, start: usize, count: usize, target_offset: usize) {
        let end = target_offset + count;
        // rows that go to the end, into room kept for them, are written there once; others over what is there
        let append = self.starts_append(target_offset, count);
        if !append && self.capacity() < end {
            self.resize(end.next_power_of_two());
        }
        let u = source.to_unified(start + count);
        if !(u.validity.all_valid() && self.validity().all_valid()) {
            self.validity_mut()
                .set_range(target_offset, count, |i| u.validity.is_valid(u.sel.get(start + i)));
        }
        macro_rules! copy {
            ($t:ty) => {{
                let input = u.data::<$t>();
                if append {
                    let out = self.appended(count);
                    let mut gather = |rows: &[u32]| out.append_with(count, |i| input[rows[i] as usize]);
                    match &u.sel {
                        SelectionVector::Identity => out.append_slice(&input[start..start + count]),
                        SelectionVector::Zero => out.append_with(count, |_| input[0]),
                        SelectionVector::Explicit(rows) => gather(&rows[start..start + count]),
                        SelectionVector::Window {
                            indices,
                            start: first,
                        } => gather(&indices[first + start..first + start + count]),
                    }
                    return;
                }
                let out = &mut self.data_mut::<$t>()[target_offset..end];
                let mut gather = |rows: &[u32]| {
                    for (value, &row) in out.iter_mut().zip(rows) {
                        *value = input[row as usize];
                    }
                };
                match &u.sel {
                    SelectionVector::Identity => out.copy_from_slice(&input[start..start + count]),
                    SelectionVector::Zero => out.fill(input[0]),
                    SelectionVector::Explicit(rows) => gather(&rows[start..start + count]),
                    SelectionVector::Window {
                        indices,
                        start: first,
                    } => gather(&indices[first + start..first + start + count]),
                }
            }};
        }
        match self.physical_type() {
            PhysicalType::Bool => copy!(bool),
            PhysicalType::Int8 => copy!(i8),
            PhysicalType::Int16 => copy!(i16),
            PhysicalType::Int32 => copy!(i32),
            PhysicalType::Int64 => copy!(i64),
            PhysicalType::Int128 => copy!(i128),
            PhysicalType::UInt8 => copy!(u8),
            PhysicalType::UInt16 => copy!(u16),
            PhysicalType::UInt32 => copy!(u32),
            PhysicalType::UInt64 => copy!(u64),
            PhysicalType::UInt128 => copy!(u128),
            PhysicalType::Float => copy!(f32),
            PhysicalType::Double => copy!(f64),
            PhysicalType::Interval => copy!(Interval),
            _ => {
                let sel = SelectionVector::from_vec((start..start + count).map(|i| i as u32).collect());
                self.copy_from(source, &sel, count, target_offset, StringCopy::Deep);
            }
        }
    }

    /// Copies rows `sel[0..count]` of `source` (any vector type) into rows
    /// `target_offset..target_offset + count` of this flat vector, growing it if needed
    /// (`VectorOperations::Copy`). LIST children are appended to this vector's child.
    pub fn copy_from(
        &mut self,
        source: &Vector,
        sel: &SelectionVector,
        count: usize,
        target_offset: usize,
        strings: StringCopy,
    ) {
        assert_eq!(
            source.logical_type(),
            self.logical_type(),
            "copy between vectors of different types"
        );
        if count == 0 {
            return;
        }
        let end = target_offset + count;
        // rows that go to the end, into room kept for them, are written there once; others over what is there
        let append = self.starts_append(target_offset, count);
        if !append && self.capacity() < end {
            self.resize(end.next_power_of_two());
        }
        // Struct and array rows live in their children; their unified format carries only
        // validity, so resolve rows through the dictionary/constant layers first.
        let mut flat_source;
        let source = match source.physical_type() {
            // the fields of a flat one are copied by the same rows, without a vector of those rows between
            PhysicalType::Struct if matches!(source.repr, Repr::Flat(_)) => {
                let valid = source.validity();
                if !(valid.all_valid() && self.validity().all_valid()) {
                    self.validity_mut()
                        .set_range(target_offset, count, |i| valid.is_valid(sel.get(i)));
                }
                for (target, child) in self.struct_children_mut().iter_mut().zip(source.struct_children()) {
                    target.copy_from(child, sel, count, target_offset, strings);
                }
                return;
            }
            PhysicalType::Struct | PhysicalType::Array => {
                flat_source = source.clone();
                flat_source.slice(sel, count);
                flat_source.flatten(count);
                return self.copy_nested(&flat_source, count, target_offset, strings);
            }
            _ => source,
        };
        // The unified view must cover the source rows the selection reads, not the copy count.
        let u = source.to_unified(sel_len(sel, count));
        // rows that are all valid going where all are valid change nothing
        if !(u.validity.all_valid() && self.validity().all_valid()) {
            self.validity_mut()
                .set_range(target_offset, count, |i| u.validity.is_valid(u.sel.get(sel.get(i))));
        }
        macro_rules! copy {
            ($t:ty) => {{
                let input = u.data::<$t>();
                if append {
                    return self
                        .appended(count)
                        .append_with(count, |i| input[u.sel.get(sel.get(i))]);
                }
                let out = self.data_mut::<$t>();
                for i in 0..count {
                    out[target_offset + i] = input[u.sel.get(sel.get(i))];
                }
            }};
        }
        match self.physical_type() {
            PhysicalType::Bool => copy!(bool),
            PhysicalType::Int8 => copy!(i8),
            PhysicalType::Int16 => copy!(i16),
            PhysicalType::Int32 => copy!(i32),
            PhysicalType::Int64 => copy!(i64),
            PhysicalType::Int128 => copy!(i128),
            PhysicalType::UInt8 => copy!(u8),
            PhysicalType::UInt16 => copy!(u16),
            PhysicalType::UInt32 => copy!(u32),
            PhysicalType::UInt64 => copy!(u64),
            PhysicalType::UInt128 => copy!(u128),
            PhysicalType::Float => copy!(f32),
            PhysicalType::Double => copy!(f64),
            PhysicalType::Interval => copy!(Interval),
            PhysicalType::Varchar => match strings {
                StringCopy::Deep => {
                    // the buffer and its lock taken once for all rows; a string's bytes are read without it
                    let buffer = self.string_buffer();
                    let mut writer = buffer.writer();
                    // the string copied last and its copy, which the rows after it that point at the same bytes share:
                    // an UNNEST or a join can repeat a long string over a whole vector
                    let mut last: Option<(*const [u8], StringT)> = None;
                    let mut add = |bytes: &[u8]| match last {
                        Some((copied, string)) if std::ptr::eq(copied, bytes) => string,
                        _ => {
                            let string = writer.add(bytes);
                            last = Some((std::ptr::from_ref(bytes), string));
                            string
                        }
                    };
                    let input = u.data::<StringT>();
                    let all_valid = u.validity.all_valid();
                    if append {
                        return self.appended(count).append_with(count, |i| {
                            let row = sel.get(i);
                            let index = u.sel.get(row);
                            // what a NULL row holds may point nowhere
                            if !all_valid && !u.validity.is_valid(index) {
                                return StringT::default();
                            }
                            let string = input[index];
                            if string.is_inlined() {
                                string
                            } else {
                                add(u.str_at(row))
                            }
                        });
                    }
                    // SAFETY: the strings written are inlined or point into `buffer`, this vector's own string buffer.
                    let out = unsafe { self.string_data_mut() };
                    for (i, slot) in out[target_offset..end].iter_mut().enumerate() {
                        let row = sel.get(i);
                        let index = u.sel.get(row);
                        // what a NULL row holds may point nowhere
                        if all_valid || u.validity.is_valid(index) {
                            let string = input[index];
                            *slot = if string.is_inlined() {
                                string
                            } else {
                                add(u.str_at(row))
                            };
                        }
                    }
                }
                StringCopy::Reference => {
                    self.keep_strings_alive(source);
                    let input = u.data::<StringT>();
                    if append {
                        // the strings stay valid, as below
                        return self
                            .appended(count)
                            .append_with(count, |i| input[u.sel.get(sel.get(i))]);
                    }
                    // SAFETY: the copied strings point into `source`'s string buffer (or are
                    // inlined), which keep_strings_alive just registered with this vector.
                    let out = unsafe { self.string_data_mut() };
                    for i in 0..count {
                        out[target_offset + i] = input[u.sel.get(sel.get(i))];
                    }
                }
            },
            PhysicalType::List => {
                let mut flat = source.clone();
                flat.flatten(sel_len(sel, count));
                let entries: Vec<ListEntry> = (0..count)
                    .map(|i| {
                        let row = sel.get(i);
                        if flat.is_valid(row) {
                            flat.data::<ListEntry>()[row]
                        } else {
                            ListEntry::default()
                        }
                    })
                    .collect();
                let mut offset = self.list_size();
                let child_sel = SelectionVector::from_vec(
                    entries
                        .iter()
                        .flat_map(|e| (e.offset..e.offset + e.length).map(|r| r as u32))
                        .collect(),
                );
                let child_count: usize = entries.iter().map(|e| e.length as usize).sum();
                let start = offset;
                self.set_list_size(start + child_count);
                self.list_child_mut()
                    .copy_from(flat.list_child(), &child_sel, child_count, start, strings);
                let out = self.data_mut::<ListEntry>();
                for (i, e) in entries.iter().enumerate() {
                    out[target_offset + i] = ListEntry::new(offset as u64, e.length);
                    offset += e.length as usize;
                }
            }
            other => unreachable!("vectors of {other} hold no values"),
        }
    }

    /// Writes `source[i]` to row `rows[i]` of this flat VARCHAR/BLOB vector for each of `rows`, NULLs too. The bytes of
    /// long strings are not copied: `source`'s string buffer is kept alive ([`StringCopy::Reference`]).
    pub fn scatter_strs(&mut self, source: &Vector, rows: &[u32]) {
        let u = source.to_unified(rows.len());
        self.keep_strings_alive(source);
        let input = u.data::<StringT>();
        let all_valid = u.validity.all_valid();
        let mut nulls = Vec::new();
        {
            // SAFETY: the strings written are inlined or point into `source`'s string buffer, which keep_strings_alive
            // just registered with this vector; a NULL row, which may point nowhere, is written as an empty string.
            let out = unsafe { self.string_data_mut() };
            for (i, &row) in rows.iter().enumerate() {
                let index = u.sel.get(i);
                out[row as usize] = if all_valid || u.validity.is_valid(index) {
                    input[index]
                } else {
                    nulls.push(row);
                    StringT::default()
                };
            }
        }
        if !self.validity().all_valid() {
            let valid = self.validity_mut().entries_mut();
            for &row in rows {
                valid[row as usize / 64] |= 1 << (row % 64);
            }
        }
        if !nulls.is_empty() {
            let valid = self.validity_mut().entries_mut();
            for row in nulls {
                valid[row as usize / 64] &= !(1 << (row % 64));
            }
        }
    }

    fn copy_nested(&mut self, source: &Vector, count: usize, target_offset: usize, strings: StringCopy) {
        for i in 0..count {
            let valid = source.is_valid(i);
            self.validity_mut().set(target_offset + i, valid);
        }
        let identity = SelectionVector::Identity;
        if self.physical_type() == PhysicalType::Struct {
            let sources = source.struct_children();
            for (target, child) in self.struct_children_mut().iter_mut().zip(sources) {
                target.copy_from(child, &identity, count, target_offset, strings);
            }
        } else {
            let size = self.logical_type().array_size().expect("ARRAY has a size") as usize;
            self.array_child_mut().copy_from(
                source.array_child(),
                &identity,
                count * size,
                target_offset * size,
                strings,
            );
        }
    }
}

/// Source rows a selection touches, so non-flat sources are resolved far enough.
fn sel_len(sel: &SelectionVector, count: usize) -> usize {
    match sel {
        SelectionVector::Identity => count,
        _ => (0..count).map(|i| sel.get(i) + 1).max().unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LogicalType;
    use crate::value::Value;

    /// Rows copied to the end of a vector with room for them, from flat, dictionary and constant vectors with NULLs, in
    /// pieces that end within a word: each row is what it is in a vector made with all its rows, which grows once its
    /// room is used up and which a clone does not see change.
    #[test]
    fn appends_read_as_copies() {
        for ty in [
            LogicalType::BOOLEAN,
            LogicalType::SMALLINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
            LogicalType::VARCHAR,
        ] {
            let mut flat = Vector::new(ty.clone(), 40);
            for row in 0..40 {
                let value = match ty.physical_type() {
                    _ if row % 7 == 3 => Value::null(ty.clone()),
                    PhysicalType::Varchar if row % 2 == 0 => Value::varchar(format!("a string not inlined, {row}")),
                    PhysicalType::Varchar => Value::varchar(format!("{row}")),
                    PhysicalType::Bool => Value::boolean(row % 3 == 0),
                    PhysicalType::Int16 => Value::smallint(row as i16),
                    PhysicalType::Int32 => Value::integer(row as i32),
                    PhysicalType::Int64 => Value::bigint(row as i64),
                    _ => Value::hugeint(row as i128),
                };
                flat.set_value(row, &value).unwrap();
            }
            let mut dictionary = flat.clone();
            dictionary.slice(&SelectionVector::from_vec((0..40).rev().collect()), 40);
            let mut constant = flat.clone();
            constant.slice(&SelectionVector::from_vec(vec![5; 40]), 40);
            for strings in [StringCopy::Deep, StringCopy::Reference] {
                let mut appended = Vector::with_room(ty.clone(), 64);
                let mut copied = Vector::new(ty.clone(), 128);
                let mut rows = 0;
                let mut before: Option<(Vector, usize)> = None;
                for (source, start, count) in [
                    (&flat, 0, 3),
                    (&dictionary, 1, 5),
                    (&constant, 0, 2),
                    (&flat, 10, 30),
                    (&dictionary, 0, 40),
                    (&flat, 2, 9),
                ] {
                    appended.copy_range_from(source, start, count, rows, strings);
                    copied.copy_range_from(source, start, count, rows, strings);
                    rows += count;
                    if let Some((clone, rows)) = &before {
                        for row in 0..*rows {
                            assert_eq!(clone.get_value(row), copied.get_value(row), "{ty} clone, row {row}");
                        }
                    }
                    for row in 0..rows {
                        assert_eq!(appended.get_value(row), copied.get_value(row), "{ty} row {row}");
                    }
                    before = (rows == 40).then(|| (appended.clone(), rows));
                }
            }
        }
    }

    /// Strings scattered from flat, dictionary and constant vectors are read after their sources are gone, a NULL takes the
    /// place of a string and a string that of a NULL, and rows that are not named stay as they are.
    #[test]
    fn scattered_strings_outlive_their_source() {
        let text = |i: usize| match i % 5 {
            0 => Value::null(LogicalType::VARCHAR),
            1 | 2 => Value::varchar(format!("short {i}")),
            _ => Value::varchar(format!("a string too long to be inlined {i}")),
        };
        let rows: Vec<u32> = (0..70).rev().filter(|row| row % 3 != 1).collect();
        for kind in ["flat", "dictionary", "dictionary of a dictionary", "constant", "NULL"] {
            let mut target = Vector::new(LogicalType::VARCHAR, 70);
            let mut expected: Vec<Value> = (0..70).map(|i| text(i + 100)).collect();
            for (row, value) in expected.iter().enumerate() {
                target.set_value(row, value).unwrap();
            }
            let before = target.clone();
            {
                let mut source = Vector::new(LogicalType::VARCHAR, 70);
                for i in 0..70 {
                    source.set_value(i, &text(i)).unwrap();
                }
                let reversed = SelectionVector::from_vec((0..70).rev().collect());
                match kind {
                    "flat" => {}
                    "dictionary" => source.slice(&reversed, 70),
                    "dictionary of a dictionary" => {
                        source.slice(&reversed, 70);
                        source.slice(&SelectionVector::from_vec((0..70).map(|i| i / 2).collect()), 70);
                    }
                    "constant" => source = Vector::constant(&text(4)),
                    _ => source = Vector::constant_null(LogicalType::VARCHAR),
                }
                for (i, &row) in rows.iter().enumerate() {
                    expected[row as usize] = source.get_value(i);
                }
                target.scatter_strs(&source, &rows);
            }
            for (row, expected) in expected.iter().enumerate() {
                assert_eq!(target.get_value(row), *expected, "{kind}, row {row}");
                assert_eq!(before.get_value(row), text(row + 100), "{kind}, the clone, row {row}");
            }
        }
    }

    /// Strings copied deep are read after their source is gone, the inlined and the long, through a selection and
    /// next to NULLs, and rows of the target that were NULL take what is copied over them.
    #[test]
    fn deep_copies_outlive_their_source() {
        let text = |i: usize| match i % 3 {
            0 => format!("short {i}"),
            _ => format!("a string too long to be inlined {i}"),
        };
        let mut target = Vector::new(LogicalType::VARCHAR, 8);
        target.set_null(6, true);
        {
            let mut source = Vector::new(LogicalType::VARCHAR, 10);
            for i in 0..10 {
                source.set_value(i, &Value::varchar(text(i))).unwrap();
            }
            source.set_null(4, true);
            let sel = SelectionVector::from_vec(vec![9, 4, 0, 1, 1]);
            target.copy_from(&source, &sel, 5, 3, StringCopy::Deep);
            source.slice(&sel, 5);
            target.copy_range_from(&source, 2, 3, 0, StringCopy::Deep);
        }
        let expected = [Some(0), Some(1), Some(1), Some(9), None, Some(0), Some(1), Some(1)];
        for (row, expected) in expected.into_iter().enumerate() {
            match expected {
                Some(i) => assert_eq!(target.get_value(row), Value::varchar(text(i)), "row {row}"),
                None => assert!(!target.is_valid(row)),
            }
        }
    }
}
