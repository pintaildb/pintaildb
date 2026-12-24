use super::*;
use crate::comparison::ComparisonType;
use crate::types::LogicalType;
use crate::value::Value;
use crate::vector::{DataChunk, SelectionVector, Vector};
use proptest::prelude::*;

fn struct_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("k".into(), LogicalType::INTEGER),
        ("s".into(), LogicalType::VARCHAR),
    ])
}

fn sample_chunk() -> DataChunk {
    let types = [
        LogicalType::INTEGER,
        LogicalType::VARCHAR,
        LogicalType::DOUBLE,
        struct_type(),
    ];
    let mut chunk = DataChunk::with_capacity(&types, 4);
    let rows = [
        (
            Some(1),
            Some("short"),
            Some(1.5),
            Some((1, "a long string inside a struct")),
        ),
        (None, Some("a string long enough to live in the heap"), None, None),
        (Some(3), None, Some(f64::NAN), Some((3, "x"))),
    ];
    for (i, s, d, st) in rows {
        let row = [
            i.map_or(Value::null(LogicalType::INTEGER), Value::integer),
            s.map_or(Value::null(LogicalType::VARCHAR), Value::varchar),
            d.map_or(Value::null(LogicalType::DOUBLE), Value::double),
            st.map_or(Value::null(struct_type()), |(k, s)| {
                Value::struct_value(vec![("k".into(), Value::integer(k)), ("s".into(), Value::varchar(s))])
            }),
        ];
        chunk.append_row(&row).unwrap();
    }
    chunk
}

fn layout_for(chunk: &DataChunk) -> TupleDataLayout {
    TupleDataLayout::new(chunk.types(), vec![8], RowValidity::CanHaveNull)
}

#[test]
fn round_trips_rows() {
    let chunk = sample_chunk();
    let mut rows = TupleDataCollection::new(layout_for(&chunk)).unwrap();
    let ptrs = rows.append(&chunk);
    assert_eq!(ptrs.len(), 3);
    drop(chunk);
    let chunk = sample_chunk();
    let back: Vec<DataChunk> = rows.scan().collect();
    assert_eq!(back.len(), 1);
    for r in 0..3 {
        for c in 0..4 {
            let (a, b) = (back[0].get_value(c, r), chunk.get_value(c, r));
            let both_nan = matches!((a.data(), b.data()), (crate::value::ValueData::Double(x), crate::value::ValueData::Double(y)) if x.is_nan() && y.is_nan());
            assert!(a == b || both_nan, "row {r} column {c}: {a:?} vs {b:?}");
        }
    }
}

#[test]
fn gathered_strings_outlive_the_scan() {
    let chunk = sample_chunk();
    let mut rows = TupleDataCollection::new(layout_for(&chunk)).unwrap();
    let ptrs = rows.append(&chunk);
    let mut target = crate::vector::Vector::new(LogicalType::VARCHAR, 1);
    // SAFETY: ptrs came from `rows`, which is alive.
    unsafe { rows.gather(&ptrs[1..2], 1, &mut target) };
    drop(rows);
    assert_eq!(
        target.get_value(0),
        Value::varchar("a string long enough to live in the heap")
    );
}

#[test]
fn aggregate_states_are_aligned_and_zeroed() {
    let chunk = sample_chunk();
    let layout = layout_for(&chunk);
    let mut rows = TupleDataCollection::new(layout.clone()).unwrap();
    let ptrs = rows.append(&chunk);
    for p in &ptrs {
        // SAFETY: rows are alive; the state is 8 bytes at an 8-aligned offset in the row.
        unsafe {
            let state = p.aggregate_state(&layout, 0);
            assert_eq!(layout.aggregate_offset(0) % 8, 0);
            assert_eq!(state.cast::<u64>().read_unaligned(), 0);
            state.cast::<u64>().write_unaligned(42);
        }
    }
}

