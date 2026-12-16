//! The views of the system catalog in `pintaildb_views()` and the views over it (`pg_class`, `pg_views`,
//! `information_schema.tables`), as the C++ baseline lists them: `SystemCatalogScanner::GetEntries` scans every
//! schema of `GetAllSchemas`, those of the system catalog too, and `CatalogSet::Scan` makes their default
//! views first (`CreateDefaultEntries`). They are internal temporary views, not bound until used.

use pintaildb::{Database, QueryResult};

fn rows(result: &QueryResult) -> Vec<String> {
    (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| {
                    let value = result.value(column, row);
                    if value.is_null() {
                        "NULL".to_string()
                    } else {
                        value.try_to_string().unwrap()
                    }
                })
                .collect();
            values.join("|")
        })
        .collect()
}

#[test]
fn system_views_are_listed_as_internal_temporary_views() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let mut query = |sql: &str| rows(&connection.query(sql).unwrap());

    // the counts of the C++ baseline in a new in-memory database
    assert_eq!(query("SELECT count(*) FROM pg_catalog.pg_class"), ["47"]);
    assert_eq!(query("SELECT count(*) FROM pg_views"), ["47"]);
    assert_eq!(
        query("SELECT count(*), count(*) FILTER (internal) FROM pintaildb_views()"),
        ["47|47"]
    );
    // the views over them leave internal entries out
    assert_eq!(query("SELECT count(*) FROM pintaildb_views"), ["0"]);
    assert_eq!(query("SELECT count(*) FROM information_schema.tables"), ["0"]);

    // by schema, then by name as `CatalogEntryMap` orders it (upper case: `tables` before `table_constraints`)
    assert_eq!(
        query(
            "SELECT database_name, schema_name, view_name, temporary, column_count IS NULL, is_bound \
             FROM pintaildb_views() WHERE schema_name = 'information_schema'"
        ),
        [
            "system|information_schema|character_sets|true|true|false",
            "system|information_schema|check_constraints|true|true|false",
            "system|information_schema|columns|true|true|false",
            "system|information_schema|constraint_column_usage|true|true|false",
            "system|information_schema|constraint_table_usage|true|true|false",
            "system|information_schema|key_column_usage|true|true|false",
            "system|information_schema|referential_constraints|true|true|false",
            "system|information_schema|schemata|true|true|false",
            "system|information_schema|tables|true|true|false",
            "system|information_schema|table_constraints|true|true|false",
            "system|information_schema|views|true|true|false",
        ]
    );
    assert_eq!(
        query("SELECT sql FROM pintaildb_views() WHERE view_name = 'pg_am'"),
        ["CREATE TEMP VIEW pg_catalog.pg_am AS SELECT 0 AS oid, 'art' AS amname, NULL AS amhandler, 'i' AS amtype;"]
    );
    assert_eq!(
        query("SELECT relname, relkind, relpersistence FROM pg_catalog.pg_class WHERE relname = 'pg_views'"),
        ["pg_views|v|t"]
    );

    // the system catalog has its schemas
    assert_eq!(
        query("SELECT database_name, schema_name, internal FROM pintaildb_schemas()"),
        [
            "memory|main|true",
            "system|information_schema|true",
            "system|main|true",
            "system|pg_catalog|true",
            "temp|main|true",
        ]
    );
}

#[test]
fn views_of_the_database_come_first_and_temporary_ones_last() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for sql in [
        "CREATE VIEW v AS SELECT 1 a",
        "CREATE TEMP VIEW tv AS SELECT 2 b",
        "CREATE SCHEMA s",
        "CREATE VIEW s.w AS SELECT 3 c",
    ] {
        connection.query(sql).unwrap();
    }
    let result = connection
        .query(
            "SELECT database_name, schema_name, view_name, internal, temporary, column_count, sql, is_bound \
             FROM pintaildb_views() WHERE NOT internal OR view_name = 'tables'",
        )
        .unwrap();
    assert_eq!(
        rows(&result),
        [
            "memory|main|v|false|false|1|CREATE VIEW v AS SELECT 1 AS a;|true",
            "memory|s|w|false|false|1|CREATE VIEW s.w AS SELECT 3 AS c;|true",
            "system|information_schema|tables|true|true|NULL|CREATE TEMP VIEW information_schema.\"tables\" AS (SELECT \
             database_name AS table_catalog, schema_name AS table_schema, table_name, CASE  WHEN (\"temporary\") THEN \
             ('LOCAL TEMPORARY') ELSE 'BASE TABLE' END AS table_type, CAST(NULL AS VARCHAR) AS \
             self_referencing_column_name, CAST(NULL AS VARCHAR) AS reference_generation, CAST(NULL AS VARCHAR) AS \
             user_defined_type_catalog, CAST(NULL AS VARCHAR) AS user_defined_type_schema, CAST(NULL AS VARCHAR) AS \
             user_defined_type_name, 'YES' AS is_insertable_into, 'NO' AS is_typed, CASE  WHEN (\"temporary\") THEN \
             ('PRESERVE') ELSE NULL END AS commit_action, \"comment\" AS TABLE_COMMENT FROM pintaildb_tables()) UNION ALL \
             (SELECT database_name AS table_catalog, schema_name AS table_schema, view_name AS table_name, 'VIEW' AS \
             table_type, NULL AS self_referencing_column_name, NULL AS reference_generation, NULL AS \
             user_defined_type_catalog, NULL AS user_defined_type_schema, NULL AS user_defined_type_name, 'NO' AS \
             is_insertable_into, 'NO' AS is_typed, NULL AS commit_action, \"comment\" AS TABLE_COMMENT FROM \
             pintaildb_views);|false",
            "temp|main|tv|false|true|1|CREATE TEMP VIEW tv AS SELECT 2 AS b;|true",
        ]
    );
    // `information_schema.tables` and `pg_class` list the views of the database alone
    let result = connection
        .query("SELECT table_catalog, table_schema, table_name, table_type FROM information_schema.tables")
        .unwrap();
    assert_eq!(
        rows(&result),
        ["memory|main|v|VIEW", "memory|s|w|VIEW", "temp|main|tv|VIEW"]
    );
    let result = connection
        .query(
            "SELECT n.nspname, c.relname FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace ORDER BY 1, 2",
        )
        .unwrap();
    assert_eq!(rows(&result), ["main|v", "s|w"]);
}
