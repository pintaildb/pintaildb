//! The argument types that `bit_and`, `bit_or`, `bit_xor` and `sum_no_overflow` take, in a query, over a window and
//! over a list. The results are those of the C++ baseline.

use pintaildb::{Connection, Database};

/// The rows of `sql`, or its error.
fn run(connection: &mut Connection, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let result = connection.query(sql).map_err(|error| error.to_string())?;
    let text = |column, row| result.value(column, row).try_to_string().unwrap_or("NULL".into());
    let columns = result.column_count();
    Ok((0..result.row_count())
        .map(|row| (0..columns).map(|column| text(column, row)).collect())
        .collect())
}

fn connect() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

#[test]
fn bit_aggregates_refuse_other_types() {
    let mut c = connect();
    for (value, ty) in [
        ("1.5", "DECIMAL(2,1)"),
        ("DATE '2020-01-01'", "DATE"),
        ("TIMESTAMP '2020-01-01'", "TIMESTAMP"),
        ("'10:00:00+01'::TIMETZ", "TIME WITH TIME ZONE"),
        ("'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::UUID", "UUID"),
        ("1::DOUBLE", "DOUBLE"),
        ("true", "BOOLEAN"),
        ("[1]", "INTEGER[]"),
    ] {
        for name in ["bit_and", "bit_or", "bit_xor"] {
            let message = format!("No function matches the given name and argument types '{name}({ty})'");
            for sql in [
                format!("SELECT {name}(x) FROM (SELECT {value} AS x)"),
                format!("SELECT {name}(x) OVER () FROM (SELECT {value} AS x)"),
                format!("SELECT list_{name}([{value}])"),
                format!("SELECT list_aggr([{value}], '{name}')"),
            ] {
                let error = run(&mut c, &sql).expect_err(&sql);
                assert!(
                    error.contains("Binder Error") && error.contains(&message),
                    "{sql}: {error}"
                );
            }
        }
    }
    // a text is no number, in a column or a list
    for sql in [
        "SELECT bit_or(x) FROM (VALUES ('5')) t(x)",
        "SELECT bit_or('5')",
        "SELECT list_bit_or(['5', '8'])",
    ] {
        let error = run(&mut c, sql).expect_err(sql);
        assert!(error.contains("Binder Error"), "{sql}: {error}");
    }
}

#[test]
fn bit_aggregates_of_integers_and_bits() {
    let mut c = connect();
    for (sql, expected) in [
        ("SELECT bit_and(5), typeof(bit_and(5))", ["5", "INTEGER"]),
        ("SELECT bit_and(NULL), typeof(bit_and(NULL))", ["NULL", "BIGINT"]),
        ("SELECT list_bit_or([]), typeof(list_bit_or([]))", ["NULL", "BIGINT"]),
        (
            "SELECT bit_or(x), typeof(bit_or(x)) FROM (VALUES (5::VARIANT), (8::VARIANT)) t(x)",
            ["13", "BIGINT"],
        ),
        (
            "SELECT bit_xor(x), typeof(bit_xor(x)) FROM (VALUES (5::UHUGEINT), (4)) t(x)",
            ["1", "UHUGEINT"],
        ),
        (
            "SELECT list_bit_or(['101'::BIT, '010'::BIT]), typeof(list_bit_or(['101'::BIT]))",
            ["111", "BIT"],
        ),
        (
            "SELECT list_bit_xor([1, 2]::UTINYINT[]), typeof(list_bit_xor([1, 2]::UTINYINT[]))",
            ["3", "UTINYINT"],
        ),
    ] {
        assert_eq!(
            run(&mut c, sql).as_deref(),
            Ok([expected.map(String::from).to_vec()].as_slice()),
            "{sql}"
        );
    }
}