#[test]
fn matcher_semantics() {
    let chunk = sample_chunk();
    let layout = layout_for(&chunk);
    let mut rows = TupleDataCollection::new(layout.clone()).unwrap();
    let ptrs = rows.append(&chunk);
    let all = || vec![0u32, 1, 2];

    // Every row against itself: EQUAL rejects rows with any NULL key; NOT DISTINCT FROM accepts them.
    let equal = RowMatcher::new(&layout, vec![ComparisonType::Equal; 4]).unwrap();
    let not_distinct = RowMatcher::new(&layout, vec![ComparisonType::NotDistinctFrom; 4]).unwrap();
    let (mut sel, mut misses) = (all(), Vec::new());
    // SAFETY: ptrs belong to the live collection `rows`.
    unsafe { equal.match_rows(&rows, &chunk, &ptrs, &mut sel, Some(&mut misses)) };
    assert_eq!(sel, [0]);
    assert_eq!(misses, [1, 2]);
    let mut sel = all();
    // SAFETY: as above.
    unsafe { not_distinct.match_rows(&rows, &chunk, &ptrs, &mut sel, None) };
    assert_eq!(sel, [0, 1, 2], "NaN matches NaN, NULL matches NULL");

    // Row 0's key against every row.
    let shifted = vec![ptrs[0]; 3];
    let mut sel = all();
    // SAFETY: as above.
    unsafe { not_distinct.match_rows(&rows, &chunk, &shifted, &mut sel, None) };
    assert_eq!(sel, [0]);

    let gt = RowMatcher::new(&layout, vec![ComparisonType::GreaterThan]).unwrap();
    let mut sel = all();
    // SAFETY: as above.
    unsafe { gt.match_rows(&rows, &chunk, &shifted, &mut sel, None) };
    assert_eq!(sel, [2], "3 > 1; NULL > 1 is not true");
    assert!(
        RowMatcher::new(
            &layout,
            vec![
                ComparisonType::Equal,
                ComparisonType::Equal,
                ComparisonType::Equal,
                ComparisonType::LessThan
            ]
        )
        .is_err()
    );
}

fn int_list(v: &[Option<i32>]) -> Value {
    Value::list(
        LogicalType::INTEGER,
        v.iter()
            .map(|x| x.map_or(Value::null(LogicalType::INTEGER), Value::integer))
            .collect(),
    )
    .unwrap()
}

