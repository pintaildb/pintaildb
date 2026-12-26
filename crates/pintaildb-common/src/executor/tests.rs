use super::*;
use crate::types::LogicalType;
use crate::value::Value;
use proptest::prelude::*;

fn ints(values: &[Option<i32>]) -> Vector {
    let mut v = Vector::new(LogicalType::INTEGER, values.len().max(1));
    for (i, x) in values.iter().enumerate() {
        match x {
            Some(x) => v.set_value(i, &Value::integer(*x)).unwrap(),
            None => v.set_null(i, true),
        }
    }
    v
}

fn read_ints(v: &Vector, count: usize) -> Vec<Option<i32>> {
    (0..count)
        .map(|i| {
            let value = v.get_value(i);
            value.as_i128().map(|x| x as i32)
        })
        .collect()
}

/// The same logical rows in a chosen representation.
#[derive(Debug, Clone)]
enum Shape {
    Flat,
    /// Rows come from a shuffled base vector through a selection.
    Dictionary,
}

fn shaped(values: &[Option<i32>], shape: &Shape) -> Vector {
    match shape {
        Shape::Flat => ints(values),
        Shape::Dictionary => {
            // Store the values reversed and select them back into order.
            let reversed: Vec<Option<i32>> = values.iter().rev().cloned().collect();
            let mut v = ints(&reversed);
            let n = values.len();
            v.slice(
                &SelectionVector::from_vec((0..n).map(|i| (n - 1 - i) as u32).collect()),
                n,
            );
            v
        }
    }
}

fn shape() -> impl Strategy<Value = Shape> {
    prop_oneof![Just(Shape::Flat), Just(Shape::Dictionary)]
}

proptest! {
    #[test]
    fn unary_matches_row_by_row(values in prop::collection::vec(prop::option::of(any::<i32>()), 1..300), s in shape()) {
        let input = shaped(&values, &s);
        let mut result = Vector::new(LogicalType::BIGINT, 1);
        unary(&input, &mut result, values.len(), |a: i32| i64::from(a) * 2);
        let expected: Vec<Option<i64>> = values.iter().map(|v| v.map(|a| i64::from(a) * 2)).collect();
        let actual: Vec<Option<i64>> = (0..values.len())
            .map(|i| result.get_value(i).as_i128().map(|x| x as i64))
            .collect();
        prop_assert_eq!(actual, expected);
    }

    #[test]
    fn binary_matches_row_by_row(
        pairs in prop::collection::vec((prop::option::of(any::<i32>()), prop::option::of(any::<i32>())), 1..300),
        ls in shape(),
        rs in shape(),
        left_constant in any::<bool>(),
    ) {
        let n = pairs.len();
        let mut lv: Vec<Option<i32>> = pairs.iter().map(|p| p.0).collect();
        let rv: Vec<Option<i32>> = pairs.iter().map(|p| p.1).collect();
        let left = if left_constant {
            lv = vec![lv[0]; n];
            match lv[0] {
                Some(x) => Vector::constant(&Value::integer(x)),
                None => Vector::constant_null(LogicalType::INTEGER),
            }
        } else {
            shaped(&lv, &ls)
        };
        let right = shaped(&rv, &rs);
        let mut result = Vector::new(LogicalType::INTEGER, 1);
        // Overflow produces NULL, exercising the nullable path.
        binary_nullable(&left, &right, &mut result, n, |a: i32, b: i32| a.checked_add(b));
        let expected: Vec<Option<i32>> =
            lv.iter().zip(&rv).map(|(a, b)| a.zip(*b).and_then(|(a, b)| a.checked_add(b))).collect();
        prop_assert_eq!(read_ints(&result, n), expected);
    }

    #[test]
    fn select_matches_filter(values in prop::collection::vec(prop::option::of(-100i32..100), 0..300), s in shape()) {
        let input = shaped(&values, &s);
        let (sel, n) = select(&input, values.len(), |a: i32| a > 0);
        let expected: Vec<usize> = values.iter().enumerate().filter(|(_, v)| v.is_some_and(|x| x > 0)).map(|(i, _)| i).collect();
        prop_assert_eq!((0..n).map(|i| sel.get(i)).collect::<Vec<_>>(), expected);
    }
}

