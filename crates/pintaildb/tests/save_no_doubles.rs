//! Row groups without a single DOUBLE or FLOAT, as where all lists are empty, are saved and read back.

use pintaildb::{Connection, Database};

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

#[test]
fn row_groups_without_doubles_are_saved() {
    let directory = std::env::temp_dir().join(format!("pintail_no_doubles_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("doubles.db").display().to_string();
    let open = || {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        rows(&mut connection, &format!("ATTACH '{path}' AS f (ROW_GROUP_SIZE 2048)"));
        rows(&mut connection, "USE f");
        connection
    };
    // of each table, row group 1 has only empty lists, 2 only NULLs, and 3 lists of only NULLs; the numbers of the
    // others aren't decimals
    let of = |ty: &str| {
        format!(
            "SELECT i, CASE i // 2048 WHEN 1 THEN [] WHEN 2 THEN NULL WHEN 3 THEN [NULL] ELSE [sin(i), sqrt(i)] END::{ty}[] AS l, \
             CASE WHEN i // 2048 BETWEEN 1 AND 3 THEN NULL ELSE sin(i) END::{ty} AS x FROM range(10240) r(i)"
        )
    };
    let mut connection = open();
    for ty in ["DOUBLE", "FLOAT"] {
        rows(&mut connection, &format!("CREATE TABLE t_{ty} AS {}", of(ty)));
        // no row group has any
        rows(
            &mut connection,
            &format!("CREATE TABLE empty_{ty} AS SELECT i, []::{ty}[] AS l, NULL::{ty} AS x FROM range(5000) r(i)"),
        );
    }
    rows(&mut connection, "CHECKPOINT");
    drop(connection);
    let mut connection = open();
    for ty in ["DOUBLE", "FLOAT"] {
        let saved = rows(&mut connection, &format!("SELECT * FROM t_{ty} ORDER BY i"));
        assert!(
            saved == rows(&mut connection, &format!("{} ORDER BY i", of(ty))),
            "{ty}"
        );
        assert_eq!(saved[2048][1], "[]", "{ty}");
        assert_eq!(saved[6144][1], "[NULL]", "{ty}");
        assert_eq!(
            rows(
                &mut connection,
                &format!("SELECT count(*), count(l), sum(len(l)), count(x) FROM empty_{ty}"),
            ),
            [["5000", "5000", "0", "0"]],
            "{ty}"
        );
    }
    drop(connection);
    let _ = std::fs::remove_dir_all(&directory);
}
