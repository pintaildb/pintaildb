//! The query of an INSERT reads the fields of STRUCT and VARIANT columns that it needs, not the columns whole, as a
//! SELECT does, and inserts the same rows as when it reads them whole.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The rows of `sql`, the values of each separated by `|`.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[test]
fn an_insert_reads_the_fields_its_query_needs_on_one_thread() {
    check(1);
}

#[test]
fn an_insert_reads_the_fields_its_query_needs_on_threads() {
    check(8);
}

fn check(threads: usize) {
    let directory = std::env::temp_dir().join(format!("pintaildb-insert-extracts-{threads}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("source.db");
    let parquet = directory.join("source.parquet");
    let _ = std::fs::remove_file(&file);
    let source = "SELECT i, CASE WHEN i % 11 = 0 THEN NULL WHEN i % 5 = 0 THEN {'b': 'only'}::VARIANT \
                  ELSE {'a': i, 'b': 'x' || i, 'n': {'m': i * 2}}::VARIANT END AS v, \
                  CASE WHEN i % 7 = 0 THEN NULL ELSE {'p': i * 3, 'q': {'r': 's' || i}} END AS s FROM range(150000) r(i)";
    {
        let db = Database::open(&file, false).unwrap();
        let mut connection = db.connect().unwrap();
        run(&mut connection, &format!("CREATE TABLE src AS {source}"));
        run(
            &mut connection,
            &format!("COPY (SELECT i, s FROM src) TO '{}'", parquet.display()),
        );
        run(&mut connection, "CHECKPOINT");
    }
    let db = Database::open(&file, false).unwrap();
    let mut connection = db.connect().unwrap();
    run(
        &mut connection,
        "CREATE TABLE target(id BIGINT PRIMARY KEY, x BIGINT, y VARCHAR)",
    );
    run(&mut connection, "CREATE TABLE parts(id BIGINT, part VARIANT)");
    let parquet = format!("'{}'", parquet.display());
    // the INSERT, the table it adds to, and what its plan says of the scan
    let inserts = [
        (
            "INSERT INTO target SELECT i, v.a::BIGINT, v.b::VARCHAR FROM src".to_string(),
            "target",
            ["v.a", "v.b"],
        ),
        (
            "INSERT INTO target SELECT i, v.n.m::BIGINT, s.q.r FROM src WHERE i % 3 = 1".to_string(),
            "target",
            ["v.n.m", "s.q.r"],
        ),
        (
            format!("INSERT INTO target SELECT i, s.p, s.q.r FROM read_parquet({parquet})"),
            "target",
            ["s.p", "s.q.r"],
        ),
        // the field as it is, a VARIANT that is stored again
        (
            "INSERT INTO parts SELECT i, v.n FROM src".to_string(),
            "parts",
            ["v.n", "i"],
        ),
        // rows that are there change from the fields of those inserted
        (
            "INSERT INTO target SELECT i % 1000, v.a::BIGINT, s.q.r FROM src WHERE i < 3000 \
             ON CONFLICT (id) DO UPDATE SET x = excluded.x + target.x, y = excluded.y"
                .to_string(),
            "target",
            ["v.a", "s.q.r"],
        ),
        (
            "INSERT INTO target BY NAME SELECT j AS id, v.a::BIGINT AS x FROM \
             (SELECT i AS j, v FROM src UNION ALL SELECT i + 1000000, v FROM src) RETURNING id, x"
                .to_string(),
            "target",
            ["v", "v"],
        ),
    ];
    run(&mut connection, &format!("SET threads = {threads}"));
    for (insert, table, fields) in &inserts {
        let plan = rows(&mut connection, &format!("EXPLAIN {insert}")).concat();
        for field in fields {
            assert!(plan.contains(field), "{insert} does not read {field}:\n{plan}");
        }
        if fields[0] != "v" {
            assert!(!plan.contains("_extract("), "{insert} extracts above the scan:\n{plan}");
        }
        let mut inserted = |optimizers: &str| {
            run(&mut connection, &format!("SET disabled_optimizers = '{optimizers}'"));
            run(&mut connection, "BEGIN");
            if insert.contains("ON CONFLICT") {
                run(
                    &mut connection,
                    "INSERT INTO target SELECT i, i, 'old' FROM range(500) r(i)",
                );
            }
            let mut returned = rows(&mut connection, insert);
            returned.sort();
            let result = rows(
                &mut connection,
                &format!("SELECT count(*), sum(hash({table}::VARCHAR)::HUGEINT) FROM {table}"),
            );
            run(&mut connection, "ROLLBACK");
            run(&mut connection, "SET disabled_optimizers = ''");
            (returned, result)
        };
        let whole = inserted("unused_columns");
        assert!(!whole.1[0].starts_with("0|"), "{insert} adds nothing");
        assert!(inserted("") == whole, "{insert} on {threads} threads adds other rows");
    }
    drop(connection);
    drop(db);
    let _ = std::fs::remove_dir_all(&directory);
}
