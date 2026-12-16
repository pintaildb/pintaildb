//! What Flight SQL's key and type metadata commands answer: `GetPrimaryKeys`, `GetImportedKeys`, `GetExportedKeys`
//! and `GetCrossReference`, read from `pintaildb_constraints()`, and `GetXdbcTypeInfo`, the engine's types as JDBC and
//! ODBC drivers know them.

use arrow_flight::sql::metadata::{XdbcTypeInfo, XdbcTypeInfoData, XdbcTypeInfoDataBuilder};
use arrow_flight::sql::{Nullable, Searchable, UpdateDeleteRules, XdbcDataType, XdbcDatetimeSubcode};
use pintaildb::arrow::datatypes::{DataType, Field, Schema};
use std::sync::Arc;

/// The databases a session sees: those that are not the system's.
const VISIBLE: &str = "SELECT database_name FROM pintaildb_databases() WHERE NOT internal";

/// One row per column of each primary key, with its position in the key.
const PRIMARY_KEYS: &str = "SELECT database_name AS catalog_name, schema_name AS db_schema_name, table_name, \
    constraint_column_names[i] AS column_name, constraint_name AS key_name, i::INTEGER AS key_sequence \
    FROM (SELECT *, unnest(generate_series(1, len(constraint_column_names))) AS i FROM pintaildb_constraints() \
    WHERE constraint_type = 'PRIMARY KEY')";

/// One row per column of each foreign key: the column it references, the key it is part of, and the primary or
/// unique key it references. A foreign key references a table of its own schema.
const FOREIGN_KEYS: &str = "WITH fk AS (SELECT database_name, schema_name, table_name, constraint_name, \
    constraint_column_names, referenced_table, referenced_column_names, \
    unnest(generate_series(1, len(constraint_column_names))) AS i FROM pintaildb_constraints() \
    WHERE constraint_type = 'FOREIGN KEY') \
    SELECT fk.database_name AS pk_catalog_name, fk.schema_name AS pk_db_schema_name, \
    fk.referenced_table AS pk_table_name, fk.referenced_column_names[i] AS pk_column_name, \
    fk.database_name AS fk_catalog_name, fk.schema_name AS fk_db_schema_name, fk.table_name AS fk_table_name, \
    fk.constraint_column_names[i] AS fk_column_name, i::INTEGER AS key_sequence, fk.constraint_name AS fk_key_name, \
    pk.constraint_name AS pk_key_name, {rule}::UTINYINT AS update_rule, {rule}::UTINYINT AS delete_rule \
    FROM fk LEFT JOIN pintaildb_constraints() pk ON pk.database_name = fk.database_name \
    AND pk.schema_name = fk.schema_name AND pk.table_name = fk.referenced_table \
    AND pk.constraint_type IN ('PRIMARY KEY', 'UNIQUE') AND pk.constraint_column_names = fk.referenced_column_names";

/// `text` as a SQL string literal.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The conditions that a catalog, schema and table filter of a command put on the columns `prefix` names: one
/// that is not given does not narrow the search, and only the databases the session sees are searched.
fn filters(prefix: &str, catalog: Option<&str>, schema: Option<&str>, table: &str) -> Vec<String> {
    let mut filters = vec![
        format!("{prefix}catalog_name IN ({VISIBLE})"),
        format!("{prefix}table_name = {}", literal(table)),
    ];
    if let Some(catalog) = catalog {
        filters.push(format!("{prefix}catalog_name = {}", literal(catalog)));
    }
    if let Some(schema) = schema {
        filters.push(format!("{prefix}db_schema_name = {}", literal(schema)));
    }
    filters
}

/// `GetPrimaryKeys`: the columns of the primary key of a table, in the order of the spec.
pub(crate) fn primary_keys(catalog: Option<&str>, schema: Option<&str>, table: &str) -> String {
    format!(
        "SELECT * FROM ({PRIMARY_KEYS}) WHERE {} ORDER BY 1, 2, 3, 5, 6",
        filters("", catalog, schema, table).join(" AND ")
    )
}

