use super::*;
use crate::types::LogicalTypeId;

fn ints(values: &[Option<i32>]) -> Vector {
    let mut v = Vector::new(LogicalType::INTEGER, values.len());
    for (i, x) in values.iter().enumerate() {
        match x {
            Some(x) => v.set_value(i, &Value::integer(*x)).unwrap(),
            None => v.set_null(i, true),
        }
    }
    v
}

fn collect(v: &Vector, count: usize) -> Vec<Value> {
    (0..count).map(|i| v.get_value(i)).collect()
}

#[test]
fn flat_values_and_nulls() {
    let v = ints(&[Some(1), None, Some(3)]);
    assert_eq!(v.vector_type(), VectorType::Flat);
    assert_eq!(v.data::<i32>()[..3], [1, 0, 3]);
    assert!(!v.is_valid(1));
    assert_eq!(
        collect(&v, 3),
        [Value::integer(1), Value::null(LogicalType::INTEGER), Value::integer(3)]
    );
}

#[test]
fn clones_are_copy_on_write() {
    let a = ints(&[Some(1), Some(2)]);
    let mut b = a.clone();
    b.data_mut::<i32>()[0] = 10;
    b.set_null(1, true);
    assert_eq!(a.data::<i32>()[..2], [1, 2]);
    assert!(a.is_valid(1));
    assert_eq!(b.data::<i32>()[0], 10);
}

#[test]
fn constant_vectors() {
    let c = Vector::constant(&Value::bigint(7));
    assert_eq!(c.vector_type(), VectorType::Constant);
    assert_eq!(c.get_value(1000), Value::bigint(7));
    let n = Vector::constant_null(LogicalType::VARCHAR);
    assert!(n.is_constant_null());
    let mut flat = c.clone();
    flat.flatten(4);
    assert_eq!(flat.vector_type(), VectorType::Flat);
    assert_eq!(flat.data::<i64>()[..4], [7, 7, 7, 7]);
    let mut null_flat = n;
    null_flat.flatten(3);
    assert_eq!(null_flat.validity().count_valid(3), 0);
}

#[test]
fn sequence_vectors() {
    let s = Vector::sequence(LogicalType::BIGINT, 10, 5).unwrap();
    assert_eq!(s.get_value(3), Value::bigint(25));
    let unified = s.to_unified(4);
    assert_eq!(unified.data::<i64>()[unified.sel.get(2)], 20);
    assert!(Vector::sequence(LogicalType::VARCHAR, 0, 1).is_err());
}

#[test]
fn dictionary_slicing_and_flatten() {
    let mut v = ints(&[Some(10), None, Some(30), Some(40)]);
    v.slice(&SelectionVector::from_vec(vec![3, 1, 0]), 3);
    assert_eq!(v.vector_type(), VectorType::Dictionary);
    assert_eq!(
        collect(&v, 3),
        [
            Value::integer(40),
            Value::null(LogicalType::INTEGER),
            Value::integer(10)
        ]
    );
    // Slicing a dictionary composes selections instead of nesting.
    v.slice(&SelectionVector::from_vec(vec![2, 2]), 2);
    assert_eq!(collect(&v, 2), [Value::integer(10), Value::integer(10)]);
    let unified = v.to_unified(2);
    assert_eq!(unified.data::<i32>()[unified.sel.get(1)], 10);
    v.flatten(2);
    assert_eq!(v.vector_type(), VectorType::Flat);
    assert_eq!(v.data::<i32>()[..2], [10, 10]);
}

#[test]
fn strings_survive_slicing_and_flatten() {
    let long = "a string that is definitely not inlined";
    let mut v = Vector::new(LogicalType::VARCHAR, 3);
    v.set_value(0, &Value::varchar("short")).unwrap();
    v.set_value(1, &Value::varchar(long)).unwrap();
    v.set_null(2, true);
    let mut d = v.clone();
    drop(v);
    d.slice(&SelectionVector::from_vec(vec![1, 2, 0]), 3);
    d.flatten(3);
    assert_eq!(d.str_at(0), Some(long.as_bytes()));
    assert_eq!(d.str_at(1), None);
    assert_eq!(d.str_at(2), Some(&b"short"[..]));
    assert_eq!(d.get_value(0), Value::varchar(long));
    let unified = d.to_unified(3);
    drop(d);
    assert_eq!(unified.str_at(0), long.as_bytes());
}

