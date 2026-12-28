//! `PackedColumn::values`: what a sample reads of a column's blocks (`gpu = 'auto'`, `docs/GPU_DESIGN.md` §12.21) is what a
//! scan gives, however the column is stored.

use pintaildb_common::STANDARD_VECTOR_SIZE;
use pintaildb_common::types::LogicalTypeId;
use pintaildb_database::{ClientContext, DatabaseInstance};
use pintaildb_gpu::scan::{DOUBLE_ROWS, double_key};

#[test]
fn packed_values_are_the_columns() {
    let path = std::env::temp_dir().join(format!("pintaildb-packed-values-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    // packed; around a base below 0; of nearly 64 bits; rising by as much each row, and by a little more or less; runs, short
    // and long ones; one value; with NULLs
    let columns = [
        "(hash(i) % 5000)::INTEGER",
        "(hash(i, 1) % 200)::INTEGER - 1000000",
        "(hash(i, 2) // 4)::BIGINT - 2000000000000000000",
        "i * 3 - 7",
        "i * 100 + (hash(i, 3) % 50)::BIGINT",
        "(hash(i // 50) % 100000)::INTEGER",
        "(i // 5000)::INTEGER",
        "42::SMALLINT",
        "CASE WHEN hash(i, 4) % 5 > 0 THEN (hash(i, 5) % 100)::TINYINT END",
        "(hash(i, 6) % 2 = 0)",
        // numbers: decimals, among them some that are none, runs of one, and one value
        "((hash(i, 7) % 2000001)::BIGINT - 1000000)::DOUBLE / 1000",
        "CASE hash(i, 8) % 3000 WHEN 0 THEN 'nan'::DOUBLE WHEN 1 THEN '-inf'::DOUBLE WHEN 2 THEN sqrt(i) ELSE (hash(i, 9) % 1000000)::DOUBLE / 10 END",
        "(i // 700)::DOUBLE + 0.1",
        "2.75::DOUBLE",
    ];
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        let list: Vec<String> = columns
            .iter()
            .enumerate()
            .map(|(c, sql)| format!("{sql} AS c{c}"))
            .collect();
        for sql in [
            &format!("CREATE TABLE t AS SELECT {} FROM range(250000) r(i)", list.join(", ")),
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    let source = db
        .catalog
        .get_table(None, "t")
        .unwrap()
        .source()
        .expect("a table in a file");
    for (c, sql) in columns.iter().enumerate() {
        let mut read = 0;
        for group in 0..source.group_count() {
            let Some(packed) = source.packed_column(group, c, 256).unwrap() else {
                continue;
            };
            let rows = source.group_rows(group);
            let expected = source.read_group(group, &[c]).unwrap();
            // of numbers, half as many are together
            let double = expected.column(0).logical_type().id() == LogicalTypeId::Double;
            let size = if double { DOUBLE_ROWS } else { STANDARD_VECTOR_SIZE };
            for vector in 0..packed.vectors.len() {
                let first = vector * size;
                // a part of a vector as well as all of it
                let count = size.min(rows - first);
                let count = if vector % 2 == 0 { count } else { count.min(300) };
                let values = packed.values(vector, count).expect("values in the blocks");
                assert_eq!(values.len(), count);
                for (at, value) in values.into_iter().enumerate() {
                    let expected = expected.column(0).get_value(first + at);
                    // what is there for a NULL says nothing
                    if !expected.is_null() {
                        let expected = match expected.try_to_string().unwrap().as_str() {
                            "true" => 1,
                            "false" => 0,
                            number if double => double_key(number.parse().unwrap()),
                            number => number.parse::<i64>().unwrap(),
                        };
                        assert_eq!(value, expected, "{sql}: row {}", first + at);
                    }
                }
                read += 1;
            }
            assert!(packed.values(packed.vectors.len(), 1).is_none());
        }
        // values of 62 bits are stored as they are, in blocks that end within a vector: only the last ones can be read there
        let least = if c == 2 { 1 } else { 50 };
        assert!(read >= least, "{sql}: {read} vectors were read");
        println!("{sql}: {read} vectors");
    }
    drop((source, db));
    let _ = std::fs::remove_file(&path);
}
