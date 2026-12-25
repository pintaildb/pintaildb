//! Filters on the elements of LIST, ARRAY and MAP columns skip the row groups whose elements rule them out. What is known
//! of the elements comes from the statistics of a file where they tell, and from the elements where they don't (texts that
//! are cut, rows that were deleted or changed): a table in a file has to skip the row groups that it skips in memory, and
//! give the same rows.

use pintaildb::{Connection, Database};

const GROUP: usize = 2048;
const GROUPS: usize = 6;

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect()
        })
        .collect()
}

fn one(connection: &mut Connection, sql: &str) -> String {
    rows(connection, sql).remove(0).remove(0)
}

/// How many row groups a query scans of the table it reads, as its plan says: none if the plan does without the table.
fn scanned(connection: &mut Connection, sql: &str) -> usize {
    let plan = rows(connection, &format!("EXPLAIN ANALYZE {sql}")).concat().concat();
    let Some((_, rest)) = plan.split_once("Row Groups Scanned: ") else {
        assert!(plan.contains("Empty Result"), "{sql}\n{plan}");
        return 0;
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap_or_else(|_| panic!("{sql}\n{plan}"))
}

struct Case {
    name: &'static str,
    ty: &'static str,
    /// element `@` of row `i`, which grows with the row group `i // 2048`
    element: &'static str,
    /// a value that only row group 3 may hold, and one that none holds
    probes: [&'static str; 2],
}

const CASES: [Case; 9] = [
    Case {
        name: "integers",
        ty: "INTEGER",
        element: "i // 2048 * 1000 + (i * 7 + @) % 900",
        probes: ["3005", "950"],
    },
    Case {
        name: "doubles",
        ty: "DOUBLE",
        element: "CASE WHEN i // 2048 = 5 AND i % 9 = 0 THEN 'nan'::DOUBLE WHEN i // 2048 = 0 AND i % 5 = 0 THEN -0.0 \
                  ELSE i // 2048 * 1000 + (i * 7 + @) % 900 END",
        probes: ["3005", "'nan'::DOUBLE"],
    },
    Case {
        name: "decimals",
        ty: "DECIMAL(9, 2)",
        element: "i // 2048 * 1000 + ((i * 7 + @) % 900) / 4",
        probes: ["3005", "950"],
    },
    Case {
        name: "dates",
        ty: "DATE",
        element: "DATE '2000-01-01' + (i // 2048 * 1000 + (i * 7 + @) % 900)::INTEGER",
        probes: ["DATE '2000-01-01' + 3005", "DATE '1999-01-01'"],
    },
    Case {
        name: "booleans",
        ty: "BOOLEAN",
        element: "i // 2048 = 3 AND i % 2 = 0",
        probes: ["true", "false"],
    },
    Case {
        name: "short texts",
        ty: "VARCHAR",
        element: "chr((97 + i // 2048)::INTEGER) || (i * 7 + @) % 900",
        probes: ["'d5'", "'zz'"],
    },
    Case {
        name: "long texts",
        ty: "VARCHAR",
        element: "chr((97 + i // 2048)::INTEGER) || ' text past twelve bytes ' || (i * 7 + @) % 900",
        probes: ["'d text past twelve bytes 5'", "'zz'"],
    },
    Case {
        name: "texts by nocase",
        ty: "VARCHAR COLLATE nocase",
        element: "CASE WHEN i % 2 = 0 THEN upper(chr((97 + i // 2048)::INTEGER)) ELSE chr((97 + i // 2048)::INTEGER) END \
                  || (i * 7 + @) % 900",
        probes: ["'d5'", "'zz'"],
    },
    Case {
        name: "intervals",
        ty: "INTERVAL",
        element: "to_days((i // 2048 * 1000 + (i * 7 + @) % 900)::INTEGER)",
        probes: ["INTERVAL 3005 DAY", "INTERVAL 950 DAY"],
    },
];

/// The columns `l`, `a` and `m` of a case: lists of no to three elements, arrays of two and maps, with NULLs among the
/// rows and the elements in some row groups if `nulls`; the lists of row group 4 are all empty.
fn columns(case: &Case, nulls: bool) -> String {
    let element = |k: usize| {
        let element = case.element.replace('@', &k.to_string());
        if nulls {
            format!(
                "(CASE WHEN i // 2048 % 2 = 1 AND (i + {k}) % 11 = 0 THEN NULL ELSE {element} END)::{}",
                case.ty
            )
        } else {
            format!("({element})::{}", case.ty)
        }
    };
    let null = if nulls {
        "i // 2048 % 3 = 1 AND i % 13 = 0"
    } else {
        "false"
    };
    let (x, y, z) = (element(0), element(1), element(2));
    format!(
        "CASE WHEN {null} THEN NULL WHEN i // 2048 = 4 THEN [] ELSE [{x}, {y}, {z}][:i % 4] END AS l, \
         CASE WHEN {null} THEN NULL ELSE array_value({x}, {y}) END AS a, \
         CASE WHEN {null} THEN NULL ELSE MAP {{1: {x}, 2: {y}}} END AS m"
    )
}

/// Compares the table `t` of `file` and `memory`: what filters find, and the row groups they read.
fn compare(what: &str, file: &mut Connection, memory: &mut Connection, case: &Case, same_groups: bool) {
    let mut skipped = false;
    // what changed rows do is the same for each value
    let probes = if same_groups {
        &case.probes[..]
    } else {
        &case.probes[..1]
    };
    for probe in probes {
        for filter in [
            format!("list_contains(l, {probe})"),
            format!("list_contains(a, {probe})"),
            format!("list_contains(map_values(m), {probe})"),
            format!("list_position(l, {probe}) = 1"),
            format!("l[1] = {probe}"),
            format!("a[2] > {probe}"),
            format!("m[1] < {probe}"),
            "l IS NULL".into(),
            "a IS NOT NULL".into(),
            "len(l) = 3".into(),
            "len(l) = 0".into(),
            "l = []".into(),
        ] {
            let sql = format!("SELECT count(*), sum(i) FROM t WHERE {filter}");
            let unfiltered = format!("SELECT count(*) FILTER ({filter}), sum(i) FILTER ({filter}) FROM t");
            let expected = rows(memory, &unfiltered);
            assert_eq!(rows(memory, &sql), expected, "{what}, in memory: {sql}");
            assert_eq!(rows(file, &sql), expected, "{what}, in a file: {sql}");
            if same_groups {
                let in_file = scanned(file, &sql);
                assert_eq!(in_file, scanned(memory, &sql), "{what}: {sql}");
                skipped |= in_file <= 1;
            }
        }
    }
    // the elements of texts in both cases don't rule out row groups where the case doesn't count
    let may_skip = same_groups && !case.ty.contains("COLLATE");
    assert!(skipped || !may_skip, "{what}: no filter skips row groups");
}

#[test]
fn a_file_skips_the_row_groups_that_memory_skips() {
    let directory = std::env::temp_dir().join(format!("pintail_nested_zones_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    for case in &CASES {
        for nulls in [false, true] {
            let what = format!("{}{}", case.name, if nulls { " with NULLs" } else { "" });
            let path = directory.join("nested.db");
            let _ = std::fs::remove_file(&path);
            let open = |target: &str| {
                let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
                rows(
                    &mut connection,
                    &format!("ATTACH '{target}' AS f (ROW_GROUP_SIZE {GROUP})"),
                );
                rows(&mut connection, "USE f");
                connection
            };
            let path = path.display().to_string();
            let (mut file, mut memory) = (open(&path), open(":memory:"));
            let create = format!(
                "CREATE TABLE t AS SELECT i, {} FROM range({}) r(i)",
                columns(case, nulls),
                GROUP * GROUPS - 100
            );
            for connection in [&mut file, &mut memory] {
                rows(connection, &create);
            }
            rows(&mut file, "CHECKPOINT");
            drop(file);
            let mut file = open(&path);
            compare(&what, &mut file, &mut memory, case, true);
            if !nulls {
                continue;
            }
            // rows changed, added and deleted, some with the bounds of their row group, before and after a checkpoint
            for (change, sql) in [
                (
                    "rows added",
                    "INSERT INTO t SELECT i + 100000, l, a, m FROM t WHERE i < 3000".to_string(),
                ),
                (
                    "rows updated",
                    format!(
                        "UPDATE t SET l = [{0}], a = [{0}, {0}] WHERE i % 2048 = 77",
                        case.probes[0]
                    ),
                ),
                ("last rows deleted", "DELETE FROM t WHERE i > 102000".to_string()),
                (
                    "rows deleted",
                    "DELETE FROM t WHERE i % 5 = 0 OR i // 2048 = 1".to_string(),
                ),
            ] {
                for connection in [&mut file, &mut memory] {
                    rows(connection, &sql);
                }
                compare(&format!("{what}, {change}"), &mut file, &mut memory, case, false);
                rows(&mut file, "CHECKPOINT");
                drop(file);
                file = open(&path);
                compare(
                    &format!("{what}, {change}, reopened"),
                    &mut file,
                    &mut memory,
                    case,
                    false,
                );
            }
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
}

/// A list column with NULLs in it isn't a column of only NULLs: filters by the length of its lists find their rows.
#[test]
fn lengths_of_lists_beside_nulls() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE t AS SELECT i, CASE WHEN i % 10 != 0 THEN [i, i + 1, i + 2] END AS l FROM range(300000) r(i)",
    );
    for filter in [
        "len(l) = 3",
        "len(l) > 2",
        "list_sum(l) >= 0",
        "list_reverse(l)[1] >= 0",
    ] {
        let sql = format!("SELECT count(*) FROM t WHERE {filter}");
        assert_eq!(one(&mut connection, &sql), "270000", "{sql}");
    }
}

/// Elements that have no bounds (lists and structs), and texts around the length that the statistics of a file cut them
/// to: filters find what they find without the statistics of the scan.
#[test]
fn elements_without_bounds_and_cut_texts() {
    let directory = std::env::temp_dir().join(format!("pintail_nested_zones_cut_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("nested.db");
    let _ = std::fs::remove_file(&path);
    let open = || {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        let attach = format!("ATTACH '{}' AS f (ROW_GROUP_SIZE {GROUP})", path.display());
        rows(&mut connection, &attach);
        rows(&mut connection, "USE f");
        connection
    };
    let mut connection = open();
    // 11, 12 and 13 bytes that start alike, and more
    rows(
        &mut connection,
        &format!(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % 17 != 0 THEN [[i, i + 1], []] END AS lists, \
             [{{'x': i, 'y': 'y' || i}}, NULL] AS structs, \
             [left('abcdefghijklmnopq', (11 + i // {GROUP})::INTEGER)] AS texts, \
             MAP {{i: [i]}} AS maps FROM range({}) r(i)",
            GROUP * GROUPS
        ),
    );
    let filters = [
        "list_contains(lists, [5000, 5001])",
        "list_contains(lists, [])",
        "lists[1] = [5000, 5001]",
        "lists[1][2] = 5001",
        "lists IS NULL",
        "len(lists) = 2",
        "structs[1].x = 5000",
        "structs[2] IS NULL",
        "list_contains(structs, {'x': 5000, 'y': 'y5000'})",
        "map_values(maps)[1] = [5000]",
        "list_contains(texts, 'abcdefghijk')",
        "list_contains(texts, 'abcdefghijkl')",
        "list_contains(texts, 'abcdefghijklm')",
        "list_contains(texts, 'abcdefghijklmnop')",
        "list_contains(texts, 'abcdefghijkz')",
        "texts[1] > 'abcdefghijkl'",
        "texts[1] = 'abcdefghijklmn'",
        "texts[1] < 'abcdefghijkl'",
        "list_position(texts, 'abcdefghijklm') = 1",
    ];
    for reopened in [false, true] {
        if reopened {
            rows(&mut connection, "CHECKPOINT");
            drop(connection);
            connection = open();
        }
        for filter in filters {
            let with = |optimizers: &str, connection: &mut Connection| {
                rows(connection, &format!("SET disabled_optimizers = '{optimizers}'"));
                rows(connection, &format!("SELECT count(*), sum(i) FROM t WHERE {filter}"))
            };
            let unfiltered = format!("SELECT count(*) FILTER ({filter}), sum(i) FILTER ({filter}) FROM t");
            let expected = rows(&mut connection, &unfiltered);
            assert_eq!(with("", &mut connection), expected, "{filter}, reopened: {reopened}");
            assert_eq!(
                with("statistics_propagation", &mut connection),
                expected,
                "{filter} without statistics, reopened: {reopened}"
            );
        }
        rows(&mut connection, "SET disabled_optimizers = ''");
    }
    drop(connection);
    let _ = std::fs::remove_dir_all(&directory);
}
