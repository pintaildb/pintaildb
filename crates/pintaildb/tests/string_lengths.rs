//! `length`, `strlen` and `octet_length` of strings, read as they lie in their vectors: of NULLs, ASCII and
//! characters of more than one byte, inlined and longer strings, of a table (whose strings of few values come with
//! their dictionary), of a constant, of a BLOB, and of a Parquet file the scan reads the byte lengths of.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    let value = result.value(column, row);
                    if value.is_null() {
                        "NULL".into()
                    } else {
                        value.try_to_string().unwrap()
                    }
                })
                .collect()
        })
        .collect()
}

fn one(connection: &mut Connection, sql: &str) -> Vec<String> {
    rows(connection, sql).remove(0)
}

const STRINGS: [&str; 6] = [
    "",
    "abc",
    "погода в москве",
    "a long string of only ASCII",
    "ü",
    "日本語のテキスト",
];

#[test]
fn lengths_of_strings_count_characters_and_bytes() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let list = STRINGS.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", ");
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % 7 = 0 THEN NULL ELSE [{list}][i % 6 + 1] END AS s \
             FROM range(100000) r(i)"
        ))
        .unwrap();
    // the sums the strings give, a seventh of the rows NULL
    let (mut characters, mut bytes, mut nulls) = (0usize, 0usize, 0usize);
    for i in 0..100_000usize {
        if i % 7 == 0 {
            nulls += 1;
            continue;
        }
        let string = STRINGS[i % 6];
        characters += string.chars().count();
        bytes += string.len();
    }
    let expected = vec![
        characters.to_string(),
        bytes.to_string(),
        bytes.to_string(),
        nulls.to_string(),
    ];
    let sql = "SELECT sum(length(s)), sum(strlen(s)), sum(octet_length(encode(s))), \
               count(*) FILTER (WHERE length(s) IS NULL) FROM t";
    assert_eq!(one(&mut connection, sql), expected);
    // each row's own, through a filter that keeps some
    for (i, string) in STRINGS.iter().enumerate().skip(1) {
        let sql = format!("SELECT DISTINCT length(s), strlen(s) FROM t WHERE i % 7 <> 0 AND i % 6 = {i}");
        assert_eq!(
            rows(&mut connection, &sql),
            vec![vec![string.chars().count().to_string(), string.len().to_string()]],
            "{string}"
        );
    }
    // a constant, and NULL
    assert_eq!(
        one(
            &mut connection,
            "SELECT length('日本語'), strlen('日本語'), length(NULL::VARCHAR)"
        ),
        vec!["3", "9", "NULL"]
    );

    // a Parquet file whose byte lengths the scan reads in place of the strings
    let dir = std::env::temp_dir().join(format!("pintaildb-string-lengths-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.parquet");
    let path = path.to_str().unwrap();
    connection
        .query(&format!("COPY t TO '{path}' (FORMAT parquet)"))
        .unwrap();
    let sql = format!("SELECT sum(strlen(s)), count(*) FILTER (WHERE strlen(s) IS NULL) FROM read_parquet('{path}')");
    assert_eq!(one(&mut connection, &sql), vec![bytes.to_string(), nulls.to_string()]);
    let sql = format!("SELECT sum(length(s)) FROM read_parquet('{path}')");
    assert_eq!(one(&mut connection, &sql), vec![characters.to_string()]);
    std::fs::remove_dir_all(&dir).unwrap();
}