#[test]
#[should_panic(expected = "use set_str")]
fn raw_string_writes_are_rejected() {
    let mut v = Vector::new(LogicalType::VARCHAR, 1);
    let _ = v.data_mut::<StringT>();
}

#[test]
fn keep_strings_alive_across_vectors() {
    let long = "another string that does not fit inline";
    let mut source = Vector::new(LogicalType::VARCHAR, 1);
    source.set_str(0, long.as_bytes());
    let s = source.data::<StringT>()[0];
    let mut target = Vector::new(LogicalType::VARCHAR, 1);
    target.keep_strings_alive(&source);
    // SAFETY: `source`'s buffer is registered with `target`.
    unsafe { target.string_data_mut()[0] = s };
    drop(source);
    assert_eq!(target.str_at(0), Some(long.as_bytes()));
}

#[test]
fn nested_values_round_trip() {
    let list_ty = LogicalType::list(LogicalType::INTEGER);
    let list = Value::list(
        LogicalType::INTEGER,
        vec![Value::integer(1), Value::null(LogicalType::INTEGER)],
    )
    .unwrap();
    let empty = Value::list(LogicalType::INTEGER, vec![]).unwrap();
    let mut v = Vector::new(list_ty.clone(), 3);
    v.set_value(0, &list).unwrap();
    v.set_value(1, &Value::null(list_ty)).unwrap();
    v.set_value(2, &empty).unwrap();
    assert_eq!(v.list_size(), 2);
    assert_eq!(v.get_value(0), list);
    assert!(v.get_value(1).is_null());
    assert_eq!(v.get_value(2), empty);

    let s = Value::struct_value(vec![("a".into(), Value::integer(1)), ("b".into(), Value::varchar("x"))]);
    let mut sv = Vector::new(s.logical_type().clone(), 2);
    sv.set_value(1, &s).unwrap();
    sv.set_value(0, &Value::null(s.logical_type().clone())).unwrap();
    assert_eq!(sv.get_value(1), s);
    assert!(sv.get_value(0).is_null());
    assert!(!sv.struct_children()[0].is_valid(0), "NULL structs null their children");

    let arr_ty = LogicalType::array(LogicalType::DOUBLE, 2);
    let arr = Value::new(
        arr_ty.clone(),
        ValueData::List(vec![Value::double(1.5), Value::double(2.5)]),
    )
    .unwrap();
    let mut av = Vector::new(arr_ty, 2);
    av.set_value(1, &arr).unwrap();
    assert_eq!(av.get_value(1), arr);
}

#[test]
fn nested_dictionary_flatten() {
    let s = Value::struct_value(vec![("a".into(), Value::integer(1))]);
    let s2 = Value::struct_value(vec![("a".into(), Value::integer(2))]);
    let mut sv = Vector::new(s.logical_type().clone(), 2);
    sv.set_value(0, &s).unwrap();
    sv.set_value(1, &s2).unwrap();
    sv.slice(&SelectionVector::from_vec(vec![1, 1, 0]), 3);
    sv.flatten(3);
    assert_eq!(collect(&sv, 3), [s2.clone(), s2, s.clone()]);

    let mut c = Vector::constant(&s);
    c.flatten(2);
    assert_eq!(collect(&c, 2), [s.clone(), s]);

    let arr_ty = LogicalType::array(LogicalType::INTEGER, 2);
    let a = Value::new(
        arr_ty.clone(),
        ValueData::List(vec![Value::integer(1), Value::integer(2)]),
    )
    .unwrap();
    let b = Value::new(
        arr_ty.clone(),
        ValueData::List(vec![Value::integer(3), Value::integer(4)]),
    )
    .unwrap();
    let mut av = Vector::new(arr_ty, 2);
    av.set_value(0, &a).unwrap();
    av.set_value(1, &b).unwrap();
    av.slice(&SelectionVector::from_vec(vec![1, 0]), 2);
    av.flatten(2);
    assert_eq!(collect(&av, 2), [b, a]);
}

