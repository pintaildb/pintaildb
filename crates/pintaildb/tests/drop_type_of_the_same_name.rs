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

    /// A copy of a file of `fixtures`.
    fn of_file(name: &str, fixture: &str) -> Self {
        let mut case = Self::new(name, &[], From::Memory);
        case.connection = None;
        case.remove();
        let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
        std::fs::copy(PathBuf::from(fixtures).join(fixture), &case.path).unwrap();
        case.open();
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
            // (`has` has opened the file again)
            case.fails("DROP TYPE mood", "table \"t\" depends on type \"mood\"");
            case.has("s.t", "1");
            case.run(&["DROP TYPE mood CASCADE"]);
            case.fails("FROM s.t", "does not exist");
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

/// Types of the same name and values: the file and the log say which one a table uses.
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
        for drop in ["DROP TYPE a.size", "DROP TYPE a.size CASCADE"] {
            let mut case = Case::new("guess", &setup, from);
            case.fails("DROP TYPE b.size", "table \"t\" depends on type \"size\"");
            case.run(&[drop]);
            case.has("x.t", "1");
            case.fails("DROP TYPE b.size", "table \"t\" depends on type \"size\"");
        }
    }
}

/// A type of the table's schema that has the name of the one that the table uses, made before or after the table.
#[test]
fn a_type_of_the_name_in_the_schema_of_the_table_is_another() {
    for values in ["'x'", "'other'"] {
        for (column, value) in [
            ("i a", "'x'"),
            ("i STRUCT(m a)[]", "[{'m': 'x'}]"),
            ("i VARCHAR CHECK (i::main.a = 'x')", "'x'"),
            ("i VARCHAR DEFAULT ('x'::main.a)", "DEFAULT"),
        ] {
            let other = format!("CREATE TYPE s.a AS ENUM ({values})");
            let table = format!("CREATE TABLE s.t ({column})");
            let insert = format!("INSERT INTO s.t VALUES ({value})");
            let first = ["CREATE SCHEMA s", "CREATE TYPE a AS ENUM ('x')"];
            for from in ALL {
                for drop in ["DROP TYPE s.a", "DROP TYPE s.a CASCADE"] {
                    let column = column.replace(" a", " main.a");
                    let named = format!("CREATE TABLE s.t ({column})");
                    for setup in [[&*table, &*insert, &*other], [&*other, &*named, &*insert]] {
                        let setup = [&first[..], &setup[..]].concat();
                        let mut case = Case::new("own-schema", &setup, from);
                        case.run(&[drop, "INSERT INTO s.t FROM s.t"]);
                        case.has("s.t", "2");
                        case.run(&["CHECKPOINT", "SELECT NULL::a"]);
                        case.has("s.t", "2");
                    }
                }
            }
        }
    }
}

/// `fixtures/named_types.db`, which version 0.3.0 wrote (`named_types.sql`), names the types without their schemas.
#[test]
fn a_file_that_does_not_tell_which_type_keeps_the_table() {
    let open = || Case::of_file("older", "named_types.db");
    // the types that a table may use, and the table
    let unclear = [
        (&["mood"][..], "s.t"),
        (&["a.size", "b.size"], "x.t"),
        (&["name"], "s.u"),
        (&["kind"], "k"),
    ];
    // it stays so in the next file, with a table written again or not, and in its log
    for (written, rows) in [
        ("SELECT 1", "1"),
        ("CREATE TABLE other (i INTEGER); CHECKPOINT", "1"),
        (
            "INSERT INTO s.t FROM s.t; INSERT INTO x.t FROM x.t; INSERT INTO s.u FROM s.u; INSERT INTO k FROM k; CHECKPOINT",
            "2",
        ),
        (
            "ALTER TABLE s.t ADD COLUMN i INTEGER; ALTER TABLE x.t ADD COLUMN j INTEGER; ALTER TABLE s.u ADD COLUMN j INTEGER; ALTER TABLE k ADD COLUMN j INTEGER",
            "1",
        ),
    ] {
        let mut case = open();
        case.run(&["DROP TYPE s.mood", "DROP TABLE u"]);
        case.run(&written.split("; ").collect::<Vec<_>>());
        for again in [false, true] {
            if again {
                case.open();
            }
            for (types, table) in unclear {
                for ty in types {
                    case.fails(&format!("DROP TYPE {ty}"), UNCLEAR);
                    case.fails(&format!("DROP TYPE {ty} CASCADE"), UNCLEAR);
                }
                case.has(table, rows);
            }
        }
        // until the table no longer has the type, or is gone
        case.run(&[
            "ALTER TABLE s.t ALTER m TYPE VARCHAR",
            "ALTER TABLE x.t ALTER i TYPE VARCHAR",
            "DROP TABLE k",
            "DROP TABLE s.u",
        ]);
        case.open();
        case.run(&[
            "DROP TYPE mood",
            "DROP TYPE a.size",
            "DROP TYPE b.size",
            "DROP TYPE kind",
            "DROP TYPE name",
        ]);
        case.has("s.t", rows);
        case.has("x.t", rows);
    }

    // a type in the schema of the table that a column has is the one
    let mut case = open();
    case.run(&["DROP TABLE s.u"]);
    case.fails("DROP TYPE name", "table \"u\" depends on type \"name\"");
    case.run(&["DROP TYPE name CASCADE"]);
    case.fails("FROM u", "does not exist");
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

/// An alias leaves no trace in the type of a column.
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
                case.fails("DROP TYPE name", "table \"t\" depends on type \"name\"");
                case.has(&table, "1");
            }
        }
    }
}