#[test]
fn lists_and_arrays_round_trip_and_match() {
    let list_ty = LogicalType::list(LogicalType::INTEGER);
    let arr_ty = LogicalType::array(LogicalType::VARCHAR, 2);
    let nested_ty = LogicalType::struct_type(vec![("l".into(), LogicalType::list(LogicalType::VARCHAR))]);
    let types = [list_ty.clone(), arr_ty.clone(), nested_ty.clone()];
    let arr = |a: &str, b: &str| {
        Value::new(
            arr_ty.clone(),
            crate::value::ValueData::List(vec![Value::varchar(a), Value::varchar(b)]),
        )
        .unwrap()
    };
    let nested = |v: &[&str]| {
        Value::struct_value(vec![(
            "l".into(),
            Value::list(LogicalType::VARCHAR, v.iter().map(|s| Value::varchar(*s)).collect()).unwrap(),
        )])
    };
    let rows_in = [
        [
            int_list(&[Some(1), None]),
            arr("x", "a string long enough for the heap"),
            nested(&["p", "q"]),
        ],
        [
            Value::null(list_ty.clone()),
            Value::null(arr_ty.clone()),
            Value::null(nested_ty.clone()),
        ],
        [int_list(&[]), arr("", "y"), nested(&[])],
    ];
    let mut chunk = DataChunk::with_capacity(&types, 3);
    for row in &rows_in {
        chunk.append_row(row).unwrap();
    }
    let layout = TupleDataLayout::new(types.to_vec(), vec![], RowValidity::CanHaveNull);
    let mut rows = TupleDataCollection::new(layout.clone()).unwrap();
    let ptrs = rows.append(&chunk);
    let ptrs2 = rows.append(&chunk);
    drop(chunk);
    let back: Vec<DataChunk> = rows.scan().collect();
    for (r, row) in rows_in.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            assert_eq!(&back[0].get_value(c, r), v, "row {r} column {c}");
            assert_eq!(&back[0].get_value(c, r + 3), v, "second copy, row {r} column {c}");
        }
    }

    // Each row against its copy: NOT DISTINCT FROM matches all; EQUAL rejects the NULL row.
    let mut chunk = DataChunk::with_capacity(&types, 3);
    for row in &rows_in {
        chunk.append_row(row).unwrap();
    }
    let not_distinct = RowMatcher::new(&layout, vec![ComparisonType::NotDistinctFrom; 3]).unwrap();
    let equal = RowMatcher::new(&layout, vec![ComparisonType::Equal; 2]).unwrap();
    let mut sel = vec![0, 1, 2];
    // SAFETY: ptrs2 belong to `rows`, which is alive.
    unsafe { not_distinct.match_rows(&rows, &chunk, &ptrs2, &mut sel, None) };
    assert_eq!(sel, [0, 1, 2]);
    let mut sel = vec![0, 1, 2];
    // SAFETY: as above.
    unsafe { equal.match_rows(&rows, &chunk, &ptrs, &mut sel, None) };
    assert_eq!(sel, [0, 2], "[1, NULL] = [1, NULL] is true; NULL = NULL is not");

    // Ordering: every row against row 0's list [1, NULL]. [] < [1, NULL]; NULL never compares.
    let lt = RowMatcher::new(&layout, vec![ComparisonType::LessThan]).unwrap();
    let against_first = vec![ptrs[0]; 3];
    let mut sel = vec![0, 1, 2];
    // SAFETY: as above.
    unsafe { lt.match_rows(&rows, &chunk, &against_first, &mut sel, None) };
    assert_eq!(sel, [2]);
}

proptest! {
    /// Matching lists through sort keys agrees with the C++ baseline's list order (`[1, NULL] > [1, 2]`,
    /// shorter lists first), which is the order of Vec<Option<i32>> with None greatest.
    #[test]
    fn list_comparisons_follow_pintaildb_order(
        a in prop::collection::vec(prop::option::of(-3i32..3), 0..4),
        b in prop::collection::vec(prop::option::of(-3i32..3), 0..4),
    ) {
        let types = [LogicalType::list(LogicalType::INTEGER)];
        let layout = TupleDataLayout::new(types.to_vec(), vec![], RowValidity::CanHaveNull);
        let mut rows = TupleDataCollection::new(layout.clone()).unwrap();
        let mut stored = DataChunk::with_capacity(&types, 1);
        stored.append_row(&[int_list(&b)]).unwrap();
        let ptrs = rows.append(&stored);
        let mut probe = DataChunk::with_capacity(&types, 1);
        probe.append_row(&[int_list(&a)]).unwrap();
        // None sorts after Some, like a NULL element.
        let key = |v: &Vec<Option<i32>>| v.iter().map(|x| x.map_or((1, 0), |x| (0, x))).collect::<Vec<_>>();
        let expected = key(&a).cmp(&key(&b));
        for (predicate, holds) in [
            (ComparisonType::Equal, expected.is_eq()),
            (ComparisonType::LessThan, expected.is_lt()),
            (ComparisonType::GreaterThanOrEqual, expected.is_ge()),
        ] {
            let matcher = RowMatcher::new(&layout, vec![predicate]).unwrap();
            let mut sel = vec![0];
            // SAFETY: ptrs belong to `rows`, which is alive.
            unsafe { matcher.match_rows(&rows, &probe, &ptrs, &mut sel, None) };
            prop_assert_eq!(!sel.is_empty(), holds, "{:?} {:?} {:?}", predicate, a, b);
        }
    }
}

