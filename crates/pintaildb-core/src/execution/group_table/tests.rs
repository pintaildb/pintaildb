use super::*;
use pintaildb_common::STANDARD_VECTOR_SIZE;
use pintaildb_common::sort_key::{RowKey, RowKeyMap, create_row_keys};
use pintaildb_common::types::{Interval, Time, TimeTz};
use pintaildb_common::value::Value;
use pintaildb_common::vector::Vector;
use proptest::prelude::*;

/// Per column of the schema, its type and the values a row picks from: few, so that rows repeat, and with each
/// pair that groups must take as equal (-0.0 and 0.0, NaNs, '1 month' and '30 days', a NULL struct, ...).
fn schema() -> Vec<(LogicalType, Vec<Value>)> {
    let interval = |months, days, micros| Value::interval(Interval { months, days, micros });
    let time_tz = |micros, offset| Value::time_tz(TimeTz::new(Time(micros), offset));
    let list = |items: Vec<Value>| Value::list(LogicalType::INTEGER, items).unwrap();
    let point = LogicalType::struct_type(vec![
        ("a".into(), LogicalType::INTEGER),
        ("b".into(), LogicalType::VARCHAR),
    ]);
    let field = |a: Value, b: Value| Value::struct_value(vec![("a".into(), a), ("b".into(), b)]);
    let decimal = LogicalType::decimal(38, 2);
    let hour = 3_600_000_000;
    vec![
        (
            LogicalType::INTEGER,
            vec![
                Value::null(LogicalType::INTEGER),
                Value::integer(0),
                Value::integer(1),
                Value::integer(-7),
            ],
        ),
        (
            LogicalType::DOUBLE,
            vec![
                Value::null(LogicalType::DOUBLE),
                Value::double(0.0),
                Value::double(-0.0),
                Value::double(f64::NAN),
                Value::double(-f64::NAN),
                Value::double(1.5),
            ],
        ),
        (
            LogicalType::VARCHAR,
            vec![
                Value::null(LogicalType::VARCHAR),
                Value::varchar(""),
                Value::varchar("a"),
                Value::varchar("A"),
                Value::varchar("a string longer than twelve bytes"),
                Value::varchar("a string longer than twelve bytes!"),
            ],
        ),
        (
            LogicalType::INTERVAL,
            vec![
                Value::null(LogicalType::INTERVAL),
                interval(1, 0, 0),
                interval(0, 30, 0),
                interval(0, 1, 0),
                interval(0, 0, 24 * hour),
            ],
        ),
        (
            LogicalType::list(LogicalType::INTEGER),
            vec![
                Value::null(LogicalType::list(LogicalType::INTEGER)),
                list(vec![]),
                list(vec![Value::integer(1)]),
                list(vec![Value::integer(1), Value::null(LogicalType::INTEGER)]),
                list(vec![Value::null(LogicalType::INTEGER)]),
            ],
        ),
        (
            point.clone(),
            vec![
                Value::null(point),
                field(Value::integer(1), Value::varchar("x")),
                field(Value::null(LogicalType::INTEGER), Value::varchar("x")),
                field(Value::integer(1), Value::null(LogicalType::VARCHAR)),
            ],
        ),
        (
            decimal.clone(),
            vec![
                Value::null(decimal),
                Value::decimal(0, 38, 2).unwrap(),
                Value::decimal(100, 38, 2).unwrap(),
                Value::decimal(-100, 38, 2).unwrap(),
            ],
        ),
        (
            Value::time_tz(TimeTz::new(Time(0), 0)).logical_type().clone(),
            vec![
                time_tz(12 * hour, 0),
                time_tz(13 * hour, 3600),
                time_tz(12 * hour, 3600),
                Value::null(Value::time_tz(TimeTz::new(Time(0), 0)).logical_type().clone()),
            ],
        ),
    ]
}