/// The type was replaced, and the column kept what it was.
#[test]
fn a_type_that_no_column_shows_is_not_forgotten() {
    let setup = [
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
        "CREATE TABLE t (m mood)",
        "INSERT INTO t VALUES ('ok')",
        "CREATE OR REPLACE TYPE mood AS ENUM ('other')",
    ];
    for from in [From::File, From::Log] {
        let mut case = Case::new("unshown", &setup, from);
        case.fails("DROP TYPE mood", "table \"t\" depends on type \"mood\"");
        case.has("t", "1");
    }
}

/// Types made of the type `a`, the last of which is `b`, and a value of it.
const MADE_OF: [(&[&str], &str); 9] = [
    (&["b AS a"], "'x'"),
    (&["b AS STRUCT(m a)"], "{'m': 'x'}"),
    (&["b AS a[]"], "['x']"),
    (&["b AS a[1]"], "['x']"),
    (&["b AS MAP(a, INTEGER)"], "MAP {'x': 1}"),
    (&["b AS MAP(INTEGER, a)"], "MAP {1: 'x'}"),
    (&["b AS UNION(u a, i INTEGER)"], "union_value(u := 'x')"),
    (&["a2 AS a", "b AS a2"], "'x'"),
    // the names are not in the order in which the types need each other
    (
        &["d AS STRUCT(m a)", "c AS d[]", "b AS STRUCT(l c)"],
        "{'l': [{'m': 'x'}]}",
    ),
];

/// The file and the log say it too.
#[test]
fn a_type_that_another_is_made_of_is_in_use() {
    for a in ["ENUM ('x')", "VARCHAR"] {
        for (made, value) in MADE_OF {
            let mut setup = vec![format!("CREATE TYPE a AS {a}")];
            setup.extend(made.iter().map(|made| format!("CREATE TYPE {made}")));
            let alone: Vec<&str> = setup.iter().map(String::as_str).collect();
            let insert = format!("INSERT INTO t VALUES ({value})");
            let mut with_table = alone.clone();
            with_table.extend(["CREATE TABLE t (i b)", &insert, "CREATE TABLE other (i INTEGER)"]);
            let user = made[0].split(' ').next().unwrap();
            for from in ALL {
                for setup in [&alone, &with_table] {
                    let mut case = Case::new("made-of", setup, from);
                    case.fails("DROP TYPE a", &format!("type \"{user}\" depends on type \"a\""));
                    if setup.len() > alone.len() {
                        case.has("t", "1");
                        case.fails("DROP TYPE a", "table \"t\" depends on type \"b\"");
                    }
                    case.run(&["DROP TYPE a CASCADE"]);
                    case.open();
                    case.fails("SELECT NULL::a", "does not exist");
                    case.fails("SELECT NULL::b", "does not exist");
                    if setup.len() > alone.len() {
                        case.fails("FROM t", "does not exist");
                        case.has("other", "0");
                    }
                }
            }
        }
    }
}

/// Types with the same values are not made of each other, in whatever schema they are.
#[test]
fn types_with_the_same_values_are_not_made_of_each_other() {
    let setup = [
        "CREATE SCHEMA s",
        "CREATE TYPE a AS ENUM ('x')",
        "CREATE TYPE s.a AS ENUM ('x')",
        "CREATE TYPE a2 AS ENUM ('x')",
        "CREATE TYPE s.b AS STRUCT(m s.a)",
        "CREATE TABLE s.t (i s.b)",
        "INSERT INTO s.t VALUES ({'m': 'x'})",
    ];
    for from in ALL {
        for cascade in ["", " CASCADE"] {
            let mut case = Case::new("not-made-of", &setup, from);
            case.run(&[&format!("DROP TYPE a{cascade}"), &format!("DROP TYPE a2{cascade}")]);
            case.has("s.t", "1");
            case.fails("DROP TYPE s.a", "type \"b\" depends on type \"a\"");
            case.run(&["DROP TABLE s.t", "DROP TYPE s.b", "DROP TYPE s.a"]);
        }
    }
}