#[test]
fn set_value_checks_types() {
    let mut v = Vector::new(LogicalType::INTEGER, 1);
    assert!(v.set_value(0, &Value::bigint(1)).is_err());
    let mut d = Vector::new(LogicalType::decimal(10, 2), 1);
    d.set_value(0, &Value::decimal(12345, 10, 2).unwrap()).unwrap();
    assert_eq!(d.get_value(0).try_to_string().unwrap(), "123.45");
    assert_eq!(d.logical_type().id(), LogicalTypeId::Decimal);
}

#[test]
fn data_chunk_rows() {
    let mut chunk = DataChunk::with_capacity(&[LogicalType::INTEGER, LogicalType::VARCHAR], 4);
    chunk.append_row(&[Value::integer(1), Value::varchar("a")]).unwrap();
    chunk
        .append_row(&[Value::null(LogicalType::INTEGER), Value::varchar("b")])
        .unwrap();
    assert_eq!(chunk.len(), 2);
    assert_eq!(chunk.to_string(), "Chunk - [2 Columns, 2 Rows]\n1\ta\nNULL\tb\n");
    chunk.slice(&SelectionVector::from_vec(vec![1]), 1);
    assert_eq!(chunk.get_value(1, 0), Value::varchar("b"));
    chunk.flatten();
    assert_eq!(chunk.column(1).vector_type(), VectorType::Flat);
    chunk.reset();
    assert!(chunk.is_empty());
}

#[test]
fn prepare_flat_reuses_unshared_buffers() {
    let mut v = ints(&[Some(1), None]);
    v.prepare_flat(2);
    assert!(v.validity().all_valid());
    let shared = v.clone();
    v.prepare_flat(2);
    v.data_mut::<i32>()[0] = 99;
    assert_eq!(shared.data::<i32>()[0], 1);
}

mod copy_props {
    use super::*;
    use proptest::prelude::*;

    fn strings(values: &[Option<String>]) -> Vector {
        let mut v = Vector::new(LogicalType::VARCHAR, values.len().max(1));
        for (i, x) in values.iter().enumerate() {
            match x {
                Some(s) => v.set_value(i, &Value::varchar(s.clone())).unwrap(),
                None => v.set_null(i, true),
            }
        }
        v
    }

    proptest! {
        #[test]
        fn copy_from_matches_row_by_row(
            values in prop::collection::vec(prop::option::of("[a-z]{0,20}"), 1..200),
            picks in prop::collection::vec(any::<prop::sample::Index>(), 0..200),
            as_dictionary in any::<bool>(),
            deep in any::<bool>(),
            target_offset in 0usize..50,
        ) {
            let mut source = strings(&values);
            if as_dictionary {
                let n = values.len();
                source.slice(&SelectionVector::from_vec((0..n as u32).rev().collect()), n);
            }
            let logical = |i: usize| if as_dictionary { values.len() - 1 - i } else { i };
            let sel: Vec<u32> = picks.iter().map(|p| p.index(values.len()) as u32).collect();
            let mut target = Vector::new(LogicalType::VARCHAR, 1);
            let mode = if deep { StringCopy::Deep } else { StringCopy::Reference };
            target.copy_from(&source, &SelectionVector::from_vec(sel.clone()), sel.len(), target_offset, mode);
            drop(source);
            for (i, &s) in sel.iter().enumerate() {
                let expected = values[logical(s as usize)].clone();
                let actual = target.get_value(target_offset + i);
                prop_assert_eq!(actual, expected.map_or(Value::null(LogicalType::VARCHAR), Value::varchar));
            }
        }
    }