#[test]
fn many_rows_span_blocks() {
    let types = [LogicalType::BIGINT, LogicalType::VARCHAR];
    let layout = TupleDataLayout::new(types.to_vec(), vec![], RowValidity::CanHaveNull);
    let mut rows = TupleDataCollection::new(layout).unwrap();
    // a block holds 10,485 of these rows: the 12,288 that Miri appends fill one and go on in a second
    let chunks = if cfg!(miri) { 6 } else { 20 };
    for b in 0..chunks {
        let mut chunk = DataChunk::with_capacity(&types, 2048);
        for i in 0..2048i64 {
            let v = b * 2048 + i;
            chunk
                .append_row(&[
                    Value::bigint(v),
                    Value::varchar(format!("value number {v} with padding")),
                ])
                .unwrap();
        }
        rows.append(&chunk);
    }
    assert_eq!(rows.len(), chunks as usize * 2048);
    let mut seen = 0i64;
    for chunk in rows.scan() {
        for r in 0..chunk.len() {
            assert_eq!(chunk.get_value(0, r), Value::bigint(seen));
            seen += 1;
        }
    }
    assert_eq!(seen, chunks * 2048);
    let mut sliced = rows.scan().next().unwrap();
    sliced.slice(&SelectionVector::from_vec(vec![5]), 1);
    assert_eq!(sliced.get_value(1, 0), Value::varchar("value number 5 with padding"));
    rows.reset();
    assert!(rows.is_empty());
}

/// The rows of a case of `random_rows_round_trip`: under Miri fewer, but still past the 64 of a word of validity.
const RANDOM_ROWS: usize = if cfg!(miri) { 100 } else { 500 };

proptest! {
    #[test]
    fn random_rows_round_trip(values in prop::collection::vec((prop::option::of(any::<i64>()), prop::option::of("[a-z]{0,30}")), 1..RANDOM_ROWS)) {
        let types = [LogicalType::BIGINT, LogicalType::VARCHAR];
        let mut chunk = DataChunk::with_capacity(&types, values.len());
        for (i, s) in &values {
            chunk.append_row(&[
                i.map_or(Value::null(LogicalType::BIGINT), Value::bigint),
                s.as_ref().map_or(Value::null(LogicalType::VARCHAR), |s| Value::varchar(s.clone())),
            ]).unwrap();
        }
        let layout = TupleDataLayout::new(types.to_vec(), vec![], RowValidity::CanHaveNull);
        let mut rows = TupleDataCollection::new(layout).unwrap();
        rows.append(&chunk);
        let back = rows.scan().next().unwrap();
        for r in 0..values.len() {
            prop_assert_eq!(back.get_value(0, r), chunk.get_value(0, r));
            prop_assert_eq!(back.get_value(1, r), chunk.get_value(1, r));
        }
    }
}

/// A LIST and an ARRAY column of only NULLs read back as NULLs: their store has no value, which a NULL row's
/// slot would point at.
#[test]
fn null_lists_round_trip() {
    for ty in [
        LogicalType::list(LogicalType::VARCHAR),
        LogicalType::array(LogicalType::VARCHAR, 2),
    ] {
        let mut vector = Vector::new(ty.clone(), 3);
        vector.prepare_flat(3);
        for row in 0..3 {
            vector.set_value(row, &Value::null(ty.clone())).unwrap();
        }
        let chunk = DataChunk::from_columns(vec![vector], 3);
        let mut collection = TupleDataCollection::new(layout_for(&chunk)).unwrap();
        collection.append(&chunk);
        let back: Vec<DataChunk> = collection.scan().collect();
        assert_eq!(back.len(), 1);
        assert!((0..3).all(|row| back[0].get_value(0, row).is_null()), "{ty}");
    }
}