/// There is always a way to drop a type that the file does not tell about.
#[test]
fn a_type_that_a_file_does_not_tell_about_can_go() {
    let of = |a: &str, b: &str, t: &str| {
        [
            "CREATE SCHEMA s".to_string(),
            format!("CREATE TYPE {a} AS ENUM ('x')"),
            format!("CREATE TYPE {b} AS STRUCT(m {a})"),
            format!("CREATE TABLE {t} (i {b})"),
            format!("INSERT INTO {t} VALUES ({{'m': 'x'}})"),
        ]
    };
    for from in ALL {
        for (ways, a, b, t) in [
            (&["DROP TABLE t", "DROP TYPE b", "DROP TYPE a"][..], "a", "b", "t"),
            (&["DROP TYPE b CASCADE", "DROP TYPE a"], "a", "b", "t"),
            (&["DROP SCHEMA s CASCADE"], "s.a", "s.b", "s.t"),
            (
                &["DROP TABLE t", "DROP SCHEMA s CASCADE", "DROP TYPE a"],
                "a",
                "s.b",
                "t",
            ),
            (&["DROP SCHEMA s CASCADE", "DROP TYPE a"], "a", "s.b", "s.t"),
        ] {
            let setup = of(a, b, t);
            let setup: Vec<&str> = setup.iter().map(String::as_str).collect();
            let mut case = Case::new("way-out", &setup, from);
            case.run(ways);
            case.open();
            case.fails(&format!("SELECT NULL::{a}"), "does not exist");
            case.fails(&format!("FROM {t}"), "does not exist");
        }
    }
}

/// CASCADE goes over the types to no table that may only use one of them.
#[test]
fn a_cascade_over_types_takes_no_table_on_a_guess() {
    let mut case = Case::of_file("cascade-guess", "named_types.db");
    case.run(&[
        "CREATE TYPE of_mood AS STRUCT(m mood)",
        "CREATE TYPE z AS INTEGER",
        "CREATE TYPE of_z AS z",
    ]);
    case.fails("DROP TYPE mood CASCADE", UNCLEAR);
    case.fails("DROP TYPE mood", UNCLEAR);
    case.run(&["SELECT NULL::of_mood", "DROP TYPE z CASCADE"]);
    case.fails("SELECT NULL::of_z", "does not exist");
    case.has("s.t", "1");
}

/// The file does not say of what a type was made. Not that the type is in use either.
const UNCLEAR_TYPE: &str = "the file does not tell whether type";

/// `fixtures/older_types.db`, which version 0.3.0 wrote (`older_types.sql`): it shows an ENUM that is inside a type of a
/// table. Where it shows nothing, the types and tables do without the type that was dropped.
#[test]
fn a_file_that_does_not_tell_what_a_type_was_made_of_keeps_the_table() {
    for written in [
        "SELECT 1",
        "CREATE TABLE other (i INTEGER); CHECKPOINT",
        "INSERT INTO t FROM t; CHECKPOINT",
    ] {
        for cascade in ["", " CASCADE"] {
            let mut case = Case::of_file("older-types", "older_types.db");
            case.run(&written.split("; ").collect::<Vec<_>>());
            case.open();
            case.fails(&format!("DROP TYPE a{cascade}"), UNCLEAR_TYPE);
            for ty in ["alone", "base", "label"] {
                case.run(&[&format!("DROP TYPE {ty}{cascade}")]);
            }
            case.fails("DROP TYPE alias", "table \"u\" depends on type \"alias\"");
            for step in ["SELECT 1", "CHECKPOINT"] {
                case.run(&[step]);
                case.open();
                case.run(&[
                    "SELECT NULL::alone_list",
                    "SELECT NULL::alias",
                    "SELECT NULL::label_struct",
                ]);
                case.fails(&format!("DROP TYPE a{cascade}"), UNCLEAR_TYPE);
                case.has("t", if written.contains("INSERT") { "2" } else { "1" });
                case.has("u", "1");
                case.has("v", "1");
            }
            case.run(&["DROP TYPE c CASCADE", "DROP TYPE b", "DROP TYPE a"]);
            case.fails("FROM t", "does not exist");
        }
    }
}

/// A type can be replaced by one that is made of a type that uses it, or of itself.
#[test]
fn types_made_of_each_other() {
    let circle = [
        "CREATE TYPE a AS ENUM ('x')",
        "CREATE TYPE b AS STRUCT(m a)",
        "CREATE OR REPLACE TYPE a AS b[]",
    ];
    let mut case = Case::new("circle", &circle, From::Memory);
    case.fails("DROP TYPE a", "type \"b\" depends on type \"a\"");
    case.fails("DROP TYPE b", "type \"a\" depends on type \"b\"");
    case.run(&["CHECKPOINT", "DROP TYPE a CASCADE"]);
    case.open();
    case.fails("SELECT NULL::a", "does not exist");
    case.fails("SELECT NULL::b", "does not exist");

    let mut of_itself = circle.to_vec();
    of_itself.push("CREATE OR REPLACE TYPE b AS b[]");
    let mut case = Case::new("circle-of-one", &of_itself, From::Memory);
    case.run(&["CHECKPOINT", "DROP TYPE a CASCADE", "SELECT NULL::b", "DROP TYPE b"]);
    case.open();
    case.fails("SELECT NULL::a", "does not exist");
    case.fails("SELECT NULL::b", "does not exist");
}