    /// A deep copy over rows that already hold strings or NULLs: the rows copied are the source's, NULLs where it has
    /// them and its strings (short and long) where it has values, and the rows around them stay as they were.
    #[test]
    fn deep_copy_over_rows_with_values_and_nulls() {
        let long = |i: usize| format!("a string long enough not to be inlined {i}");
        let first: Vec<Option<String>> = (0..10)
            .map(|i| (i % 3 != 0).then(|| if i % 2 == 0 { long(i) } else { format!("s{i}") }))
            .collect();
        let second: Vec<Option<String>> = (0..6)
            .map(|i| (i % 3 == 0).then(|| if i % 2 == 0 { format!("t{i}") } else { long(100 + i) }))
            .collect();
        let mut target = Vector::new(LogicalType::VARCHAR, 1);
        target.copy_from(&strings(&first), &SelectionVector::Identity, 10, 0, StringCopy::Deep);
        let source = strings(&second);
        target.copy_from(
            &source,
            &SelectionVector::from_vec(vec![5, 0, 3, 2, 1]),
            5,
            3,
            StringCopy::Deep,
        );
        drop(source);
        let mut want = first.clone();
        for (i, &row) in [5, 0, 3, 2, 1].iter().enumerate() {
            want[3 + i] = second[row].clone();
        }
        let got: Vec<Option<String>> = (0..10)
            .map(|row| {
                target
                    .is_valid(row)
                    .then(|| target.get_value(row).try_to_string().unwrap())
            })
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn copies_lists_by_appending_children() {
        let ty = LogicalType::list(LogicalType::INTEGER);
        let a = Value::list(LogicalType::INTEGER, vec![Value::integer(1), Value::integer(2)]).unwrap();
        let b = Value::list(LogicalType::INTEGER, vec![Value::integer(3)]).unwrap();
        let mut source = Vector::new(ty.clone(), 2);
        source.set_value(0, &a).unwrap();
        source.set_value(1, &b).unwrap();
        let mut target = Vector::new(ty, 1);
        target.copy_from(
            &source,
            &SelectionVector::from_vec(vec![1, 0, 1]),
            3,
            0,
            StringCopy::Deep,
        );
        target.copy_from(&source, &SelectionVector::Identity, 2, 3, StringCopy::Deep);
        assert_eq!(collect(&target, 5), [b.clone(), a.clone(), b.clone(), a, b]);
        assert_eq!(target.list_size(), 1 + 2 + 1 + 2 + 1);
    }

    /// A range of a source that is not flat is its rows through the selection: a dictionary, a range of one, a
    /// constant, with NULLs and without.
    #[test]
    fn copies_ranges_of_sliced_sources() {
        let values = |nulls: bool| {
            let mut source = Vector::new(LogicalType::BIGINT, 40);
            source.prepare_flat(40);
            for row in 0..40 {
                let value = match nulls && row % 7 == 3 {
                    true => Value::null(LogicalType::BIGINT),
                    false => Value::bigint(row as i64 * 10),
                };
                source.set_value(row, &value).unwrap();
            }
            source
        };
        for nulls in [false, true] {
            let rows: Vec<u32> = (0..30).map(|i| (i * 11 + 3) % 40).collect();
            let mut sliced = values(nulls);
            sliced.slice(&SelectionVector::from_vec(rows), 30);
            let constant = Vector::constant(&Value::bigint(7));
            for (source, rows) in [(sliced.clone(), 30), (sliced.range(4, 20), 20), (constant, 30)] {
                for (start, count, offset) in [(0, rows, 0), (5, 9, 2), (rows - 1, 1, 50)] {
                    let mut target = Vector::new(LogicalType::BIGINT, 4);
                    target.copy_range_from(&source, start, count, offset, StringCopy::Deep);
                    let expected: Vec<Value> = (start..start + count).map(|row| source.get_value(row)).collect();
                    let copied: Vec<Value> = (offset..offset + count).map(|row| target.get_value(row)).collect();
                    assert_eq!(
                        copied,
                        expected,
                        "rows {start}..{} to {offset}, NULLs {nulls}",
                        start + count
                    );
                }
            }
        }
    }
}

/// Strings written from the array they are given: inlined up to 12 bytes, in the string buffer past that, NULL where
/// there is none, each read back as written.
#[test]
fn short_strings_are_written_inlined_or_into_the_buffer() {
    let lengths = [0usize, 1, 7, 12, 13, 16];
    let rows = lengths.len() + 1;
    let mut v = Vector::new(LogicalType::VARCHAR, rows);
    v.prepare_flat(rows);
    v.write_short_strs(rows, |row, bytes: &mut [u8; 16]| {
        let length = *lengths.get(row)?;
        for (i, byte) in bytes[..length].iter_mut().enumerate() {
            *byte = b'a' + (row + i) as u8;
        }
        Some(length)
    });
    let format = v.to_unified(rows);
    for (row, &length) in lengths.iter().enumerate() {
        let expected: Vec<u8> = (0..length).map(|i| b'a' + (row + i) as u8).collect();
        assert_eq!(format.str_at(row), expected.as_slice());
    }
    assert!(!format.is_valid(lengths.len()));
}

/// Strings of one length, over several chunks of the string buffer, with NULLs between them.
#[test]
fn strings_of_one_length_are_written() {
    let text = |row: usize| -> [u8; 36] { std::array::from_fn(|i| b'a' + ((row + i) % 26) as u8) };
    let mut v = Vector::new(LogicalType::VARCHAR, 1000);
    v.prepare_flat(1000);
    v.write_fixed_strs(1000, |row| (row % 7 != 3).then(|| text(row)));
    let format = v.to_unified(1000);
    for row in 0..1000 {
        assert_eq!(format.is_valid(row), row % 7 != 3);
        if format.is_valid(row) {
            assert_eq!(format.str_at(row), text(row));
        }
    }
}

/// Strings in bytes another owner holds, kept alive by the vector and by what shares it, short and long ones.
#[test]
fn shared_string_bytes_outlive_their_first_owner() {
    let bytes: Vec<u8> = b"shortthis string is longer than twelve bytesx".to_vec();
    let ends = [5, 44, 44, 45];
    let mut vector = Vector::new(LogicalType::VARCHAR, ends.len());
    vector.set_strs_shared(Box::new(bytes), &ends);
    let copy = vector.clone();
    drop(vector);
    let values: Vec<String> = (0..ends.len())
        .map(|row| copy.get_value(row).try_to_string().unwrap())
        .collect();
    assert_eq!(values, ["short", "this string is longer than twelve bytes", "", "x"]);
}

/// Strings of every length around the inlined ones, up to the end of their bytes: an inlined one has none of the bytes
/// after it, by which it would differ from the same string made alone.
#[test]
fn strings_of_adopted_bytes_have_only_their_own() {
    for last in 0..=20 {
        let lengths: Vec<usize> = (0..=20).chain([last]).collect();
        let total: usize = lengths.iter().sum();
        let bytes: Vec<u8> = (0..total).map(|i| b'a' + (i % 23) as u8).collect();
        let ends: Vec<usize> = lengths
            .iter()
            .scan(0, |end, length| {
                *end += length;
                Some(*end)
            })
            .collect();
        let mut vector = Vector::new(LogicalType::VARCHAR, ends.len());
        vector.set_strs_owned(bytes.clone(), &ends);
        let format = vector.to_unified(ends.len());
        for (row, (&end, &length)) in ends.iter().zip(&lengths).enumerate() {
            let expected = &bytes[end - length..end];
            assert_eq!(format.str_at(row), expected);
            if length <= StringT::INLINE_LENGTH {
                let found = format.data::<StringT>()[row].inlined_words();
                assert_eq!(found, StringT::inlined(expected).inlined_words());
            }
        }
    }
}

#[test]
fn rows_that_repeat_a_string_share_its_copy() {
    let long = "a string too long to be inlined ".repeat(40);
    let mut source = Vector::new(LogicalType::VARCHAR, 4);
    let values = [Some(long.as_str()), Some("short"), None, Some(&long[1..])];
    for (row, value) in values.iter().enumerate() {
        let value = value.map_or(Value::null(LogicalType::VARCHAR), Value::varchar);
        source.set_value(row, &value).unwrap();
    }
    let rows: Vec<u32> = [0, 3, 1, 2, 0].iter().flat_map(|&row| [row; 100]).collect();
    let sel = SelectionVector::from_vec(rows.clone());
    // into a vector of rows, and to the end of one that grows
    for mut target in [
        Vector::new(LogicalType::VARCHAR, 500),
        Vector::new(LogicalType::VARCHAR, 0),
    ] {
        target.copy_from(&source, &sel, 500, 0, StringCopy::Deep);
        for (at, &row) in rows.iter().enumerate() {
            assert_eq!(
                target.str_at(at),
                values[row as usize].map(str::as_bytes),
                "row {at}, of {row}"
            );
        }
        // three copies of about 1.3 kB, not 300
        assert!(target.string_buffer().allocated() < 100_000);
    }
}

/// `each_str` and `each_str_length` give what `str_at` gives for each row: of a flat vector, of a dictionary whole, sliced and over another
/// one, and of a constant, with NULLs and both inlined and longer strings.
#[test]
fn each_string_is_that_at_its_row() {
    let mut flat = Vector::new(LogicalType::VARCHAR, 6);
    for (row, text) in [
        Some(""),
        Some("short"),
        None,
        Some("a text longer than 12"),
        None,
        Some("twelve bytes"),
    ]
    .iter()
    .enumerate()
    {
        match text {
            Some(text) => flat.set_str(row, text.as_bytes()),
            None => flat.set_null(row, true),
        }
    }
    let mut dictionary = flat.clone();
    dictionary.slice(&SelectionVector::from_vec(vec![3, 3, 2, 0, 5, 1, 4, 3]), 8);
    let mut twice = dictionary.clone();
    twice.slice(&SelectionVector::from_vec(vec![7, 2, 4]), 3);
    let constant = Vector::constant(&Value::varchar("the same text in each row"));
    for (vector, rows) in [
        (&flat, 6),
        (&dictionary, 8),
        (&dictionary, 5),
        (&twice, 3),
        (&constant, 4),
    ] {
        let mut seen = Vec::new();
        vector.each_str(rows, |row, text| seen.push((row, text)));
        let expected: Vec<_> = (0..rows).map(|row| (row, vector.str_at(row))).collect();
        assert_eq!(seen, expected);
        let mut lengths = Vec::new();
        vector.each_str_length((0..rows).rev(), |length| lengths.push(length));
        let expected: Vec<_> = (0..rows).rev().filter_map(|row| vector.str_at(row)).collect();
        assert_eq!(lengths, expected.iter().map(|text| text.len()).collect::<Vec<_>>());
    }
}

/// `constant_row` gives the value at the row, from a flat vector, a dictionary and a constant, of nested types and NULL;
/// the elements of a list are those of the source, not a copy.
#[test]
fn a_constant_of_one_row() {
    let numbers = |from: i32| {
        let items = (from..from + 3).map(Value::integer).collect();
        Value::list(LogicalType::INTEGER, items).unwrap()
    };
    let model = |name: &str, from: i32| {
        Value::struct_value(vec![
            ("name".to_string(), Value::varchar(name)),
            ("weights".to_string(), numbers(from)),
        ])
    };
    let (first, second) = (model("a name longer than 12 bytes", 0), model("short", 10));
    let mut flat = Vector::new(first.logical_type().clone(), 3);
    flat.set_value(0, &first).unwrap();
    flat.set_null(1, true);
    flat.set_value(2, &second).unwrap();
    let mut dictionary = flat.clone();
    dictionary.slice(&SelectionVector::from_vec(vec![2, 0]), 2);
    let constant = Vector::constant(&second);
    for (source, rows) in [(&flat, 3), (&dictionary, 2), (&constant, 4)] {
        for row in 0..rows {
            let one = source.constant_row(row);
            assert_eq!(one.vector_type(), VectorType::Constant);
            assert_eq!(one.get_value(100), source.get_value(row), "row {row}");
        }
    }
    let one = flat.constant_row(2);
    assert_eq!(
        one.struct_children()[1].list_size(),
        flat.struct_children()[1].list_size()
    );
}