/// The chunks of `rows`, of the columns `columns` of the schema, each row the value it picks of each.
fn chunks(columns: &[usize], rows: &[Vec<usize>]) -> Vec<DataChunk> {
    let schema = schema();
    rows.chunks(STANDARD_VECTOR_SIZE)
        .map(|part| {
            let vectors = columns
                .iter()
                .map(|&column| {
                    let (ty, values) = &schema[column];
                    let mut vector = Vector::new(ty.clone(), part.len());
                    vector.prepare_flat(part.len());
                    for (row, picks) in part.iter().enumerate() {
                        vector.set_value(row, &values[picks[column] % values.len()]).unwrap();
                    }
                    vector
                })
                .collect();
            DataChunk::from_columns(vectors, part.len())
        })
        .collect()
}

/// The group of each row by `GroupTable`, and by the keys of `create_row_keys`; and the table.
fn grouped(chunks: &[DataChunk]) -> (Vec<usize>, Vec<usize>, GroupTable) {
    let mut table = GroupTable::new(chunks[0].types().to_vec()).unwrap();
    let mut keys: RowKeyMap<usize> = RowKeyMap::default();
    let (mut by_table, mut by_keys) = (Vec::new(), Vec::new());
    for chunk in chunks {
        let hashes = GroupTable::hash(chunk).unwrap();
        let (ids, _) = table.find_or_create(chunk, &hashes).unwrap();
        by_table.extend(ids);
        let columns: Vec<&Vector> = chunk.columns().iter().collect();
        for key in create_row_keys(&columns, chunk.len()).unwrap() {
            let next = keys.len();
            by_keys.push(*keys.entry(key).or_insert(next));
        }
    }
    (by_table, by_keys, table)
}

/// Both put the rows into the same groups: a group of one is a group of the other, and no more.
fn same_groups(a: &[usize], b: &[usize]) {
    let mut a_to_b = std::collections::HashMap::new();
    let mut b_to_a = std::collections::HashMap::new();
    for (row, (&x, &y)) in a.iter().zip(b).enumerate() {
        assert_eq!(
            *a_to_b.entry(x).or_insert(y),
            y,
            "row {row}: one group of the table is two of the keys"
        );
        assert_eq!(
            *b_to_a.entry(y).or_insert(x),
            x,
            "row {row}: one group of the keys is two of the table"
        );
    }
}

