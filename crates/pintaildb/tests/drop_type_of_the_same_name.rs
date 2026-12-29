//! `DROP TYPE`, with and without CASCADE, where tables use another type that has the same name or the same values.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq)]
enum From {
    Memory,
    File,
    Log,
}

struct Case {
    path: PathBuf,
    connection: Option<Connection>,
}

impl Case {
    /// A database after `setup`, whose tables are in memory or were read from a file or its log.
    fn new(name: &str, setup: &[&str], from: From) -> Self {
        let file = format!("pintaildb-drop-type-{name}-{from:?}-{}.db", std::process::id());
        let mut case = Self {
            path: std::env::temp_dir().join(file),
            connection: None,
        };
        case.remove();
        case.open();
        case.run(setup);
        if from == From::File {
            case.run(&["CHECKPOINT"]);
        }
        if from != From::Memory {
            case.open();
        }
        case
    }

    fn open(&mut self) {
        self.connection = None;
        self.connection = Some(Database::open(&self.path, false).unwrap().connect().unwrap());
        self.run(&["PRAGMA disable_checkpoint_on_shutdown"]);
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("db.wal"));
    }

    fn run(&mut self, statements: &[&str]) {
        for sql in statements {
            let connection = self.connection.as_mut().unwrap();
            connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    fn fails(&mut self, sql: &str, message: &str) {
        let error = self.connection.as_mut().unwrap().query(sql).map(|_| ());
        let error = error.expect_err(sql).to_string();
        assert!(error.contains(message), "{sql}: {error}");
    }

    /// The rows of `table`, now and once the file is opened again.
    fn has(&mut self, table: &str, rows: &str) {
        for again in [false, true] {
            if again {
                self.open();
            }
            let sql = format!("SELECT count(*) FROM {table}");
            let result = self.connection.as_mut().unwrap().query(&sql).unwrap();
            let count = result.try_value(0, 0).unwrap().try_to_string().unwrap();
            assert_eq!(count, rows, "{table}");
        }
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        self.connection = None;
        self.remove();
    }
}

/// Not that the type is in use, which CASCADE would be the answer to.
const UNCLEAR: &str = "the file does not tell which type of that name table";

const ALL: [From; 3] = [From::Memory, From::File, From::Log];

#[test]
fn a_table_that_uses_another_type_of_the_name_stays() {
    let setup = [
        "CREATE SCHEMA s",
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
        "CREATE TABLE s.t (m mood)",
        "INSERT INTO s.t VALUES ('ok')",
        "CREATE TYPE s.mood AS ENUM ('x')",
    ];
    for from in ALL {
        for drop in ["DROP TYPE s.mood", "DROP TYPE s.mood CASCADE"] {
            let mut case = Case::new("other", &setup, from);
            case.run(&[drop]);
            case.has("s.t", "1");
            // (`has` has opened the file again, which does not say that it is the type of `main`)
            case.fails("DROP TYPE mood", UNCLEAR);
            case.fails("DROP TYPE mood CASCADE", UNCLEAR);
            case.has("s.t", "1");
            case.run(&["DROP TABLE s.t", "DROP TYPE mood"]);
        }
    }
}

#[test]
fn a_table_that_has_the_values_of_a_type_stays() {
    let setup = [
        "CREATE TABLE plain (m ENUM ('sad', 'ok'))",
        "INSERT INTO plain VALUES ('ok')",
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
        "CREATE TYPE mood2 AS ENUM ('sad', 'ok')",
        "CREATE TABLE u2 (m mood2)",
        "INSERT INTO u2 VALUES ('ok')",
    ];
    for from in ALL {
        for drop in ["DROP TYPE mood", "DROP TYPE mood CASCADE"] {
            let mut case = Case::new("values", &setup, from);
            case.run(&[drop]);
            case.has("plain", "1");
            case.has("u2", "1");
            case.fails("DROP TYPE mood2", "table \"u2\" depends on type \"mood2\"");
            case.run(&["DROP TYPE mood2 CASCADE"]);
            case.fails("FROM u2", "does not exist");
            case.has("plain", "1");
        }
    }
}

/// Types of the same name and values: a file or log that doesn't say which one a table uses keeps both and
/// the table.
#[test]
fn a_table_is_never_dropped_on_a_guess() {
    let setup = [
        "CREATE SCHEMA a",
        "CREATE SCHEMA b",
        "CREATE SCHEMA x",
        "CREATE TYPE a.size AS ENUM ('small')",
        "CREATE TYPE b.size AS ENUM ('small')",
        "CREATE TABLE x.t (i b.size)",
        "INSERT INTO x.t VALUES ('small')",
    ];
    for from in ALL {
        let mut case = Case::new("guess", &setup, from);
        if from != From::Memory {
            for drop in [
                "DROP TYPE a.size",
                "DROP TYPE a.size CASCADE",
                "DROP TYPE b.size CASCADE",
            ] {
                case.fails(drop, UNCLEAR);
            }
            case.has("x.t", "1");
            case.run(&[
                "ALTER TABLE x.t ALTER i TYPE VARCHAR",
                "DROP TYPE a.size",
                "DROP TYPE b.size",
            ]);
        } else {
            case.run(&["DROP TYPE a.size CASCADE"]);
        }
        case.has("x.t", "1");
    }
}

/// A column that is gone or has another type no longer uses the type, and one that stays does, by whatever name.
#[test]
fn altered_tables_use_what_their_columns_name() {
    let types = [
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
        "CREATE TYPE mood2 AS ENUM ('sad', 'ok')",
        "CREATE TABLE o (i INTEGER, m mood, n mood2)",
        "INSERT INTO o VALUES (1, 'ok', 'sad')",
    ];
    for from in ALL {
        for (alter, stays) in [
            ("ALTER TABLE o DROP COLUMN m", false),
            ("ALTER TABLE o ALTER m TYPE VARCHAR", false),
            ("ALTER TABLE o DROP COLUMN i", true),
            ("ALTER TABLE o RENAME COLUMN m TO k", true),
            ("ALTER TABLE o ADD COLUMN k INTEGER", true),
            ("ALTER TABLE o RENAME TO p", true),
        ] {
            let mut case = Case::new("altered", &types, from);
            case.run(&[alter]);
            if stays {
                case.fails("DROP TYPE mood", "depends on type \"mood\"");
            } else if from != From::Memory {
                // both columns look like both types there, so one that stays may have either
                case.fails("DROP TYPE mood CASCADE", UNCLEAR);
            } else {
                case.run(&["DROP TYPE mood CASCADE"]);
            }
            case.has(if alter.ends_with(" p") { "p" } else { "o" }, "1");
        }
    }
}

#[test]
fn a_rolled_back_transaction_changes_no_use() {
    let mut case = Case::new(
        "rollback",
        &[
            "CREATE TYPE mood AS ENUM ('sad', 'ok')",
            "CREATE TABLE t (m mood)",
            "INSERT INTO t VALUES ('ok')",
            "BEGIN",
            "ALTER TABLE t ALTER m TYPE VARCHAR",
            "DROP TYPE mood",
            "ROLLBACK",
            "BEGIN",
            "DROP TYPE mood CASCADE",
            "ROLLBACK",
        ],
        From::Memory,
    );
    case.fails("DROP TYPE mood", "table \"t\" depends on type \"mood\"");
    case.has("t", "1");
}

/// Temporary tables are not of the database, nor its tables of the temporary schema.
#[test]
fn temporary_tables_and_types_are_apart() {
    let mut case = Case::new(
        "temporary",
        &[
            "CREATE TYPE mood AS ENUM ('sad', 'ok')",
            "CREATE TEMP TABLE t (m mood)",
            "DROP TYPE mood",
            "INSERT INTO t VALUES ('ok')",
            "CREATE TEMP TYPE size AS ENUM ('small')",
            "CREATE TEMP TABLE u (s size)",
        ],
        From::Memory,
    );
    case.fails("DROP TYPE temp.size", "table \"u\" depends on type \"size\"");
}

/// In memory it is known which type of another schema a table uses, and CASCADE takes the table with it.
#[test]
fn a_type_that_a_table_of_another_schema_uses_is_in_use() {
    let setup = [
        "CREATE SCHEMA s",
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
        "CREATE TABLE s.t (m STRUCT(x mood)[])",
        "INSERT INTO s.t VALUES ([{'x': 'ok'}])",
    ];
    let mut case = Case::new("in-use", &setup, From::Memory);
    case.fails("DROP TYPE mood", "table \"t\" depends on type \"mood\"");
    case.run(&["DROP TYPE mood CASCADE"]);
    case.fails("FROM s.t", "does not exist");
}

/// A type that ALTER gave a column does not hold the table, which has the values without it.
#[test]
fn a_table_keeps_the_values_of_a_type_that_an_alter_named() {
    let types = "CREATE TYPE mood AS ENUM ('sad', 'ok')";
    for from in ALL {
        for alter in [
            "ALTER TABLE t ADD COLUMN n mood DEFAULT 'ok'",
            "ALTER TABLE t ALTER m TYPE mood",
        ] {
            let setup = [
                types,
                "CREATE TABLE t (m VARCHAR)",
                "INSERT INTO t VALUES ('ok')",
                alter,
            ];
            let mut case = Case::new("alter-names", &setup, from);
            case.run(&["DROP TYPE mood CASCADE"]);
            case.has("t", "1");
            case.has("t WHERE COLUMNS(*)::VARCHAR = 'ok'", "1");
        }
    }
}

/// A column keeps the name of an alias, also inside another type.
#[test]
fn a_table_that_uses_an_alias_is_not_forgotten() {
    for (alias, column, value) in [
        ("VARCHAR", "name", "'a'"),
        ("INTEGER", "name", "1"),
        ("DECIMAL(9, 2)", "name", "1"),
        ("VARCHAR", "STRUCT(a name)", "{'a': 'b'}"),
        ("VARCHAR", "name[]", "['a']"),
        ("VARCHAR", "MAP(name, INTEGER)", "MAP {'a': 1}"),
    ] {
        for schema in ["main", "s"] {
            let setup = [
                "CREATE SCHEMA s",
                &format!("CREATE TYPE name AS {alias}"),
                &format!("CREATE TABLE {schema}.t (n {column})"),
                &format!("INSERT INTO {schema}.t VALUES ({value})"),
            ];
            let table = format!("{schema}.t");
            for from in ALL {
                let mut case = Case::new("alias", &setup, from);
                if from == From::Memory || schema == "main" {
                    case.fails("DROP TYPE name", "table \"t\" depends on type \"name\"");
                    case.has(&table, "1");
                    continue;
                }
                // a file does not say that it is the type of `main`
                case.fails("DROP TYPE name", UNCLEAR);
                case.fails("DROP TYPE name CASCADE", UNCLEAR);
                case.has(&table, "1");
            }
        }
    }
}

/// A file lists a type that no column of the table has: it was replaced, and the column kept what it was.
#[test]
fn a_type_that_no_column_shows_is_not_forgotten() {
    let setup = [
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
        "CREATE TABLE t (m mood)",
        "INSERT INTO t VALUES ('ok')",
        "CREATE OR REPLACE TYPE mood AS ENUM ('other')",
    ];
    let mut case = Case::new("unshown", &setup, From::File);
    case.fails("DROP TYPE mood", UNCLEAR);
    case.fails("DROP TYPE mood CASCADE", UNCLEAR);
    case.has("t", "1");
    case.run(&["DROP TABLE t", "DROP TYPE mood"]);

    // the log has the type as it was when the table was made
    let mut case = Case::new("unshown", &setup, From::Log);
    case.fails("DROP TYPE mood", "table \"t\" depends on type \"mood\"");
    case.has("t", "1");
}