/// A collection cleared and filled again holds only the new rows, in blocks zeroed as new ones are, and takes no
/// more memory for as many rows as it had.
#[test]
fn cleared_rows_give_their_blocks_to_new_ones() {
    let types = [LogicalType::BIGINT, LogicalType::VARCHAR];
    // a state after the columns, which a new row has zeroed; it is wide, so that few rows
    // fill a block and the test stays short under Miri
    const STATE: usize = 4000;
    let layout = TupleDataLayout::new(types.to_vec(), vec![STATE], RowValidity::CanHaveNull);
    let mut rows = TupleDataCollection::new(layout.clone()).unwrap();
    let fill = |rows: &mut TupleDataCollection, round: i64, count: i64| -> Vec<RowPtr> {
        let mut pointers = Vec::new();
        for start in (0..count).step_by(50) {
            let mut chunk = DataChunk::with_capacity(&types, 50);
            for v in start..(start + 50).min(count) {
                let text = Value::varchar(format!("round {round} value {v} with padding"));
                chunk.append_row(&[Value::bigint(round * 1_000_000 + v), text]).unwrap();
            }
            pointers.extend(rows.append(&chunk));
        }
        pointers
    };
    let first = fill(&mut rows, 1, 150);
    for row in &first {
        // SAFETY: a row of `rows`, whose layout has one state of STATE bytes
        unsafe { std::ptr::write_bytes(row.aggregate_state(&layout, 0), 0xAB, STATE) };
    }
    let size = rows.size_in_bytes();
    rows.clear();
    assert!(rows.is_empty());
    assert_eq!(rows.scan().count(), 0);
    let second = fill(&mut rows, 2, 150);
    assert_eq!(rows.len(), 150);
    assert_eq!(rows.size_in_bytes(), size);
    for row in &second {
        // SAFETY: as above
        let state = unsafe { std::slice::from_raw_parts(row.aggregate_state(&layout, 0), STATE) };
        assert!(state.iter().all(|&byte| byte == 0));
    }
    let mut seen = 0i64;
    for chunk in rows.scan() {
        for r in 0..chunk.len() {
            assert_eq!(chunk.get_value(0, r), Value::bigint(2_000_000 + seen));
            assert_eq!(
                chunk.get_value(1, r),
                Value::varchar(format!("round 2 value {seen} with padding"))
            );
            seen += 1;
        }
    }
    assert_eq!(seen, 150);
    // fewer rows than before, then more: blocks kept are used first, then new ones
    rows.clear();
    fill(&mut rows, 3, 10);
    assert_eq!(rows.len(), 10);
    rows.clear();
    fill(&mut rows, 4, 400);
    assert_eq!(rows.scan().map(|chunk| chunk.len()).sum::<usize>(), 400);
}

