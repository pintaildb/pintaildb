//! CSV files whose lines end in unusual ways: comments, empty lines and pairs of a carriage return and a line feed.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| result.try_value(0, row).unwrap().try_to_string().unwrap())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Reads `text` as the file of `read_csv(FILE, options)`.
fn read(text: &str, name: &str, select: &str, options: &str) -> String {
    let file = std::env::temp_dir().join(format!("pintaildb-csv-line-ends-{name}-{}.csv", std::process::id()));
    std::fs::write(&file, text).unwrap();
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let result = rows(
        &mut connection,
        &format!("SELECT {select} FROM read_csv('{}', {options})", file.display()),
    );
    std::fs::remove_file(&file).unwrap();
    result
}

const TWO: &str = "columns = {'a': 'VARCHAR', 'b': 'VARCHAR'}, auto_detect = false";

#[test]
fn a_line_after_a_comment_that_ends_with_a_line_feed_keeps_its_first_byte() {
    let text = "a,b\r\n#c\nxyz,d\r\n1,2\r\n";
    for options in [
        "comment = '#'".to_string(),
        format!("comment = '#', header = true, new_line = '\\r\\n', {TWO}"),
        format!("comment = '#', header = true, new_line = '\\r\\n', buffer_size = 12, {TWO}"),
    ] {
        assert_eq!(read(text, "feed", "a", &options), "xyz 1", "{options}");
    }
    assert_eq!(
        read("a,b\r\n#c\r\nxyz,d\r\n1,2\r\n", "pair", "a", "comment = '#'"),
        "xyz 1"
    );
}

#[test]
fn a_header_with_a_comment_after_a_delimiter_is_one_line() {
    let text = "a;b;#x\n1;2;\n4;5;\n";
    let columns = "columns = {'a': 'BIGINT', 'b': 'BIGINT', 'c': 'VARCHAR'}, auto_detect = false";
    for options in [
        "header = true".to_string(),
        format!("header = true, {columns}"),
        format!("header = false, skip = 1, {columns}"),
    ] {
        let options = format!("delim = ';', comment = '#', {options}");
        assert_eq!(read(text, "header", "a", &options), "1 4", "{options}");
    }
}

#[test]
fn empty_lines_are_not_one_long_line() {
    let text = format!("1,2\n{}1,2\n", "\n".repeat(3_000_000));
    assert_eq!(read(&text, "empty", "count(*)", "header = false"), "2");
}

#[test]
fn an_empty_line_that_ends_with_two_bytes_is_one_row() {
    let text = "x\r\n\r\ny\r\n\r\n";
    let one = "columns = {'a': 'VARCHAR'}, auto_detect = false";
    for buffer in [
        "",
        ", buffer_size = 4, parallel = false",
        ", buffer_size = 5, parallel = false",
    ] {
        let options = format!("header = false, {one}{buffer}");
        assert_eq!(
            read(text, "pairs", "coalesce(a, '-')", &options),
            "x - y -",
            "{options}"
        );
        let options = format!("header = true, {one}{buffer}");
        assert_eq!(read(text, "pairs", "coalesce(a, '-')", &options), "- y -", "{options}");
    }
    assert_eq!(
        read(
            "x\n\r\ny\r\rz",
            "mixed",
            "coalesce(a, '-')",
            &format!("header = false, {one}")
        ),
        "x - y - z"
    );
}

#[test]
fn comments_between_rows_can_go_on_in_the_next_buffer() {
    let mut text = String::new();
    for i in 0..200 {
        text += &format!("row{i},v{i}\r\n");
        for _ in 0..i % 4 {
            text += &format!("#comment number {i}\n");
        }
        if i % 50 == 7 {
            text += &format!("#{}\r\n", "long ".repeat(100));
        }
    }
    for buffer in 21..81 {
        let options = format!(
            "auto_detect = false, delim = ',', new_line = '\\r\\n', comment = '#', header = false, \
             columns = {{'a': 'VARCHAR', 'b': 'VARCHAR'}}, buffer_size = {buffer}, parallel = false"
        );
        let values = "concat_ws('|', count(*), count(DISTINCT a), count(DISTINCT b), sum(length(a || b)))";
        assert_eq!(
            read(&text, "buffers", values, &options),
            "200|200|200|1780",
            "{options}"
        );
    }
}
