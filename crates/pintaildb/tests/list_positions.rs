//! Where the lists of a column end in the column of their elements, as a file has it: compressed as numbers are, and read
//! back as the same lists.

use pintaildb::{Connection, Database};

/// More rows than a row group has.
const ROWS: usize = 125_000;

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// How the positions of the lists `value` of row `i` are stored in a file of `version`, with `setting` set first. The
/// lists read from there have to be those of a table in memory, also once some of them changed.
fn stored(name: &str, version: &str, setting: &str, value: &str) -> String {
    let directory = std::env::temp_dir().join(format!("pintail-list-positions-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&directory).ok();
    std::fs::create_dir_all(&directory).unwrap();
    let attach = format!(
        "ATTACH '{}' AS f (STORAGE_VERSION '{version}')",
        directory.join("t.db").display()
    );
    let create = |table: &str| format!("CREATE TABLE {table} AS SELECT i, {value} AS v FROM range({ROWS}) r(i)");
    let mut file = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [&attach, setting, &create("f.t"), "DETACH f", &attach, "USE f"] {
        file.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let methods = one(
        &mut file,
        "SELECT string_agg(DISTINCT compression, ' ' ORDER BY compression) FROM pragma_storage_info('t')
         WHERE column_name = 'v' AND segment_type LIKE '%[]'",
    );
    let mut memory = Database::open_in_memory().unwrap().connect().unwrap();
    memory.query(&create("t")).unwrap();
    for change in [
        "SELECT 1",
        "UPDATE t SET v = NULL WHERE i % 1000 = 5",
        "DELETE FROM t WHERE i % 2048 = 3",
        "CHECKPOINT",
    ] {
        file.query(change).unwrap();
        memory.query(change).unwrap();
        let length = if value.starts_with("MAP") { "cardinality" } else { "len" };
        for filter in ["true", "i % 1000 = 6", "i BETWEEN 122870 AND 122890"] {
            let sql = format!(
                "SELECT (count(*), count(v), sum({length}(v)), bit_xor(hash(i, v::VARCHAR))) FROM t WHERE {filter}"
            );
            assert_eq!(one(&mut file, &sql), one(&mut memory, &sql), "{name}, {change}: {sql}");
        }
    }
    drop((file, memory));
    std::fs::remove_dir_all(&directory).ok();
    methods
}

const LISTS: &str = "CASE WHEN i % 11 != 0 THEN range(i % 7) END";

#[test]
fn positions_are_packed() {
    for version in ["v1.0.0", "v1.4.0", "v2.0.0"] {
        assert_eq!(
            stored(&format!("packed-{version}"), version, "SELECT 1", LISTS),
            "BitPacking"
        );
    }
    // each list as long as the others
    assert_eq!(stored("equal", "v2.0.0", "SELECT 1", "[i, i + 1, i + 2]"), "BitPacking");
}

/// Lists of which few have elements end where the ones before them do.
#[test]
fn positions_that_repeat() {
    let few = "CASE WHEN i % 40000 = 1 THEN [i] ELSE [] END";
    assert_eq!(stored("few", "v2.0.0", "SELECT 1", few), "RLE");
    assert_eq!(stored("empty", "v2.0.0", "SELECT 1", "[]::INTEGER[]"), "RLE");
    stored("null", "v2.0.0", "SELECT 1", "NULL::INTEGER[]");
}

#[test]
fn positions_as_forced() {
    for (method, name) in [
        ("uncompressed", "Uncompressed"),
        ("rle", "RLE"),
        ("bitpacking", "BitPacking"),
    ] {
        let setting = format!("SET force_compression = '{method}'");
        assert_eq!(stored(&format!("forced-{method}"), "v2.0.0", &setting, LISTS), name);
    }
}

/// Lists in lists, and maps, which are stored as lists.
#[test]
fn positions_of_nested_lists() {
    let nested = "CASE WHEN i % 11 != 0 THEN [range(i % 3), NULL, range(k)] END".replace("range(k)", "range(i % 5)");
    assert_eq!(stored("nested", "v2.0.0", "SELECT 1", &nested), "BitPacking");
    stored("map", "v2.0.0", "SELECT 1", "MAP {i: i % 5, -i - 1: NULL}");
}