/// Every pair of a chunk's value and a row's, NULLs on neither side, either or both: the rows that match are kept in
/// order and the others given back in order, whether or not the chunk has NULLs.
#[test]
fn matches_with_and_without_nulls() {
    let numbers = [None, Some(0i64), Some(1), Some(-7)];
    let texts = [None, Some(""), Some("short"), Some("longer than an inlined string")];
    let types = [LogicalType::BIGINT, LogicalType::VARCHAR];
    let chunk_of = |pairs: &[(Option<i64>, Option<&str>)]| {
        let mut chunk = DataChunk::with_capacity(&types, pairs.len());
        for (row, (number, text)) in pairs.iter().enumerate() {
            let number = number.map_or(Value::null(LogicalType::BIGINT), Value::bigint);
            let text = text.map_or(Value::null(LogicalType::VARCHAR), Value::varchar);
            chunk.column_mut(0).set_value(row, &number).unwrap();
            chunk.column_mut(1).set_value(row, &text).unwrap();
        }
        chunk.set_len(pairs.len());
        chunk
    };
    let all: Vec<_> = numbers
        .iter()
        .flat_map(|&n| texts.iter().map(move |&t| (n, t)))
        .collect();
    let layout = TupleDataLayout::new(types.to_vec(), Vec::new(), RowValidity::CanHaveNull);
    let mut rows = TupleDataCollection::new(layout.clone()).unwrap();
    let ptrs = rows.append(&chunk_of(&all));
    for nulls in [true, false] {
        let left: Vec<_> = all
            .iter()
            .copied()
            .filter(|(n, t)| nulls || (n.is_some() && t.is_some()))
            .collect();
        let pairs: Vec<_> = left.iter().flat_map(|&l| (0..all.len()).map(move |r| (l, r))).collect();
        let chunk = chunk_of(&pairs.iter().map(|&(l, _)| l).collect::<Vec<_>>());
        let candidates: Vec<_> = pairs.iter().map(|&(_, r)| ptrs[r]).collect();
        for predicate in [ComparisonType::Equal, ComparisonType::NotDistinctFrom] {
            let matcher = RowMatcher::new(&layout, vec![predicate; 2]).unwrap();
            let matches = |&row: &u32| {
                let (l, r) = pairs[row as usize];
                l == all[r] && (predicate == ComparisonType::NotDistinctFrom || (l.0.is_some() && l.1.is_some()))
            };
            let mut sel: Vec<u32> = (0..pairs.len() as u32).collect();
            let (kept, others): (Vec<u32>, Vec<u32>) = sel.iter().partition(|&row| matches(row));
            let mut missed = Vec::new();
            // SAFETY: the candidates are rows of `rows`, which is alive.
            unsafe { matcher.match_rows(&rows, &chunk, &candidates, &mut sel, Some(&mut missed)) };
            assert_eq!(sel, kept, "{predicate:?}, NULLs in the chunk: {nulls}");
            assert_eq!(missed, others);
            // only rows that match: none is given back
            missed.clear();
            // SAFETY: as above.
            unsafe { matcher.match_rows(&rows, &chunk, &candidates, &mut sel, Some(&mut missed)) };
            assert_eq!(sel, kept);
            assert!(missed.is_empty());
        }
    }
}

/// Rows appended to partitions come back from each partition in the order they came, with NULLs and long strings,
/// across blocks; the rows given back for them are those, and a matcher finds each row equal to its own values.
#[test]
fn partitioned_rows_keep_each_partition_in_order() {
    let types = [LogicalType::BIGINT, LogicalType::VARCHAR];
    let layout = TupleDataLayout::new(types.to_vec(), Vec::new(), RowValidity::CanHaveNull);
    assert!(
        PartitionedRows::new(
            &TupleDataLayout::new(vec![struct_type()], Vec::new(), RowValidity::CanHaveNull),
            4
        )
        .unwrap()
        .is_none()
    );
    let mut partitioned = PartitionedRows::new(&layout, 4)
        .unwrap()
        .expect("a layout without nested columns");
    let mut expected: Vec<Vec<(Value, Value)>> = vec![Vec::new(); 4];
    let mut appended = Vec::new();
    for round in 0..3i64 {
        let count = if cfg!(miri) { 200 } else { 3000 };
        let mut chunk = DataChunk::with_capacity(&types, count);
        let mut partition_of = Vec::with_capacity(count);
        for row in 0..count {
            let n = round * 10_000 + row as i64;
            let number = if n % 7 == 0 {
                Value::null(LogicalType::BIGINT)
            } else {
                Value::bigint(n)
            };
            let text = match n % 5 {
                0 => Value::null(LogicalType::VARCHAR),
                1 => Value::varchar(format!("a string long enough for the heap, number {n}")),
                _ => Value::varchar(format!("s{n}")),
            };
            chunk.column_mut(0).set_value(row, &number).unwrap();
            chunk.column_mut(1).set_value(row, &text).unwrap();
            let partition = (n.wrapping_mul(0x9E37_79B9) as u64 >> 7) as u32 % 4;
            partition_of.push(partition);
            expected[partition as usize].push((number, text));
        }
        chunk.set_len(count);
        let rows = partitioned.append(&chunk, &partition_of);
        assert_eq!(rows.len(), count);
        let matcher = RowMatcher::new(&layout, vec![ComparisonType::NotDistinctFrom; 2]).unwrap();
        let mut sel: Vec<u32> = (0..count as u32).collect();
        let mut missed = Vec::new();
        // SAFETY: the rows are rows of the partitions, alive while `partitioned` is
        unsafe { matcher.match_rows(partitioned.any_partition(), &chunk, &rows, &mut sel, Some(&mut missed)) };
        assert!(missed.is_empty() && sel.len() == count);
        appended.push(chunk);
    }
    assert!(partitioned.size_in_bytes() > 0);
    let counts: Vec<usize> = (0..4).map(|p| partitioned.len_of(p)).collect();
    // the chunks appended can go: the partitions have their own strings
    drop(appended);
    for (partition, part) in partitioned.into_partitions().into_iter().enumerate() {
        assert_eq!(part.len(), counts[partition]);
        let want = &expected[partition];
        let mut at = 0;
        while at < part.len() {
            let to = (at + 1000).min(part.len());
            let chunk = part.gather_range(at..to);
            for row in 0..chunk.len() {
                let (number, text) = &want[at + row];
                assert_eq!(&chunk.column(0).get_value(row), number);
                assert_eq!(&chunk.column(1).get_value(row), text);
            }
            at = to;
        }
        // rows out of the partition's order, after rows a chunk has already; the chunk keeps their strings
        let ids: Vec<u32> = (0..part.len() as u32).rev().step_by(3).take(500).collect();
        let mut target = DataChunk::with_capacity(&types, 5 + ids.len());
        part.gather_rows_into(&ids, &mut target, 5);
        target.set_len(5 + ids.len());
        drop(part);
        for (i, &id) in ids.iter().enumerate() {
            let (number, text) = &want[id as usize];
            assert_eq!(&target.column(0).get_value(5 + i), number);
            assert_eq!(&target.column(1).get_value(5 + i), text);
        }
    }
}