/// What a foreign key's rows are filtered by.
pub(crate) enum KeySide<'a> {
    /// `GetImportedKeys`: the foreign keys of a table
    Imported {
        catalog: Option<&'a str>,
        schema: Option<&'a str>,
        table: &'a str,
    },
    /// `GetExportedKeys`: the foreign keys that reference a table
    Exported {
        catalog: Option<&'a str>,
        schema: Option<&'a str>,
        table: &'a str,
    },
    /// `GetCrossReference`: the foreign keys of one table that reference another
    Cross {
        pk: (Option<&'a str>, Option<&'a str>, &'a str),
        fk: (Option<&'a str>, Option<&'a str>, &'a str),
    },
}

/// The foreign key rows of a command, in the order of the spec.
pub(crate) fn foreign_keys(side: KeySide<'_>) -> String {
    let (conditions, order) = match side {
        KeySide::Imported { catalog, schema, table } => (filters("fk_", catalog, schema, table), "1, 2, 3, 11, 9"),
        KeySide::Exported { catalog, schema, table } => (filters("pk_", catalog, schema, table), "5, 6, 7, 10, 9"),
        KeySide::Cross { pk, fk } => {
            let mut conditions = filters("pk_", pk.0, pk.1, pk.2);
            conditions.extend(filters("fk_", fk.0, fk.1, fk.2));
            (conditions, "5, 6, 7, 10, 9")
        }
    };
    // The C++ baseline's foreign keys take no ON UPDATE or ON DELETE action: a change that breaks one fails
    let keys = FOREIGN_KEYS.replace("{rule}", &(UpdateDeleteRules::NoAction as i32).to_string());
    format!(
        "SELECT * FROM ({keys}) WHERE {} ORDER BY {order}",
        conditions.join(" AND ")
    )
}

fn text(name: &str, nullable: bool) -> Field {
    Field::new(name, DataType::Utf8, nullable)
}

/// The schema of a `GetPrimaryKeys` answer.
pub(crate) fn primary_keys_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        text("catalog_name", true),
        text("db_schema_name", true),
        text("table_name", false),
        text("column_name", false),
        text("key_name", true),
        Field::new("key_sequence", DataType::Int32, false),
    ]))
}

/// The schema of a `GetImportedKeys`, `GetExportedKeys` or `GetCrossReference` answer.
pub(crate) fn foreign_keys_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        text("pk_catalog_name", true),
        text("pk_db_schema_name", true),
        text("pk_table_name", false),
        text("pk_column_name", false),
        text("fk_catalog_name", true),
        text("fk_db_schema_name", true),
        text("fk_table_name", false),
        text("fk_column_name", false),
        Field::new("key_sequence", DataType::Int32, false),
        text("fk_key_name", true),
        text("pk_key_name", true),
        Field::new("update_rule", DataType::UInt8, false),
        Field::new("delete_rule", DataType::UInt8, false),
    ]))
}

/// A type of the engine as `GetXdbcTypeInfo` gives it: what most types have, the rest set by each.
fn xdbc(type_name: &str, data_type: XdbcDataType, column_size: Option<i32>) -> XdbcTypeInfo {
    XdbcTypeInfo {
        type_name: type_name.to_string(),
        data_type,
        column_size,
        nullable: Nullable::NullabilityNullable,
        searchable: Searchable::Basic,
        local_type_name: Some(type_name.to_string()),
        sql_data_type: data_type,
        ..Default::default()
    }
}

/// An integer type: `bits` wide in binary, `digits` in decimal.
fn integer(type_name: &str, data_type: XdbcDataType, digits: i32, unsigned: bool) -> XdbcTypeInfo {
    XdbcTypeInfo {
        unsigned_attribute: Some(unsigned),
        fixed_prec_scale: true,
        auto_increment: Some(false),
        minimum_scale: Some(0),
        maximum_scale: Some(0),
        num_prec_radix: Some(10),
        ..xdbc(type_name, data_type, Some(digits))
    }
}

/// A date or time type, `characters` long as text.
fn datetime(type_name: &str, data_type: XdbcDataType, characters: i32, subcode: XdbcDatetimeSubcode) -> XdbcTypeInfo {
    XdbcTypeInfo {
        literal_prefix: Some("'".into()),
        literal_suffix: Some("'".into()),
        sql_data_type: XdbcDataType::XdbcDatetime,
        datetime_subcode: Some(subcode),
        ..xdbc(type_name, data_type, Some(characters))
    }
}