#[test]
fn sum_no_overflow_of_wide_integers() {
    let mut c = connect();
    for (value, expected) in [
        ("5::HUGEINT), (7", ["12", "HUGEINT"]),
        (
            "5::UBIGINT), (18446744073709551615",
            ["18446744073709551620", "HUGEINT"],
        ),
        ("5::UHUGEINT), (7", ["12.0", "DOUBLE"]),
        ("5::TINYINT), (7::TINYINT", ["12", "HUGEINT"]),
        ("1.5), (2.5", ["4.0", "DECIMAL(38,1)"]),
    ] {
        let sql = format!("SELECT sum_no_overflow(x), typeof(sum_no_overflow(x)) FROM (VALUES ({value})) t(x)");
        assert_eq!(
            run(&mut c, &sql).as_deref(),
            Ok([expected.map(String::from).to_vec()].as_slice()),
            "{sql}"
        );
    }
    for (sql, expected) in [
        ("SELECT list_aggr([5::HUGEINT, 7], 'sum_no_overflow')", vec!["12"]),
        ("SELECT list_aggr([5::UBIGINT, 7], 'sum_no_overflow')", vec!["12"]),
        (
            "SELECT sum_no_overflow(DISTINCT x) FROM (VALUES (5::UBIGINT), (7), (7)) t(x)",
            vec!["12"],
        ),
        (
            "SELECT sum_no_overflow(x) OVER (ORDER BY x) FROM (VALUES (5::HUGEINT), (7)) t(x) ORDER BY 1",
            vec!["5", "12"],
        ),
    ] {
        let rows: Vec<Vec<String>> = expected.iter().map(|value| vec![value.to_string()]).collect();
        assert_eq!(run(&mut c, sql), Ok(rows), "{sql}");
    }
    let past = "SELECT sum_no_overflow(x) FROM (VALUES (170141183460469231731687303715884105727::HUGEINT), (1)) t(x)";
    let error = run(&mut c, past).expect_err(past);
    assert!(error.contains("Out of Range Error"), "{error}");
    for ty in ["DOUBLE", "VARCHAR", "BOOLEAN", "DATE"] {
        let sql = format!("SELECT sum_no_overflow(NULL::{ty})");
        let error = run(&mut c, &sql).expect_err(&sql);
        assert!(error.contains("Binder Error"), "{sql}: {error}");
    }
}