#[test]
fn constant_inputs_give_constant_results() {
    let c = Vector::constant(&Value::integer(20));
    let mut result = Vector::new(LogicalType::INTEGER, 1);
    unary(&c, &mut result, 1000, |a: i32| a + 1);
    assert_eq!(result.vector_type(), VectorType::Constant);
    assert_eq!(result.get_value(999), Value::integer(21));

    binary(&c, &c, &mut result, 1000, |a: i32, b: i32| a * b);
    assert_eq!(result.vector_type(), VectorType::Constant);
    assert_eq!(result.get_value(0), Value::integer(400));

    let null = Vector::constant_null(LogicalType::INTEGER);
    let flat = ints(&[Some(1), Some(2)]);
    binary(&flat, &null, &mut result, 2, |a: i32, b: i32| a + b);
    assert!(result.is_constant_null());
}

#[test]
fn sequence_inputs() {
    let s = Vector::sequence(LogicalType::INTEGER, 5, 2).unwrap();
    let mut result = Vector::new(LogicalType::INTEGER, 1);
    unary(&s, &mut result, 4, |a: i32| a * 10);
    assert_eq!(read_ints(&result, 4), [Some(50), Some(70), Some(90), Some(110)]);
}

#[test]
fn fallible_stops_at_first_error() {
    let input = ints(&[Some(1), Some(0), Some(2)]);
    let mut result = Vector::new(LogicalType::INTEGER, 1);
    let err = unary_fallible(&input, &mut result, 3, |a: i32| {
        if a == 0 {
            Err(crate::Error::new(crate::ErrorKind::DivideByZero, "division by zero"))
        } else {
            Ok(Some(10 / a))
        }
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "Divide by Zero Error: division by zero");
}

#[test]
fn null_rows_skip_the_function() {
    // 200 rows with NULLs spread over several 64-row validity entries, including one entry
    // that is entirely NULL.
    let values: Vec<Option<i32>> = (0..200)
        .map(|i| {
            if (64..128).contains(&i) || i % 7 == 0 {
                None
            } else {
                Some(i)
            }
        })
        .collect();
    let input = ints(&values);
    let mut calls = 0;
    let mut result = Vector::new(LogicalType::INTEGER, 1);
    unary(&input, &mut result, 200, |a: i32| {
        calls += 1;
        a
    });
    assert_eq!(calls, values.iter().filter(|v| v.is_some()).count());
    assert_eq!(read_ints(&result, 200), values);
}

#[test]
fn string_executors() {
    let long = "a long string that will not be inlined";
    let mut input = Vector::new(LogicalType::VARCHAR, 3);
    input.set_value(0, &Value::varchar("abc")).unwrap();
    input.set_null(1, true);
    input.set_value(2, &Value::varchar(long)).unwrap();

    let mut lengths = Vector::new(LogicalType::BIGINT, 1);
    unary_str(&input, &mut lengths, 3, |s| s.len() as i64);
    assert_eq!(lengths.get_value(0), Value::bigint(3));
    assert!(lengths.get_value(1).is_null());
    assert_eq!(lengths.get_value(2), Value::bigint(long.len() as i64));

    let mut upper = Vector::new(LogicalType::VARCHAR, 1);
    unary_str_to_str(&input, &mut upper, 3, |s, out| {
        out.extend(s.iter().map(u8::to_ascii_uppercase))
    });
    drop(input);
    assert_eq!(upper.get_value(2), Value::varchar(long.to_uppercase()));
    assert!(upper.get_value(1).is_null());

    let ints_in = ints(&[Some(-5), None]);
    let mut text = Vector::new(LogicalType::VARCHAR, 1);
    unary_to_str(&ints_in, &mut text, 2, |a: i32, out| out.extend(a.to_string().bytes()));
    assert_eq!(text.get_value(0), Value::varchar("-5"));
    assert!(text.get_value(1).is_null());

    let c = Vector::constant(&Value::varchar("abc"));
    let mut eq = Vector::new(LogicalType::BOOLEAN, 1);
    binary_str(&upper, &c, &mut eq, 3, |a, b| a.eq_ignore_ascii_case(b));
    assert_eq!(eq.get_value(0), Value::boolean(true));
    assert!(eq.get_value(1).is_null());
    assert_eq!(eq.get_value(2), Value::boolean(false));
}

#[test]
fn binary_str_fallible_skips_nulls_and_stops_at_an_error() {
    let mut left = Vector::new(LogicalType::VARCHAR, 3);
    left.set_value(0, &Value::varchar("abc")).unwrap();
    left.set_null(1, true);
    left.set_value(2, &Value::varchar("a long string that will not be inlined"))
        .unwrap();
    let right = Vector::constant(&Value::varchar("xy"));
    let mut lengths = Vector::new(LogicalType::BIGINT, 1);
    binary_str_fallible(&left, &right, &mut lengths, 3, |a, b| Ok((a.len() + b.len()) as i64)).unwrap();
    assert_eq!(lengths.get_value(0), Value::bigint(5));
    assert!(lengths.get_value(1).is_null());
    assert_eq!(lengths.get_value(2), Value::bigint(40));

    let mut calls = 0;
    let err = binary_str_fallible::<i64>(&left, &right, &mut lengths, 3, |_, _| {
        calls += 1;
        Err(crate::Error::new(crate::ErrorKind::Interrupt, "Interrupted!"))
    })
    .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(err.kind, crate::ErrorKind::Interrupt);

    let mut constant = Vector::new(LogicalType::BIGINT, 1);
    binary_str_fallible(&right, &right, &mut constant, 3, |a, b| Ok((a.len() * b.len()) as i64)).unwrap();
    assert_eq!(constant.vector_type(), VectorType::Constant);
    assert_eq!(constant.get_value(0), Value::bigint(4));
}

/// `unary_pure` of a dictionary vector, with fewer entries than rows and with more: each row gets `f` of its value,
/// and a NULL entry stays NULL.
#[test]
fn unary_pure_of_small_and_large_dictionaries() {
    for entries in [3usize, 5000] {
        let values: Vec<Option<i32>> = (0..entries).map(|i| (i % 7 != 3).then_some(i as i32)).collect();
        let rows = 2048usize;
        let selection: Vec<u32> = (0..rows).map(|row| ((row * 31) % entries.min(rows)) as u32).collect();
        let mut input = ints(&values);
        input.slice(&SelectionVector::from_vec(selection.clone()), rows);
        let mut result = Vector::new(LogicalType::INTEGER, rows);
        unary_pure::<i32, i32>(&input, &mut result, rows, |x| x * 2 + 1);
        let expected: Vec<Option<i32>> = selection
            .iter()
            .map(|&entry| values[entry as usize].map(|x| x * 2 + 1))
            .collect();
        assert_eq!(read_ints(&result, rows), expected, "{entries} entries");
    }
}

/// `unary_short_str` gives what `unary_str` gives: the inlined strings from their words and length, the others from
/// their bytes, NULLs as NULLs, and a dictionary's entries once each.
#[test]
fn short_strings_from_their_words_match_their_bytes() {
    let strings: Vec<Option<&[u8]>> = vec![
        Some(b""),
        Some(b"a"),
        Some(b"Brand#45"),
        Some(b"twelve bytes"),
        None,
        Some(b"thirteen byte"),
        Some(b"a string longer than any inlined one"),
    ];
    let mut input = Vector::new(LogicalType::VARCHAR, strings.len());
    for (i, string) in strings.iter().enumerate() {
        match string {
            Some(bytes) => input.set_str(i, bytes),
            None => input.set_null(i, true),
        }
    }
    // a value that depends on every byte and the length, the same from either side
    let of_bytes = |bytes: &[u8]| -> u64 {
        bytes.iter().fold(bytes.len() as u64, |h, &b| {
            h.wrapping_mul(31).wrapping_add(u64::from(b))
        })
    };
    let of_words = |low: u64, high: u32, length: usize| -> u64 {
        let mut bytes = [0u8; 12];
        bytes[..8].copy_from_slice(&low.to_le_bytes());
        bytes[8..].copy_from_slice(&high.to_le_bytes());
        assert!(bytes[length..].iter().all(|&b| b == 0), "zero past the length");
        of_bytes(&bytes[..length])
    };
    let count = strings.len();
    let (mut want, mut got) = (
        Vector::new(LogicalType::UBIGINT, count),
        Vector::new(LogicalType::UBIGINT, count),
    );
    unary_str::<u64>(&input, &mut want, count, of_bytes);
    unary_short_str::<u64>(&input, &mut got, count, of_words, of_bytes);
    for (row, string) in strings.iter().enumerate() {
        assert_eq!(got.is_valid(row), string.is_some(), "row {row}");
        if string.is_some() {
            assert_eq!(got.data::<u64>()[row], want.data::<u64>()[row], "row {row}");
        }
    }

    // a dictionary of the strings, each entry read many times
    let rows = 64;
    let mut dictionary = input.clone();
    let indices: Vec<u32> = (0..rows).map(|row| (row * 5 % count) as u32).collect();
    dictionary.slice(&SelectionVector::from_vec(indices.clone()), rows);
    let mut got = Vector::new(LogicalType::UBIGINT, rows);
    unary_short_str::<u64>(&dictionary, &mut got, rows, of_words, of_bytes);
    for (row, &index) in indices.iter().enumerate() {
        let index = index as usize;
        assert_eq!(got.is_valid(row), strings[index].is_some(), "row {row}");
        if strings[index].is_some() {
            assert_eq!(got.get_value(row), want.get_value(index), "row {row}");
        }
    }
}

#[test]
fn strings_equal_to_a_constant_as_their_bytes_are() {
    let strings: Vec<Option<&[u8]>> = vec![
        Some(b""),
        Some(b"1"),
        Some(b"1-URGENT"),
        Some(b"1-URGENTX"),
        Some(b"2-HIGH"),
        None,
        Some(b"twelve bytes"),
        Some(b"twelve byte!"),
        Some(b"thirteen byte"),
        Some(b"thirteen bytf"),
        Some(b"a string longer than any inlined one"),
        Some(b"a string longer than any inlined two"),
    ];
    let count = strings.len();
    let mut input = Vector::new(LogicalType::VARCHAR, count);
    for (i, string) in strings.iter().enumerate() {
        match string {
            Some(bytes) => input.set_str(i, bytes),
            None => input.set_null(i, true),
        }
    }
    let constants: [&[u8]; 6] = [
        b"",
        b"1-URGENT",
        b"twelve bytes",
        b"thirteen byte",
        b"a string longer than any inlined one",
        b"absent and longer than twelve",
    ];
    for constant in constants {
        for equal in [true, false] {
            let mut got = Vector::new(LogicalType::BOOLEAN, count);
            equals_str(&input, constant, &mut got, count, equal);
            for (row, string) in strings.iter().enumerate() {
                assert_eq!(got.is_valid(row), string.is_some(), "row {row}");
                if let Some(bytes) = string {
                    assert_eq!(
                        got.data::<bool>()[row],
                        (*bytes == constant) == equal,
                        "row {row} {constant:?}"
                    );
                }
            }
        }
    }
    // through a selection: the rows backwards
    let mut reversed = input.clone();
    reversed.slice(&SelectionVector::from_vec((0..count as u32).rev().collect()), count);
    let mut got = Vector::new(LogicalType::BOOLEAN, count);
    equals_str(&reversed, b"1-URGENT", &mut got, count, true);
    let hits: Vec<usize> = (0..count)
        .filter(|&row| got.is_valid(row) && got.data::<bool>()[row])
        .collect();
    assert_eq!(hits, vec![count - 1 - 2]);
}

/// `order_str` gives what comparing the bytes does, around the four bytes it looks at first, with zero bytes and NULL.
#[test]
fn strings_ordered_to_a_constant_as_their_bytes_are() {
    let texts: [&[u8]; 16] = [
        b"",
        b"\0",
        b"\0\0\0\0",
        b"\0\0\0\0\0",
        b"5",
        b"5\0",
        b"5\0\0\0",
        b"49999",
        b"50",
        b"abc",
        b"abcd",
        b"abcde",
        b"abcd\xff",
        b"abcd, longer than inlined",
        b"abcd, longer than inlined!",
        b"\xff\xfe",
    ];
    let count = texts.len() + 1;
    let mut input = Vector::new(LogicalType::BLOB, count);
    for (row, text) in texts.iter().enumerate() {
        input.set_str(row, text);
    }
    input.set_null(texts.len(), true);
    let orders = [Ordering::Less, Ordering::Equal, Ordering::Greater];
    for constant in texts {
        for kept in 0..8usize {
            let keep = |order: Ordering| {
                orders
                    .iter()
                    .enumerate()
                    .any(|(i, &o)| o == order && kept >> i & 1 == 1)
            };
            let mut got = Vector::new(LogicalType::BOOLEAN, count);
            order_str(&input, constant, &mut got, count, keep);
            for (row, text) in texts.iter().enumerate() {
                assert!(got.is_valid(row));
                assert_eq!(
                    got.data::<bool>()[row],
                    keep(text.cmp(&constant)),
                    "{text:?} {constant:?} {kept}"
                );
            }
            assert!(!got.is_valid(texts.len()));
        }
    }
}

/// Strings of a length known before: inlined, made in the array, made in the buffer, each after a longer one, and NULL.
#[test]
fn strings_of_a_known_length() {
    let lengths = [40, 33, 32, 13, 12, 5, 0, 100, 1];
    let count = lengths.len() + 1;
    let mut input = Vector::new(LogicalType::VARCHAR, count);
    for (row, &length) in lengths.iter().enumerate() {
        input.set_str(row, &vec![b'a' + row as u8; length]);
    }
    input.set_null(lengths.len(), true);
    let mut got = Vector::new(LogicalType::VARCHAR, count);
    unary_str_to_sized_str(
        &input,
        &mut got,
        count,
        |length| length,
        |bytes, _| bytes,
        |text, out| out.copy_from_slice(text),
    );
    // half of each: some long ones give a short one
    let mut half = Vector::new(LogicalType::VARCHAR, count);
    unary_str_to_sized_str(
        &input,
        &mut half,
        count,
        |length| length / 2,
        |bytes, length| bytes & ((1 << (8 * (length / 2))) - 1),
        |text, out| out.copy_from_slice(&text[..out.len()]),
    );
    for (row, length) in lengths.iter().enumerate() {
        assert_eq!(
            half.get_value(row),
            Value::varchar("abcdefghi"[row..=row].repeat(length / 2))
        );
    }
    for row in 0..count {
        assert_eq!(got.get_value(row), input.get_value(row));
    }
}

/// Each copy of `fill_binary` the processor runs, not only the one `binary_simple` picks: 64-bit products (DECIMAL),
/// 128-bit ones and `i32` sums, with rows on either side or both, into a new vector and into one that has values.
#[cfg(all(target_arch = "x86_64", not(miri)))]
#[test]
fn fill_binary_copies_agree() {
    fn check<T: NativeType + PartialEq + std::fmt::Debug>(ty: LogicalType, values: &[T], f: impl Fn(T, T) -> T) {
        let n = values.len();
        let b: Vec<T> = values.iter().rev().copied().collect();
        let operands = [
            (Operand::Rows(values), Operand::Rows(&b[..])),
            (Operand::Rows(values), Operand::Same(b[0])),
            (Operand::Same(values[0]), Operand::Rows(&b[..])),
        ];
        for (x, y) in operands {
            let at = |operand: Operand<'_, T>, row: usize| match operand {
                Operand::Rows(rows) => rows[row],
                Operand::Same(value) => value,
            };
            let expected: Vec<T> = (0..n).map(|row| f(at(x, row), at(y, row))).collect();
            let new = Vector::new(ty.clone(), n);
            let mut written = new.clone();
            written.data_mut::<T>().fill(values[0]);
            for target in [new, written] {
                let mut out = target.clone();
                fill_binary(&mut out, n, x, y, &f);
                assert_eq!(out.data::<T>(), expected);
                if crate::simd::has_x86_64_v3() {
                    let mut out = target;
                    // SAFETY: the processor has x86-64-v3.
                    unsafe { fill_binary_v3(&mut out, n, x, y, &f) };
                    assert_eq!(out.data::<T>(), expected);
                }
            }
        }
    }
    for n in [1, 7, 8, 9, 16, 17, 2048, 2051] {
        let i64s: Vec<i64> = (0..n as i64)
            .map(|i| i.wrapping_mul(0x5851_F42D_4C95_7F2D) >> 17)
            .collect();
        check(LogicalType::BIGINT, &i64s, i64::wrapping_mul);
        check(LogicalType::BIGINT, &i64s, i64::wrapping_sub);
        let i128s: Vec<i128> = i64s.iter().map(|&x| i128::from(x) << 40).collect();
        check(LogicalType::HUGEINT, &i128s, i128::wrapping_mul);
        let i32s: Vec<i32> = i64s.iter().map(|&x| x as i32).collect();
        check(LogicalType::INTEGER, &i32s, i32::wrapping_add);
    }
}

