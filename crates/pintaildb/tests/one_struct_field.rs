//! A query that reads only some fields of a STRUCT column reads those from a database file, not the whole column. The rows
//! must be those of the same table in memory: for fields of each kind of storage, of STRUCTs in STRUCTs, with NULLs at
//! every level, where the column is read as a whole too, and where rows were deleted, changed or added.

use pintaildb::{Connection, Database};

/// Enough rows for threads to share a scan, in row groups of [`GROUP`].
const ROWS: usize = 70_000;
const GROUP: usize = 20_480;

const TYPE: &str = "STRUCT(n INTEGER, few INTEGER, same BIGINT, d DOUBLE, t VARCHAR, u VARCHAR, b BOOLEAN, l VARCHAR[], \
                    s STRUCT(x BIGINT, y STRUCT(z VARCHAR, w INTEGER)), a INTEGER[3])";

/// What queries read of `s`: fields, casts of them, some of them twice.
const FIELDS: [&str; 14] = [
    "s.n",
    "s.few",
    "s.same",
    "s.d",
    "s.t",
    "s.u",
    "s.b",
    "s.l",
    "s.s.x",
    "s.s.y",
    "s.s.y.z",
    "s.a",
    "s.n::VARCHAR",
    "(s.t, s.s.y.w::DOUBLE, s.t)",
];

const FILTERS: [&str; 8] = [
    "true",
    "i % 1000 = 0",
    "i % 60 = 7",
    "i % 100 < 97",
    "i BETWEEN 20470 AND 20490",
    "s.few = 3",
    "s.n > 40000 AND s.t LIKE '%7'",
    "s IS NULL",
];

/// Filters that compute with fields: of each kind, several, beside other columns, and beside the whole STRUCT.
const COMPUTED: [&str; 14] = [
    "s.n % 10 = 0",
    "s.n % 2000 = 7",
    "s.t LIKE '%7'",
    "s.t IS NULL",
    "s.d * 2 > 1000",
    "NOT s.b",
    "len(s.l) = 2 AND s.l[1] LIKE '%9'",
    "s.a[1] % 7 = 1",
    "s.s.y.w % 5 = 0 AND s.s.y.z LIKE '%1' AND i % 2 = 0",
    "s.s.y IS NULL",
    "s.same + s.few = 44 OR s.u = 'one of few 3'",
    "s.n % 5 = 0 AND s IS NOT NULL",
    "s.n BETWEEN 100 AND 30000 AND s.n % 9 = 1 AND s.few >= 2",
    "hash(s.t) % 3 = 0 AND s.n + i > 50000",
];

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// The rows of `t`, with the STRUCT itself NULL in some if `nulls`, and all its fields in others.
fn create(nulls: bool) -> String {
    let null = |every: usize, value: &str| match nulls {
        true => format!("CASE WHEN i % {every} != 0 THEN {value} END"),
        false => value.to_string(),
    };
    let value = format!(
        "{{'n': {}, 'few': {}, 'same': {}, 'd': {}, 't': {}, 'u': {}, 'b': {}, 'l': {}, 's': {}, 'a': {}}}",
        null(7, "i"),
        null(3, "i // 5000"),
        "42",
        null(5, "i % 5000 / 4"),
        null(3, "'the text of row ' || i"),
        null(9, "'one of few ' || i % 30"),
        null(17, "i % 3 = 0"),
        null(13, "['an element ' || i % 700, NULL]"),
        null(
            5,
            &format!(
                "{{'x': i * 3, 'y': {}}}",
                null(4, "{'z': 'deep ' || i % 900, 'w': i % 77}")
            )
        ),
        null(6, "[i, NULL, 3]"),
    );
    format!(
        "CREATE TABLE t AS SELECT i, ({})::{TYPE} AS s FROM range({ROWS}) r(i)",
        null(11, &value)
    )
}

/// The same answers from both tables, for each field alone, for several of them, and for some beside the whole column.
fn same(file: &mut Connection, memory: &mut Connection, step: &str) {
    let of_field = |field: &str| format!("(count({field}), bit_xor(hash(i, ({field})::VARCHAR)))");
    // each field alone where all rows are read and where few are; elsewhere all of them at once
    let alone = FIELDS.iter().flat_map(|field| {
        ["true", "i % 60 = 7"].map(|filter| format!("SELECT {} FROM t WHERE {filter}", of_field(field)))
    });
    let all = FIELDS.map(of_field).join(", ");
    let several = FILTERS.iter().flat_map(|filter| {
        [
            format!("SELECT ({all}) FROM t WHERE {filter}"),
            format!("SELECT (bit_xor(hash(i, s.n, s::VARCHAR)), max(s.d), min(s.t)) FROM t WHERE {filter}"),
        ]
    });
    // the rows alone, then with a field the filter may read too, and with the whole column
    let computed = COMPUTED.iter().flat_map(|filter| {
        [
            format!("SELECT count(*) FROM t WHERE {filter}"),
            format!("SELECT bit_xor(hash(i, s.n, s.t, s.u::VARCHAR)) FROM t WHERE {filter}"),
            format!("SELECT bit_xor(hash(i, s::VARCHAR)) FROM t WHERE {filter}"),
        ]
    });
    let others = [
        "SELECT list(f ORDER BY i) FROM (SELECT i, s.t AS f FROM t LIMIT 9 OFFSET 20475)",
        "SELECT list((f, g)) FROM (SELECT s.s.y.z AS f, s.n AS g FROM t ORDER BY s.n DESC NULLS LAST, i LIMIT 20)",
        "SELECT count(*) FROM t a JOIN t b ON a.s.n = b.s.s.x WHERE a.i < 9000",
        "SELECT list(f ORDER BY f) FROM (SELECT DISTINCT s.few AS f FROM t)",
    ];
    for sql in alone.chain(several).chain(computed).chain(others.map(String::from)) {
        let expected = one(memory, &sql);
        for threads in [1, 16] {
            run(file, &format!("SET threads = {threads}"));
            let stored = one(file, &sql);
            assert!(
                stored == expected,
                "{step}, {threads} threads: {sql}\n{stored}\nbut in memory\n{expected}"
            );
        }
    }
}