/// `GetXdbcTypeInfo`: the engine's types, as ODBC's `SQLGetTypeInfo` and JDBC's `getTypeInfo` describe them.
pub(crate) fn xdbc_type_info() -> Result<XdbcTypeInfoData, String> {
    use XdbcDataType::*;
    let types = [
        XdbcTypeInfo {
            unsigned_attribute: None,
            ..xdbc("BOOLEAN", XdbcBit, Some(1))
        },
        integer("TINYINT", XdbcTinyint, 3, false),
        integer("UTINYINT", XdbcTinyint, 3, true),
        integer("SMALLINT", XdbcSmallint, 5, false),
        integer("USMALLINT", XdbcSmallint, 5, true),
        integer("INTEGER", XdbcInteger, 10, false),
        integer("UINTEGER", XdbcInteger, 10, true),
        integer("BIGINT", XdbcBigint, 19, false),
        integer("UBIGINT", XdbcBigint, 20, true),
        integer("HUGEINT", XdbcNumeric, 39, false),
        integer("UHUGEINT", XdbcNumeric, 39, true),
        XdbcTypeInfo {
            unsigned_attribute: Some(false),
            num_prec_radix: Some(2),
            ..xdbc("FLOAT", XdbcReal, Some(24))
        },
        XdbcTypeInfo {
            unsigned_attribute: Some(false),
            num_prec_radix: Some(2),
            ..xdbc("DOUBLE", XdbcDouble, Some(53))
        },
        XdbcTypeInfo {
            create_params: Some(vec!["precision".into(), "scale".into()]),
            unsigned_attribute: Some(false),
            fixed_prec_scale: true,
            minimum_scale: Some(0),
            maximum_scale: Some(38),
            num_prec_radix: Some(10),
            ..xdbc("DECIMAL", XdbcDecimal, Some(38))
        },
        XdbcTypeInfo {
            literal_prefix: Some("'".into()),
            literal_suffix: Some("'".into()),
            case_sensitive: true,
            searchable: Searchable::Full,
            ..xdbc("VARCHAR", XdbcVarchar, None)
        },
        XdbcTypeInfo {
            literal_prefix: Some("'".into()),
            literal_suffix: Some("'::BLOB".into()),
            ..xdbc("BLOB", XdbcVarbinary, None)
        },
        XdbcTypeInfo {
            literal_prefix: Some("'".into()),
            literal_suffix: Some("'::UUID".into()),
            ..xdbc("UUID", XdbcChar, Some(36))
        },
        // `SQL_CODE_DATE` is 1, as `XdbcSubcodeYear` is numbered
        datetime("DATE", XdbcDate, 10, XdbcDatetimeSubcode::XdbcSubcodeYear),
        datetime("TIME", XdbcTime, 15, XdbcDatetimeSubcode::XdbcSubcodeTime),
        datetime(
            "TIMESTAMP",
            XdbcTimestamp,
            26,
            XdbcDatetimeSubcode::XdbcSubcodeTimestamp,
        ),
        datetime(
            "TIMESTAMP WITH TIME ZONE",
            XdbcTimestamp,
            32,
            XdbcDatetimeSubcode::XdbcSubcodeTimestampWithTimezone,
        ),
        XdbcTypeInfo {
            literal_prefix: Some("INTERVAL '".into()),
            literal_suffix: Some("'".into()),
            ..xdbc("INTERVAL", XdbcInterval, None)
        },
    ];
    let mut builder = XdbcTypeInfoDataBuilder::new();
    for info in types {
        builder.append(info);
    }
    builder.build().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key queries run, and give the columns of their schemas: checked on the engine itself.
    #[test]
    fn key_queries_give_the_columns_of_their_schemas() {
        let database = pintaildb::Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(
                "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER UNIQUE); \
                 CREATE TABLE c (id INTEGER, ak INTEGER REFERENCES a(id))",
            )
            .unwrap();
        let primary = connection.query(&primary_keys(None, None, "a")).unwrap();
        assert_eq!(
            primary.names,
            primary_keys_schema()
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(primary.row_count(), 1);
        for side in [
            KeySide::Imported {
                catalog: None,
                schema: None,
                table: "c",
            },
            KeySide::Exported {
                catalog: Some("memory"),
                schema: Some("main"),
                table: "a",
            },
            KeySide::Cross {
                pk: (None, None, "a"),
                fk: (None, Some("main"), "c"),
            },
        ] {
            let keys = connection.query(&foreign_keys(side)).unwrap();
            assert_eq!(
                keys.names,
                foreign_keys_schema()
                    .fields()
                    .iter()
                    .map(|f| f.name().clone())
                    .collect::<Vec<_>>()
            );
            assert_eq!(keys.row_count(), 1);
        }
        let none = connection.query(&foreign_keys(KeySide::Exported {
            catalog: None,
            schema: None,
            table: "c",
        }));
        assert_eq!(none.unwrap().row_count(), 0);
        // a name with a quote is a literal, not SQL
        assert_eq!(
            connection
                .query(&primary_keys(None, None, "a' OR '1' = '1"))
                .unwrap()
                .row_count(),
            0
        );
    }

    #[test]
    fn type_info_builds() {
        let info = xdbc_type_info().unwrap();
        let batch = info.record_batch(None).unwrap();
        assert_eq!(batch.num_rows(), 22);
        let timestamps = info.record_batch(XdbcDataType::XdbcTimestamp as i32).unwrap();
        assert_eq!(timestamps.num_rows(), 2);
    }
}