/// The key of each row of `chunks`, in order.
fn row_keys(chunks: &[DataChunk]) -> Vec<RowKey> {
    chunks
        .iter()
        .flat_map(|chunk| {
            let columns: Vec<&Vector> = chunk.columns().iter().collect();
            create_row_keys(&columns, chunk.len()).unwrap()
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Groups of each column alone and of all of them are those of the keys, and the values of each group are
    /// those of the first row of it.
    #[test]
    fn groups_are_those_of_the_keys(rows in proptest::collection::vec(proptest::collection::vec(0usize..16, 8), 1..5000)) {
        let all: Vec<usize> = (0..schema().len()).collect();
        let mut sets: Vec<Vec<usize>> = all.iter().map(|&column| vec![column]).collect();
        sets.push(all);
        for columns in sets {
            let input = chunks(&columns, &rows);
            let (by_table, by_keys, table) = grouped(&input);
            same_groups(&by_table, &by_keys);
            let stored: Vec<DataChunk> = table.scan().collect();
            let stored_keys = row_keys(&stored);
            prop_assert_eq!(stored_keys.len(), table.len());
            let input_keys = row_keys(&input);
            let mut first = vec![usize::MAX; table.len()];
            for (row, &id) in by_table.iter().enumerate() {
                if first[id] == usize::MAX {
                    first[id] = row;
                }
            }
            for (id, &row) in first.iter().enumerate() {
                prop_assert_eq!(&stored_keys[id], &input_keys[row], "group {} of columns {:?}", id, &columns);
            }
        }
    }
}

/// Each group is found again by `find`, which makes none; rows of no group find none.
#[test]
fn find_makes_no_group() {
    let input = chunks(
        &[0, 2],
        &(0..300)
            .map(|i| vec![i % 4, i % 5, i % 6, 0, 0, 0, 0, 0])
            .collect::<Vec<_>>(),
    );
    let (by_table, _, mut table) = grouped(&input);
    let hashes = GroupTable::hash(&input[0]).unwrap();
    let found = table.find(&input[0], &hashes).unwrap();
    assert!(found.iter().zip(&by_table).all(|(found, &id)| *found == Some(id)));
    // `i % 4` and `i % 6` are both odd or both even: 12 pairs
    assert_eq!(table.len(), 12);
    let other = chunks(&[0, 2], &[vec![3, 0, 4, 0, 0, 0, 0, 0], vec![2, 0, 4, 0, 0, 0, 0, 0]]);
    let hashes = GroupTable::hash(&other[0]).unwrap();
    // an odd pick of the integer with an even one of the string is no group, two even ones are
    assert_eq!(
        table
            .find(&other[0], &hashes)
            .unwrap()
            .iter()
            .map(Option::is_some)
            .collect::<Vec<_>>(),
        [false, true]
    );
    assert_eq!(table.len(), 12);
}

/// Groups past several sizes of the table: each distinct, then each again, are each one group.
#[test]
fn groups_survive_resizing() {
    let distinct = 100_000usize;
    let mut table = GroupTable::new(vec![LogicalType::BIGINT, LogicalType::VARCHAR]).unwrap();
    for round in 0..2 {
        for start in (0..distinct).step_by(STANDARD_VECTOR_SIZE) {
            let count = STANDARD_VECTOR_SIZE.min(distinct - start);
            let mut numbers = Vector::new(LogicalType::BIGINT, count);
            let mut strings = Vector::new(LogicalType::VARCHAR, count);
            numbers.prepare_flat(count);
            strings.prepare_flat(count);
            for row in 0..count {
                let i = (start + row) as i64;
                numbers.set_value(row, &Value::bigint(i / 3)).unwrap();
                strings
                    .set_value(row, &Value::varchar(format!("group number {}", i % 3)))
                    .unwrap();
            }
            let chunk = DataChunk::from_columns(vec![numbers, strings], count);
            let hashes = GroupTable::hash(&chunk).unwrap();
            let (ids, new_rows) = table.find_or_create(&chunk, &hashes).unwrap();
            for (row, &id) in ids.iter().enumerate() {
                assert_eq!(id, start + row, "round {round}");
            }
            assert_eq!(new_rows.len(), if round == 0 { count } else { 0 });
        }
    }
    assert_eq!(table.len(), distinct);
}

/// What can't be grouped as the keys group isn't taken.
#[test]
fn variant_and_bit_keep_the_keys() {
    assert!(GroupTable::supports(&[
        LogicalType::INTEGER,
        LogicalType::list(LogicalType::VARCHAR)
    ]));
    assert!(!GroupTable::supports(&[]));
    assert!(!GroupTable::supports(&[LogicalType::new(LogicalTypeId::Bit)]));
    let nested = LogicalType::struct_type(vec![("v".into(), LogicalType::new(LogicalTypeId::Variant))]);
    assert!(!GroupTable::supports(&[LogicalType::INTEGER, nested]));
    assert!(!GroupTable::supports(&[LogicalType::list(LogicalType::new(
        LogicalTypeId::Bit
    ))]));
}

/// Runs of rows with the same group find the groups a lookup of every row finds, and make them from the same rows:
/// without NULLs, with a mask that has none, with NULLs, and with runs too short to be worth it.
#[test]
fn runs_find_the_groups_of_their_rows() {
    let column = |values: &[Option<i32>], mask: bool| {
        let count = values.len();
        let mut vector = Vector::new(LogicalType::INTEGER, count);
        vector.prepare_flat(count);
        for (row, value) in values.iter().enumerate() {
            let value = value.map_or(Value::null(LogicalType::INTEGER), Value::integer);
            vector.set_value(row, &value).unwrap();
        }
        if mask {
            // a mask is there, with every row valid unless a NULL was set
            let _ = vector.validity_mut().entries_mut();
        }
        DataChunk::from_columns(vec![vector], count)
    };
    let long_runs: Vec<Option<i32>> = (0..1000).map(|i| Some(i / 4 % 90)).collect();
    let with_nulls: Vec<Option<i32>> = (0..1000).map(|i| (i / 5 % 7 != 3).then_some(i / 5 % 40)).collect();
    let short_runs: Vec<Option<i32>> = (0..1000).map(|i| Some(i % 50)).collect();
    for (values, mask) in [
        (&long_runs, false),
        (&long_runs, true),
        (&with_nulls, true),
        (&short_runs, false),
    ] {
        let mut by_run = GroupTable::new(vec![LogicalType::INTEGER]).unwrap();
        let mut by_row = GroupTable::new(vec![LogicalType::INTEGER]).unwrap();
        // twice: the second time every group is there already
        for round in 0..2 {
            let chunk = column(values, mask);
            let hashes = GroupTable::hash(&chunk).unwrap();
            let expected = by_row.find_or_create(&chunk, &hashes).unwrap();
            let found = by_run.find_or_create_runs(&chunk).unwrap();
            assert_eq!(found, expected, "round {round}, mask {mask}");
        }
        assert_eq!(by_run.len(), by_row.len());
        assert_eq!(by_run.hashes(), by_row.hashes());
    }
}

/// Chunks whose values never go down make their groups without a lookup, and find the same groups from the same
/// rows as a lookup of every row: a run that goes on from the chunk before, rows that are each a group, a chunk
/// out of order (from which the table looks its groups up), and the same again after the table is cleared.
#[test]
fn ascending_values_need_no_lookup() {
    let column = |values: &[i64]| {
        let mut vector = Vector::new(LogicalType::BIGINT, values.len());
        vector.prepare_flat(values.len());
        for (row, &value) in values.iter().enumerate() {
            vector.set_value(row, &Value::bigint(value)).unwrap();
        }
        DataChunk::from_columns(vec![vector], values.len())
    };
    let chunks: Vec<Vec<i64>> = vec![
        (0..600).map(|i| i / 4).collect(),
        // goes on from the last group of the chunk before
        (0..600).map(|i| 149 + i / 3).collect(),
        // starts above it; every row a group
        (0..500).map(|i| 1000 + i).collect(),
        // one value
        vec![1499; 40],
        // out of order: groups from before, and new ones
        (0..600).map(|i| (i * 7) % 2000).collect(),
        (0..300).map(|i| 5000 + i / 2).collect(),
    ];
    let mut by_run = GroupTable::new(vec![LogicalType::BIGINT]).unwrap();
    let mut by_row = GroupTable::new(vec![LogicalType::BIGINT]).unwrap();
    for round in 0..2 {
        for (at, values) in chunks.iter().enumerate() {
            let chunk = column(values);
            let hashes = GroupTable::hash(&chunk).unwrap();
            let expected = by_row.find_or_create(&chunk, &hashes).unwrap();
            let found = by_run.find_or_create_runs(&chunk).unwrap();
            assert_eq!(found, expected, "round {round}, chunk {at}");
            // the same values in the order of the ids, in rows or not yet
            let values = |table: &GroupTable| -> Vec<Value> {
                let mut values = Vec::new();
                for chunk in table.scan() {
                    values.extend((0..chunk.len()).map(|row| chunk.get_value(0, row)));
                }
                values
            };
            assert_eq!(values(&by_run), values(&by_row), "round {round}, chunk {at}");
        }
        // looked up by then, so in rows with their hashes
        assert_eq!(by_run.hashes(), by_row.hashes());
        by_run.clear();
        by_row.clear();
    }
    // a table that has only seen values in order finds them when asked
    for values in &chunks[..3] {
        by_run.find_or_create_runs(&column(values)).unwrap();
    }
    let asked = column(&[0, 149, 348, 1000, 1499, 1500, -1, 400]);
    let hashes = GroupTable::hash(&asked).unwrap();
    let found = by_run.find(&asked, &hashes).unwrap();
    let present: Vec<bool> = found.iter().map(Option::is_some).collect();
    assert_eq!(present, [true, true, true, true, true, false, false, false]);
    assert_eq!(by_run.gather(&[found[2].unwrap()]).get_value(0, 0), Value::bigint(348));
}

/// A table of values in order has its groups in stretches that start after each cut, with the values they go from
/// and to; one whose groups were looked up has none.
#[test]
fn groups_in_order_are_in_stretches() {
    let column = |values: &[i64]| {
        let mut vector = Vector::new(LogicalType::BIGINT, values.len());
        vector.prepare_flat(values.len());
        for (row, &value) in values.iter().enumerate() {
            vector.set_value(row, &Value::bigint(value)).unwrap();
        }
        DataChunk::from_columns(vec![vector], values.len())
    };
    let mut table = GroupTable::new(vec![LogicalType::BIGINT]).unwrap();
    assert_eq!(table.ordered_stretches(), None);
    let add = |table: &mut GroupTable, values: Vec<i64>| table.find_or_create_runs(&column(&values)).unwrap();
    // 0 to 9, then 9 again to 19 without a cut
    add(&mut table, (0..40).map(|i| i / 4).collect());
    add(&mut table, (0..33).map(|i| 9 + i / 3).collect());
    assert_eq!(table.ordered_stretches(), Some(vec![(0..20, (0, 19))]));
    // after a cut: more rows of the last group belong to no new stretch, and the one that follows starts with
    // the first new group
    table.cut();
    add(&mut table, vec![19; 5]);
    assert_eq!(table.ordered_stretches(), Some(vec![(0..20, (0, 19))]));
    add(&mut table, vec![19, 19, 50, 50, 51]);
    add(&mut table, vec![51, 60]);
    table.cut();
    add(&mut table, vec![100, 101, 102]);
    let stretches = vec![(0..20, (0, 19)), (20..23, (50, 60)), (23..26, (100, 102))];
    assert_eq!(table.ordered_stretches(), Some(stretches));
    assert_eq!(table.size_in_bytes(), {
        let mut stored = GroupTable::new(vec![LogicalType::BIGINT]).unwrap();
        add(&mut stored, (0..26).collect());
        stored.size_in_bytes()
    });
    // a table made of values has them in rows with their hashes, and no stretch
    let values = [column(&[3, 5, 8])];
    let hashes = GroupTable::hash(&values[0]).unwrap();
    let mut made = GroupTable::from_values(vec![LogicalType::BIGINT], &values).unwrap();
    assert_eq!(made.ordered_stretches(), None);
    assert_eq!(made.hashes(), hashes);
    assert_eq!(made.gather(&[2, 0]).get_value(0, 0), Value::bigint(8));
    // and finds them, and those that come after, by lookup
    assert_eq!(add(&mut made, vec![8, 9, 9]), (vec![2, 3, 3], vec![1]));
    assert_eq!(made.ordered_stretches(), None);
    // the groups of the stretches leave with their values, or go into rows
    let mut taken = GroupTable::new(vec![LogicalType::BIGINT]).unwrap();
    add(&mut taken, vec![1, 2, 2]);
    taken.cut();
    add(&mut taken, vec![5]);
    let mut stored = GroupTable::new(vec![LogicalType::BIGINT]).unwrap();
    add(&mut stored, vec![1, 2, 2]);
    add(&mut stored, vec![5]);
    stored.store_ordered().unwrap();
    assert_eq!((stored.len(), stored.ordered_stretches()), (3, None));
    assert_eq!(stored.gather(&[2, 1]).get_value(0, 0), Value::bigint(5));
    let stretches = taken.take_ordered().unwrap();
    assert_eq!(stretches.len(), 2);
    assert_eq!(stretches[0].0, (0..2, (1, 2)));
    assert_eq!(stretches[1].0, (2..3, (5, 5)));
    assert_eq!(stretches[0].1[0].get_value(0, 1), Value::bigint(2));
    assert!(taken.is_empty());
    // a value below the last one: the groups are looked up from there on
    add(&mut table, vec![7, 200]);
    assert_eq!(table.ordered_stretches(), None);
    assert_eq!(table.len(), 27);
    table.clear();
    add(&mut table, vec![4, 4, 6]);
    assert_eq!(table.ordered_stretches(), Some(vec![(0..2, (4, 6))]));
}

/// A table that grows past many groups enters them again: a query stopped meanwhile stops there, with the interrupt
/// error, rather than when every group is in.
#[test]
fn entering_the_groups_stops_with_the_query() {
    let groups = INTERRUPT_EVERY * 2;
    let mut table = GroupTable::new(vec![LogicalType::BIGINT]).unwrap();
    for start in (0..groups).step_by(STANDARD_VECTOR_SIZE) {
        let count = STANDARD_VECTOR_SIZE.min(groups - start);
        let mut numbers = Vector::new(LogicalType::BIGINT, count);
        numbers.prepare_flat(count);
        numbers.data_mut::<i64>()[..count]
            .iter_mut()
            .enumerate()
            .for_each(|(row, value)| *value = (start + row) as i64);
        let chunk = DataChunk::from_columns(vec![numbers], count);
        let hashes = GroupTable::hash(&chunk).unwrap();
        table.find_or_create(&chunk, &hashes).unwrap();
    }
    let handle = crate::execution::interrupt::InterruptHandle::new();
    handle.interrupt();
    let state = crate::execution::interrupt::InterruptState {
        handle: Some(handle),
        ..Default::default()
    };
    let stopped = crate::execution::interrupt::with_state(state, || table.reserve(groups * 4));
    assert_eq!(stopped.unwrap_err().kind, pintaildb_common::ErrorKind::Interrupt);
    // not stopped, it grows
    table.reserve(groups * 4).unwrap();
    assert!(table.capacity() >= groups * 8);
}

/// One column of integers is looked up by its hashes alone: each value is one group, at any size of the table, the
/// NULL is a group of its own, and so is the value that has the hash of the NULL.
#[test]
fn integers_are_found_by_their_hashes() {
    /// the BIGINT whose `murmur64` is `NULL_HASH`
    const LIKE_NULL: i64 = -2930909409056394622;
    let mut numbers: Vec<Option<i64>> = (0..30_000).map(|i: i64| Some((i * 7919) % 10_007 - 5_000)).collect();
    numbers.extend([Some(i64::MIN), Some(i64::MAX), Some(LIKE_NULL), Some(0)]);
    numbers.extend([None, Some(LIKE_NULL), Some(1), None, Some(i64::MAX)]);
    // the values again, and the NULL and the one like it each in a chunk without the other
    numbers.resize(numbers.len().next_multiple_of(STANDARD_VECTOR_SIZE), Some(2));
    numbers.extend([Some(LIKE_NULL); 10]);
    numbers.resize(numbers.len().next_multiple_of(STANDARD_VECTOR_SIZE), Some(3));
    numbers.extend([None; 10]);
    let like_null = DataChunk::from_columns(vec![Vector::constant(&Value::bigint(LIKE_NULL))], 1);
    assert_eq!(GroupTable::hash(&like_null).unwrap(), [NULL_HASH]);
    for ty in [LogicalType::BIGINT, LogicalType::INTEGER, LogicalType::SMALLINT] {
        let mut table = GroupTable::new(vec![ty.clone()]).unwrap();
        assert!(table.hash_is_key);
        let mut expected: std::collections::HashMap<Option<i64>, usize> = std::collections::HashMap::new();
        for values in numbers.chunks(STANDARD_VECTOR_SIZE) {
            // the values that the type has; the others wrap to ones it has
            let values: Vec<Option<i64>> = match ty.id() {
                LogicalTypeId::Integer => values.iter().map(|v| v.map(|v| i64::from(v as i32))).collect(),
                LogicalTypeId::SmallInt => values.iter().map(|v| v.map(|v| i64::from(v as i16))).collect(),
                _ => values.to_vec(),
            };
            let mut column = Vector::new(ty.clone(), values.len());
            for (row, value) in values.iter().enumerate() {
                let value = match (value, ty.id()) {
                    (None, _) => Value::null(ty.clone()),
                    (Some(v), LogicalTypeId::Integer) => Value::integer(*v as i32),
                    (Some(v), LogicalTypeId::SmallInt) => Value::smallint(*v as i16),
                    (Some(v), _) => Value::bigint(*v),
                };
                column.set_value(row, &value).unwrap();
            }
            let chunk = DataChunk::from_columns(vec![column], values.len());
            let hashes = GroupTable::hash(&chunk).unwrap();
            let (ids, new_rows) = table.find_or_create(&chunk, &hashes).unwrap();
            let before = expected.len();
            for (row, value) in values.iter().enumerate() {
                let next = expected.len();
                assert_eq!(ids[row], *expected.entry(*value).or_insert(next), "{ty} {value:?}");
            }
            assert_eq!(new_rows.len(), expected.len() - before);
        }
        assert_eq!(table.len(), expected.len());
        // the values of the groups, in the order of their ids
        let mut id = 0;
        for chunk in table.scan() {
            let hashes = GroupTable::hash(&chunk).unwrap();
            for found in table.hashes()[id..].iter().zip(&hashes) {
                assert_eq!(found.0, found.1);
            }
            id += chunk.len();
        }
        assert_eq!(id, expected.len());
    }
    let two = GroupTable::new(vec![LogicalType::INTEGER, LogicalType::INTEGER]).unwrap();
    let double = GroupTable::new(vec![LogicalType::DOUBLE]).unwrap();
    assert!(!two.hash_is_key && !double.hash_is_key);
}

/// Rows taken without a lookup are each a group, also those of a value the table has; lookups after them, in a
/// table with entries or without, find the groups of those values and make none.
#[test]
fn rows_taken_without_lookup_are_groups_lookups_still_find() {
    let input = chunks(
        &[0, 2],
        &(0..300)
            .map(|i| vec![i % 4, 0, i % 6, 0, 0, 0, 0, 0])
            .collect::<Vec<_>>(),
    );
    let total: usize = input.iter().map(DataChunk::len).sum();
    for indexed in [false, true] {
        let mut table = GroupTable::new(input[0].types()).unwrap();
        let mut groups = 0;
        if indexed {
            let hashes = GroupTable::hash(&input[0]).unwrap();
            table.find_or_create(&input[0], &hashes).unwrap();
            groups = table.len();
        }
        for chunk in &input {
            let (ids, new_rows) = table.append_unlooked(chunk).unwrap();
            assert_eq!(ids, (groups..groups + chunk.len()).collect::<Vec<_>>());
            assert_eq!(new_rows, (0..chunk.len() as u32).collect::<Vec<_>>());
            groups += chunk.len();
        }
        assert_eq!(table.len(), groups);
        let hashes: Vec<u64> = input
            .iter()
            .flat_map(|chunk| GroupTable::hash(chunk).unwrap())
            .collect();
        assert_eq!(&table.hashes()[table.len() - total..], &hashes[..]);
        // every value is there: a lookup makes no group
        for chunk in &input {
            let hashes = GroupTable::hash(chunk).unwrap();
            let (ids, new_rows) = table.find_or_create(chunk, &hashes).unwrap();
            assert!(new_rows.is_empty());
            // each row finds a group of its value
            let found = table.gather(&ids);
            for row in 0..chunk.len() {
                for column in 0..chunk.column_count() {
                    assert_eq!(found.get_value(column, row), chunk.get_value(column, row));
                }
            }
        }
        assert_eq!(table.len(), groups);
    }
}