/// Rows put where others were, in blocks nothing zeroed since: a NULL has the value a reader may load before it looks
/// whether the row has one, not what was there.
#[test]
fn rows_after_a_clear_show_nothing_of_those_before() {
    let types = [LogicalType::BIGINT, LogicalType::VARCHAR, LogicalType::decimal(30, 2)];
    let chunk_of = |values: &[Option<i64>]| {
        let mut chunk = DataChunk::with_capacity(&types, values.len());
        for value in values {
            let row = match value {
                None => types.clone().map(Value::null),
                Some(v) => [
                    Value::bigint(*v),
                    Value::varchar(v.to_string()),
                    Value::decimal(i128::from(*v), 30, 2).unwrap(),
                ],
            };
            chunk.append_row(&row).unwrap();
        }
        chunk
    };
    let layout = TupleDataLayout::new(types.to_vec(), vec![], RowValidity::CanHaveNull);
    let matcher = RowMatcher::new(&layout, vec![ComparisonType::NotDistinctFrom; types.len()]).unwrap();
    let mut rows = TupleDataCollection::new(layout).unwrap();
    rows.append(&chunk_of(&[Some(1234567), Some(-1), Some(99), Some(5)]));
    rows.clear();
    let second = chunk_of(&[None, Some(0), None, Some(7)]);
    let ptrs = rows.append(&second);
    let back = rows.scan().next().unwrap();
    for column in 0..types.len() {
        for row in 0..second.len() {
            assert_eq!(back.get_value(column, row), second.get_value(column, row));
        }
    }
    assert_eq!(back.column(0).data::<i64>()[..4], [0, 0, 0, 7]);
    // NULL is NULL, and neither a 0 nor what was there
    let mut sel = vec![0, 1, 2, 3];
    // SAFETY: the pointers were just given by `append`.
    unsafe {
        matcher.match_rows(
            &rows,
            &chunk_of(&[None, None, Some(99), Some(7)]),
            &ptrs,
            &mut sel,
            None,
        )
    };
    assert_eq!(sel, [0, 3]);
}