/// `concat_str` of flat, constant and dictionary vectors: the bytes of both sides of each row, NULL where either is.
#[test]
fn strings_put_together_by_row() {
    let texts: Vec<Option<&str>> = vec![
        Some(""),
        Some("ab"),
        None,
        Some("twelve bytes"),
        Some("more than twelve bytes"),
        Some("x"),
    ];
    let value = |text: &Option<&str>| text.map_or(Value::null(LogicalType::VARCHAR), Value::varchar);
    let count = texts.len();
    let mut flat = Vector::new(LogicalType::VARCHAR, count);
    for (row, text) in texts.iter().enumerate() {
        flat.set_value(row, &value(text)).unwrap();
    }
    let mut reversed = flat.clone();
    reversed.slice(&SelectionVector::from_vec((0..count as u32).rev().collect()), count);
    let both = |a: &Option<&str>, b: &Option<&str>| match (a, b) {
        (Some(a), Some(b)) => Value::varchar(format!("{a}{b}")),
        _ => Value::null(LogicalType::VARCHAR),
    };
    let mut result = Vector::new(LogicalType::VARCHAR, 1);
    concat_str(&flat, &reversed, &mut result, count);
    for row in 0..count {
        assert_eq!(result.get_value(row), both(&texts[row], &texts[count - 1 - row]));
    }
    for text in &texts {
        let constant = Vector::constant(&value(text));
        concat_str(&constant, &flat, &mut result, count);
        for (row, other) in texts.iter().enumerate() {
            assert_eq!(result.get_value(row), both(text, other));
        }
        concat_str(&flat, &constant, &mut result, count);
        for (row, other) in texts.iter().enumerate() {
            assert_eq!(result.get_value(row), both(other, text));
        }
        concat_str(&constant, &constant, &mut result, count);
        assert_eq!(result.vector_type(), VectorType::Constant);
        assert_eq!(result.get_value(0), both(text, text));
    }
}