fn compare(name: &str, version: &str, nulls: bool, changes: bool) {
    let directory = std::env::temp_dir().join(format!("pintail-struct-field-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&directory).ok();
    std::fs::create_dir_all(&directory).unwrap();
    let attach = format!(
        "ATTACH '{}' AS f (STORAGE_VERSION '{version}', ROW_GROUP_SIZE {GROUP})",
        directory.join("t.db").display()
    );
    let mut file = Database::open_in_memory().unwrap().connect().unwrap();
    let mut memory = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut file, &attach);
    run(&mut file, "USE f");
    for connection in [&mut file, &mut memory] {
        run(connection, &create(nulls));
    }
    let reopen = |file: &mut Connection| {
        for sql in ["CHECKPOINT f", "USE memory", "DETACH f", &attach, "USE f"] {
            run(file, sql);
        }
    };
    reopen(&mut file);
    same(&mut file, &mut memory, name);
    if changes {
        for (step, sql) in [
            (
                "rows added",
                "INSERT INTO t SELECT i + 200000, s FROM t WHERE i % 40 = 1",
            ),
            ("a column added", "ALTER TABLE t ADD COLUMN more INTEGER DEFAULT 5"),
            ("STRUCTs changed", "UPDATE t SET s = NULL WHERE i % 500 = 1"),
            ("rows deleted", "DELETE FROM t WHERE i % 90 = 2"),
        ] {
            for connection in [&mut file, &mut memory] {
                run(connection, sql);
            }
            same(&mut file, &mut memory, step);
        }
        reopen(&mut file);
        same(&mut file, &mut memory, "all of these saved");
    }
    drop((file, memory));
    std::fs::remove_dir_all(&directory).ok();
}

#[test]
fn fields_without_nulls() {
    compare("plain", "v2.0.0", false, false);
}

#[test]
fn fields_with_nulls_and_changes() {
    compare("nulls", "v2.0.0", true, true);
}

#[test]
fn fields_in_older_files() {
    compare("older", "v1.0.0", true, false);
}

/// NULL texts in a file that the C++ baseline wrote: the texts of a segment have an entry for the NULLs, and nothing else
/// in the file says which rows those are.
#[test]
fn null_texts_in_a_file_of_the_baseline() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/nested_null_texts.db");
    let mut file = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut file, &format!("ATTACH '{fixture}' AS f (READ_ONLY)"));
    // what the file was made from
    let expected = "(SELECT i,
         CASE WHEN i % 11 <> 0 THEN [CASE WHEN (i + k) % 3 <> 0 THEN 'text ' || (i * 3 + k) % 700 END FOR k IN range(i % 4)] END AS l,
         CASE WHEN i % 13 <> 0 THEN {'a': CASE WHEN i % 5 <> 0 THEN 'field ' || i % 900 END, 'b': CASE WHEN i % 7 <> 0 THEN i END,
              'c': {'d': CASE WHEN i % 2 = 0 THEN 'inner ' || i % 50 END}} END AS s,
         CASE WHEN i % 9 <> 0 THEN 'plain ' || i % 800 END AS v
         FROM range(6000) r(i))";
    for threads in [1, 16] {
        run(&mut file, &format!("SET threads = {threads}"));
        for value in ["l", "l[2]", "s", "s.a", "s.b", "s.c", "s.c.d", "v"] {
            for filter in [
                "true",
                "i % 100 = 0",
                "i % 30 = 5",
                "i % 10 <> 3",
                "i BETWEEN 2040 AND 2060",
                "s.b % 10 = 0",
                "s.a LIKE '%1' OR s.c.d IS NULL",
            ] {
                let of = |table: &str| format!("SELECT list({value} ORDER BY i) FROM {table} t WHERE {filter}");
                let (stored, made) = (one(&mut file, &of("f.t")), one(&mut file, &of(expected)));
                assert!(
                    stored == made,
                    "{threads} threads: {value} WHERE {filter}\n{stored:.300}\nbut\n{made:.300}"
                );
            }
        }
    }
}