/// A copy of `fixtures/bit_aggregates.db`, which version 0.2.3 wrote (`bit_aggregates.sql`): it uses the bit aggregates
/// over DECIMAL, which they took then.
fn old_file(name: &str) -> std::path::PathBuf {
    let directory = std::env::temp_dir().join(format!("pintail-bits-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("old.db");
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/bit_aggregates.db");
    std::fs::copy(fixture, &path).unwrap();
    path
}

fn open(path: &std::path::Path) -> Connection {
    Database::open(path, false).unwrap().connect().unwrap()
}

fn text(connection: &mut Connection, sql: &str) -> String {
    let rows = run(connection, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    rows.iter().map(|row| row.join("|")).collect::<Vec<_>>().join(" ")
}

#[test]
fn files_that_use_refused_types_still_open() {
    let path = old_file("open");
    // as the file is, and as this version writes it
    for _ in 0..2 {
        let mut c = open(&path);
        for (sql, expected) in [
            ("FROM of_integers ORDER BY g", "1|13 2|12"),
            ("SELECT count(*) FROM t", "3"),
            ("SELECT bits(i) FROM t", "0"),
            ("FROM generated", "1|[5, 8]|13"),
            ("SELECT n FROM generated WHERE bits = 13", "1"),
            ("FROM checked", "1|[5, 8]"),
            ("FROM defaulted", "1|13"),
            ("FROM indexed ORDER BY n", "1|[5, 8] 2|[2]"),
            (
                "SELECT g, finalize(a), finalize(o), finalize(s), finalize(n) FROM states ORDER BY g",
                "1|1|13|13|14 2|12|12|12|12",
            ),
            (
                "SELECT finalize(combine_aggr(a)), finalize(combine_aggr(o)) FROM states",
                "0|13",
            ),
            ("SELECT g, finalize(s) FROM decimal_states ORDER BY g", "1|13 2|12"),
        ] {
            assert_eq!(text(&mut c, sql), expected, "{sql}");
        }
        // what holds no data and names such a type fails when it is used, and so does a new definition
        for sql in [
            "FROM of_decimals",
            "FROM of_lists",
            "FROM bits_table()",
            "SELECT bits(d) FROM t",
            "SELECT list_bit_or(ds) FROM generated",
            "FROM indexed WHERE list_bit_or(ds) = 13",
            "CREATE TABLE more (ds DECIMAL(4,0)[], bits DECIMAL(4,0) GENERATED ALWAYS AS (list_bit_or(ds)))",
            "CREATE TABLE more (ds DECIMAL(4,0)[], CHECK (list_bit_or(ds) > 9))",
        ] {
            let error = run(&mut c, sql).expect_err(sql);
            assert!(
                error.contains("No function matches the given name and argument types 'bit_"),
                "{sql}: {error}"
            );
        }
        // so that the file is written again
        text(&mut c, "INSERT INTO t (g) VALUES (3)");
        text(&mut c, "DELETE FROM t WHERE g = 3");
        text(&mut c, "CHECKPOINT");
    }
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn tables_of_older_files_keep_their_rules() {
    let path = old_file("rules");
    {
        let mut c = open(&path);
        // left in the log, for the next open to replay
        text(&mut c, "SET wal_autocheckpoint = '1TB'");
        text(&mut c, "SET debug_skip_checkpoint_on_commit = true");
        text(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
        text(&mut c, "INSERT INTO generated (n, ds) VALUES (2, [2])");
        text(&mut c, "INSERT INTO checked VALUES (2, [8, 4])");
        let error = run(&mut c, "INSERT INTO checked VALUES (3, [1])").expect_err("the CHECK does not hold");
        assert!(error.contains("CHECK constraint failed"), "{error}");
        text(&mut c, "INSERT INTO defaulted (n) VALUES (2)");
        text(&mut c, "INSERT INTO indexed VALUES (3, [4])");
        text(&mut c, "UPDATE indexed SET ds = [1] WHERE n = 2");
        text(&mut c, "DELETE FROM indexed WHERE n = 1");
        text(&mut c, "ALTER TABLE checked ADD COLUMN more INTEGER");
        // a trigger sees the generated column of the new rows
        text(&mut c, "CREATE TABLE seen (bits DECIMAL(4,0))");
        text(
            &mut c,
            "CREATE TRIGGER see AFTER INSERT ON generated REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT \
             INSERT INTO seen SELECT bits FROM new_rows",
        );
        text(&mut c, "INSERT INTO generated (n, ds) VALUES (3, [1, 4])");
        assert_eq!(text(&mut c, "FROM seen"), "5");
    }
    assert!(path.with_extension("db.wal").exists(), "there is a log to replay");
    for _ in 0..2 {
        let mut c = open(&path);
        for (sql, expected) in [
            ("FROM generated ORDER BY n", "1|[5, 8]|13 2|[2]|2 3|[1, 4]|5"),
            ("FROM checked ORDER BY n", "1|[5, 8]|NULL 2|[8, 4]|NULL"),
            ("FROM defaulted ORDER BY n", "1|13 2|13"),
            ("FROM indexed ORDER BY n", "2|[1] 3|[4]"),
        ] {
            assert_eq!(text(&mut c, sql), expected, "{sql}");
        }
        text(&mut c, "CHECKPOINT");
    }
    let mut c = open(&path);
    // the rows can be taken out
    let copy = path.with_file_name("generated.csv");
    text(&mut c, &format!("COPY generated TO '{}'", copy.display()));
    let copied = std::fs::read_to_string(&copy).unwrap();
    assert_eq!(copied, "n,ds,bits\n1,\"[5, 8]\",13\n2,[2],2\n3,\"[1, 4]\",5\n");
    let exported = path.with_file_name("exported");
    text(&mut c, &format!("EXPORT DATABASE '{}'", exported.display()));
    assert!(exported.join("schema.sql").exists());
    // and what names the aggregate can be dropped
    for sql in [
        "DROP TRIGGER see ON generated",
        "DROP INDEX of_ds",
        "ALTER TABLE generated DROP COLUMN bits",
        "DROP TABLE checked",
        "DROP VIEW of_decimals",
        "DROP TABLE decimal_states",
    ] {
        text(&mut c, sql);
    }
    drop(c);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
