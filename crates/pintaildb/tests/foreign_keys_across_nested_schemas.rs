//! Foreign keys between tables of nested schemas.

use pintaildb::{Connection, Database};

fn connections() -> (Connection, Connection) {
    let database = Database::open_in_memory().unwrap();
    (database.connect().unwrap(), database.connect().unwrap())
}

fn run(connection: &mut Connection, statements: &[&str]) {
    for sql in statements {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn fails(connection: &mut Connection, sql: &str, message: &str) {
    let error = connection.query(sql).expect_err(sql).to_string();
    assert!(error.contains(message), "{sql}: {error}");
}

#[test]
fn a_foreign_key_stays_in_the_schema_of_its_table() {
    let directory = std::env::temp_dir().join(format!("pintaildb-fk-schemas-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("db");
    let (mut one, _) = connections();
    let attach = format!("ATTACH '{}' AS d (STORAGE_VERSION 'v2.0.0')", file.display());
    run(
        &mut one,
        &[
            &attach,
            "USE d",
            "CREATE SCHEMA a",
            "CREATE SCHEMA a.s",
            "CREATE SCHEMA s",
            "CREATE TABLE a.s.pk (i INTEGER PRIMARY KEY)",
            "CREATE TABLE s.pk (i INTEGER PRIMARY KEY)",
            "INSERT INTO a.s.pk VALUES (1)",
        ],
    );
    let message = "Creating foreign keys across different schemas or catalogs is not supported";
    fails(&mut one, "CREATE TABLE s.fk (i INTEGER REFERENCES a.s.pk (i))", message);
    fails(&mut one, "CREATE TABLE a.s.fk (i INTEGER REFERENCES s.pk (i))", message);
    run(
        &mut one,
        &[
            "CREATE TABLE a.s.f1 (i INTEGER REFERENCES a.s.pk (i))",
            "CREATE TABLE a.s.f2 (i INTEGER REFERENCES d.a.s.pk (i))",
            "CREATE TABLE a.s.f3 (i INTEGER REFERENCES pk (i))",
            "USE memory",
            "DETACH d",
            &attach,
        ],
    );
    for table in ["f1", "f2", "f3"] {
        run(&mut one, &[&format!("INSERT INTO d.a.s.{table} VALUES (1)")]);
        fails(
            &mut one,
            &format!("INSERT INTO d.a.s.{table} VALUES (2)"),
            "foreign key",
        );
    }
    drop(one);
    std::fs::remove_dir_all(&directory).unwrap();
}

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// A folder as v0.2.5 and v0.3.0 exported it, which wrote only the last schema of the path of the table that a foreign key
/// refers to. Each table `pk` has a row of its own.
fn old_export(directory: &std::path::Path, name: &str, schemas: &[(&str, i32)]) -> String {
    let export = directory.join(name);
    std::fs::create_dir_all(&export).unwrap();
    let (mut first, mut keys, mut refer, mut load) = (String::new(), String::new(), String::new(), String::new());
    for (n, (schema, row)) in schemas.iter().enumerate() {
        // no name here has more than one quoted part, which is its last
        let last = match schema.find('"') {
            Some(quote) => &schema[quote..],
            None => schema.rsplit('.').next().unwrap(),
        };
        first += &format!("CREATE SCHEMA {schema};\n");
        keys += &format!("CREATE TABLE {schema}.pk(i INTEGER PRIMARY KEY);\n");
        refer += &format!("CREATE TABLE {schema}.fk(i INTEGER, FOREIGN KEY (i) REFERENCES {last}.pk(i));\n");
        refer += &format!(
            "CREATE TABLE {schema}.tree(i INTEGER PRIMARY KEY, up INTEGER, FOREIGN KEY (up) REFERENCES {last}.tree(i));\n"
        );
        for (table, content) in [
            ("pk", format!("i\n{row}\n")),
            ("fk", format!("i\n{row}\n")),
            ("tree", format!("i,up\n{row},\n")),
        ] {
            std::fs::write(export.join(format!("{table}_{n}.csv")), content).unwrap();
            load +=
                &format!("COPY {schema}.{table} FROM 'old/{table}_{n}.csv' (FORMAT 'csv', header 1, delimiter ',');\n");
        }
    }
    std::fs::write(export.join("schema.sql"), first + &keys + &refer).unwrap();
    std::fs::write(export.join("load.sql"), load).unwrap();
    export.display().to_string()
}

/// Each foreign key refers to the table beside it: to the row that only that one has.
fn check_keys(connection: &mut Connection, schemas: &[(&str, i32)], trees: bool) {
    for (schema, row) in schemas {
        let count = format!("SELECT count(*) || '|' || min(i) FROM {schema}.fk");
        assert_eq!(text(connection, &count), format!("1|{row}"), "{schema}");
        for (_, other) in schemas.iter().filter(|(_, other)| other != row) {
            let fk = format!("INSERT INTO {schema}.fk VALUES ({other})");
            fails(connection, &fk, "foreign key");
            if trees {
                let tree = format!("INSERT INTO {schema}.tree VALUES (-1, {other})");
                fails(connection, &tree, "foreign key");
            }
        }
        fails(connection, &format!("DELETE FROM {schema}.pk"), "foreign key");
        run(connection, &[&format!("INSERT INTO {schema}.fk VALUES ({row})")]);
        if trees {
            let tree = format!("INSERT INTO {schema}.tree VALUES ({}, {row})", row + 1000);
            run(connection, &[&tree]);
        }
        let one_row = [
            format!("DELETE FROM {schema}.fk"),
            format!("INSERT INTO {schema}.fk VALUES ({row})"),
        ];
        run(connection, &[&one_row[0], &one_row[1]]);
    }
}

#[test]
fn exports_of_older_versions_can_be_imported() {
    let directory = std::env::temp_dir().join(format!("pintaildb-fk-exports-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let nested = [("one", 1), ("one.two", 2), ("one.two.three", 3)];
    let beside = [("one", 1), ("one.two", 2), ("two", 3), ("two.one", 4), ("two.two", 5)];
    let quoted = [
        ("one", 1),
        ("two", 2),
        ("one.\"one.two\"", 3),
        ("one.\"Two\"", 4),
        ("\"a \"\"b\"", 5),
    ];
    for (name, schemas) in [
        ("nested", &nested[..]),
        ("beside", &beside[..]),
        ("quoted", &quoted[..]),
    ] {
        let old = old_export(&directory, name, schemas);
        let (mut one, _) = connections();
        run(&mut one, &[&format!("IMPORT DATABASE '{old}'")]);
        check_keys(&mut one, schemas, true);
        // no version exports a table that refers to itself
        for (schema, _) in schemas {
            run(&mut one, &[&format!("DROP TABLE {schema}.tree")]);
        }
        // what is written now names no schema, as it is always that of the table, and is the same once it is imported and exported again
        let new = |n: i32| directory.join(format!("{name}-{n}"));
        run(&mut one, &[&format!("EXPORT DATABASE '{}'", new(1).display())]);
        let (mut two, _) = connections();
        run(&mut two, &[&format!("IMPORT DATABASE '{}'", new(1).display())]);
        check_keys(&mut two, schemas, false);
        run(&mut two, &[&format!("EXPORT DATABASE '{}'", new(2).display())]);
        let schema = |n: i32| std::fs::read_to_string(new(n).join("schema.sql")).unwrap();
        assert_eq!(schema(1), schema(2));
        let refers = "FOREIGN KEY (i) REFERENCES pk(i)";
        assert_eq!(schema(1).matches(refers).count(), schemas.len(), "{}", schema(1));
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_path_that_is_not_there_is_tried_from_the_schemas_around_the_table() {
    let (mut one, _) = connections();
    run(
        &mut one,
        &[
            "CREATE SCHEMA one",
            "CREATE SCHEMA one.two",
            "CREATE TABLE one.pk (i INTEGER PRIMARY KEY)",
            "CREATE TABLE one.two.pk (i INTEGER PRIMARY KEY)",
            "INSERT INTO one.two.pk VALUES (1)",
            "CREATE TABLE one.two.fk (i INTEGER REFERENCES two.pk (i))",
            "INSERT INTO one.two.fk VALUES (1)",
        ],
    );
    fails(&mut one, "INSERT INTO one.two.fk VALUES (2)", "foreign key");
    for (sql, message) in [
        (
            "CREATE TABLE one.two.x (i INTEGER REFERENCES none.pk (i))",
            "Schema with name none does not exist",
        ),
        (
            "CREATE TABLE one.x (i INTEGER REFERENCES two.pk (i))",
            "Schema with name two does not exist",
        ),
        (
            "CREATE TABLE one.two.x (i INTEGER REFERENCES one.pk (i))",
            "across different schemas",
        ),
    ] {
        fails(&mut one, sql, message);
    }
    // where a schema has the path, it is the one that was named
    run(
        &mut one,
        &["CREATE SCHEMA two", "CREATE TABLE two.pk (i INTEGER PRIMARY KEY)"],
    );
    let sql = "CREATE TABLE one.two.x (i INTEGER REFERENCES two.pk (i))";
    fails(&mut one, sql, "across different schemas");
}
