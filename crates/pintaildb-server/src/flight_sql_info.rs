//! What the Flight SQL server says of itself and of its SQL in `GetSqlInfo`: the values ADBC's `GetInfo` and the
//! Flight SQL JDBC driver's `DatabaseMetaData` read. Keywords and function names come from the engine
//! (`pintaildb_keywords()`, `pintaildb_functions()`), so the lists name only what it has, and so do the conversions
//! `SqlSupportsConvert` gives (each cast tried on the engine, phase 221); the rest is how the engine's SQL behaves with
//! its default settings.

use arrow_flight::sql::metadata::{SqlInfoData, SqlInfoDataBuilder};
use arrow_flight::sql::{
    SqlInfo, SqlNullOrdering, SqlOuterJoinsSupportLevel, SqlSupportedCaseSensitivity, SqlSupportedElementActions,
    SqlSupportedGroupBy, SqlSupportedResultSetConcurrency, SqlSupportedResultSetType, SqlSupportedSubqueries,
    SqlSupportedTransaction, SqlSupportedUnions, SqlSupportsConvert, SqlTransactionIsolationLevel, SupportedSqlGrammar,
};
use std::collections::{BTreeMap, BTreeSet};

/// The functions JDBC's escape syntax names (`{fn ...}`, the Open Group CLI list), by `DatabaseMetaData` group; a
/// group lists those of them the engine has.
const NUMERIC: &[&str] = &[
    "abs", "acos", "asin", "atan", "atan2", "ceiling", "cos", "cot", "degrees", "exp", "floor", "log", "log10", "mod",
    "pi", "power", "radians", "rand", "round", "sign", "sin", "sqrt", "tan", "truncate",
];
const STRING: &[&str] = &[
    "ascii",
    "char",
    "concat",
    "difference",
    "insert",
    "lcase",
    "left",
    "length",
    "locate",
    "ltrim",
    "repeat",
    "replace",
    "right",
    "rtrim",
    "soundex",
    "space",
    "substring",
    "ucase",
];
const SYSTEM: &[&str] = &["database", "ifnull", "user"];
const DATETIME: &[&str] = &[
    "curdate",
    "curtime",
    "dayname",
    "dayofmonth",
    "dayofweek",
    "dayofyear",
    "hour",
    "minute",
    "month",
    "monthname",
    "now",
    "quarter",
    "second",
    "timestampadd",
    "timestampdiff",
    "week",
    "year",
];

/// A bitmask of `bits`, as Flight SQL sends a set of an enum's values.
fn mask(bits: &[i32]) -> i32 {
    bits.iter().fold(0, |mask, bit| mask | (1 << bit))
}

/// The names of `group` the engine has, upper case as JDBC gives them.
fn have(group: &[&str], functions: &BTreeSet<String>) -> Vec<String> {
    group
        .iter()
        .filter(|name| functions.contains(**name))
        .map(|name| name.to_ascii_uppercase())
        .collect()
}

/// What `GetSqlInfo` answers, for a server that takes `max_connections` sessions.
pub(crate) fn sql_info(max_connections: usize) -> Result<SqlInfoData, String> {
    let engine = Engine::read().map_err(|error| format!("flight: {error}"))?;
    let (keywords, functions) = (engine.keywords, engine.functions);
    let mut info = SqlInfoDataBuilder::new();

    // the server
    info.append(SqlInfo::FlightSqlServerName, "PintailDB");
    info.append(SqlInfo::FlightSqlServerVersion, env!("CARGO_PKG_VERSION"));
    info.append(SqlInfo::FlightSqlServerArrowVersion, "60");
    info.append(SqlInfo::FlightSqlServerReadOnly, false);
    info.append(SqlInfo::FlightSqlServerSql, true);
    info.append(SqlInfo::FlightSqlServerSubstrait, false);
    info.append(
        SqlInfo::FlightSqlServerTransaction,
        SqlSupportedTransaction::Transaction as i32,
    );
    info.append(SqlInfo::FlightSqlServerCancel, true);
    info.append(SqlInfo::FlightSqlServerBulkIngestion, true);
    info.append(SqlInfo::FlightSqlServerIngestTransactionsSupported, true);

    // names: identifiers fold no case, quoted or not, and are matched without it
    info.append(SqlInfo::SqlDdlCatalog, false);
    info.append(SqlInfo::SqlDdlSchema, true);
    info.append(SqlInfo::SqlDdlTable, true);
    info.append(
        SqlInfo::SqlIdentifierCase,
        SqlSupportedCaseSensitivity::SqlCaseSensitivityCaseInsensitive as i32,
    );
    info.append(SqlInfo::SqlIdentifierQuoteChar, "\"");
    info.append(
        SqlInfo::SqlQuotedIdentifierCase,
        SqlSupportedCaseSensitivity::SqlCaseSensitivityCaseInsensitive as i32,
    );
    info.append(SqlInfo::SqlAllTablesAreSelectable, true);
    // `default_null_order` is NULLS_LAST, for ascending and descending orders alike
    info.append(SqlInfo::SqlNullOrdering, SqlNullOrdering::SqlNullsSortedAtEnd as i32);
    info.append(SqlInfo::SqlKeywords, keywords);
    info.append(SqlInfo::SqlNumericFunctions, have(NUMERIC, &functions));
    info.append(SqlInfo::SqlStringFunctions, have(STRING, &functions));
    info.append(SqlInfo::SqlSystemFunctions, have(SYSTEM, &functions));
    info.append(SqlInfo::SqlDatetimeFunctions, have(DATETIME, &functions));
    // the escape of the name patterns of `GetDbSchemas` and `GetTables`, which match them as Arrow's LIKE does
    info.append(SqlInfo::SqlSearchStringEscape, "\\");
    info.append(SqlInfo::SqlExtraNameCharacters, "");
    info.append(SqlInfo::SqlSchemaTerm, "schema");
    info.append(SqlInfo::SqlProcedureTerm, "procedure");
    info.append(SqlInfo::SqlCatalogTerm, "catalog");
    info.append(SqlInfo::SqlCatalogAtStart, true);
    let in_index = mask(&[SqlSupportedElementActions::SqlElementInIndexDefinitions as i32]);
    info.append(SqlInfo::SqlSchemasSupportedActions, in_index);
    info.append(SqlInfo::SqlCatalogsSupportedActions, in_index);

    // the SQL
    info.append(SqlInfo::SqlSupportsColumnAliasing, true);
    info.append(SqlInfo::SqlNullPlusNullIsNull, true);
    info.append(SqlInfo::SqlSupportsConvert, engine.convert);
    info.append(SqlInfo::SqlSupportsTableCorrelationNames, true);
    info.append(SqlInfo::SqlSupportsDifferentTableCorrelationNames, false);
    info.append(SqlInfo::SqlSupportsExpressionsInOrderBy, true);
    info.append(SqlInfo::SqlSupportsOrderByUnrelated, true);
    info.append(
        SqlInfo::SqlSupportedGroupBy,
        mask(&[
            SqlSupportedGroupBy::SqlGroupByUnrelated as i32,
            SqlSupportedGroupBy::SqlGroupByBeyondSelect as i32,
        ]),
    );
    info.append(SqlInfo::SqlSupportsLikeEscapeClause, true);
    info.append(SqlInfo::SqlSupportsNonNullableColumns, true);
    info.append(
        SqlInfo::SqlSupportedGrammar,
        mask(&[
            SupportedSqlGrammar::SqlMinimumGrammar as i32,
            SupportedSqlGrammar::SqlCoreGrammar as i32,
        ]),
    );
    // ANSI-92 entry SQL, value 0 of `SupportedAnsi92SqlGrammarLevel` (which arrow-flight does not export)
    info.append(SqlInfo::SqlAnsi92SupportedLevel, mask(&[0]));
    info.append(SqlInfo::SqlSupportsIntegrityEnhancementFacility, true);
    info.append(
        SqlInfo::SqlOuterJoinsSupportLevel,
        SqlOuterJoinsSupportLevel::SqlFullOuterJoins as i32,
    );
    info.append(SqlInfo::SqlSupportedPositionedCommands, 0i32);
    info.append(SqlInfo::SqlSelectForUpdateSupported, false);
    info.append(SqlInfo::SqlStoredProceduresSupported, false);
    info.append(
        SqlInfo::SqlSupportedSubqueries,
        mask(&[
            SqlSupportedSubqueries::SqlSubqueriesInComparisons as i32,
            SqlSupportedSubqueries::SqlSubqueriesInExists as i32,
            SqlSupportedSubqueries::SqlSubqueriesInIns as i32,
            SqlSupportedSubqueries::SqlSubqueriesInQuantifieds as i32,
        ]),
    );
    info.append(SqlInfo::SqlCorrelatedSubqueriesSupported, true);
    info.append(
        SqlInfo::SqlSupportedUnions,
        mask(&[
            SqlSupportedUnions::SqlUnion as i32,
            SqlSupportedUnions::SqlUnionAll as i32,
        ]),
    );

    // limits: 0 is none
    for limit in [
        SqlInfo::SqlMaxBinaryLiteralLength,
        SqlInfo::SqlMaxCharLiteralLength,
        SqlInfo::SqlMaxColumnNameLength,
        SqlInfo::SqlMaxColumnsInGroupBy,
        SqlInfo::SqlMaxColumnsInIndex,
        SqlInfo::SqlMaxColumnsInOrderBy,
        SqlInfo::SqlMaxColumnsInSelect,
        SqlInfo::SqlMaxColumnsInTable,
        SqlInfo::SqlMaxCursorNameLength,
        SqlInfo::SqlMaxIndexLength,
        SqlInfo::SqlDbSchemaNameLength,
        SqlInfo::SqlMaxProcedureNameLength,
        SqlInfo::SqlMaxCatalogNameLength,
        SqlInfo::SqlMaxRowSize,
        SqlInfo::SqlMaxStatementLength,
        SqlInfo::SqlMaxStatements,
        SqlInfo::SqlMaxTableNameLength,
        SqlInfo::SqlMaxTablesInSelect,
        SqlInfo::SqlMaxUsernameLength,
    ] {
        info.append(limit, 0i64);
    }
    info.append(SqlInfo::SqlMaxConnections, max_connections as i64);
    info.append(SqlInfo::SqlMaxRowSizeIncludesBlobs, true);

    // transactions: snapshot isolation, which reads as repeatable read; DDL runs inside a transaction
    let repeatable_read = SqlTransactionIsolationLevel::SqlTransactionRepeatableRead as i32;
    info.append(SqlInfo::SqlDefaultTransactionIsolation, repeatable_read);
    info.append(SqlInfo::SqlTransactionsSupported, true);
    info.append(
        SqlInfo::SqlSupportedTransactionsIsolationLevels,
        mask(&[repeatable_read]),
    );
    info.append(SqlInfo::SqlDataDefinitionCausesTransactionCommit, false);
    info.append(SqlInfo::SqlDataDefinitionsInTransactionsIgnored, false);
    info.append(SqlInfo::SqlSavepointsSupported, false);

    // results: read forward once, never updated through
    info.append(
        SqlInfo::SqlSupportedResultSetTypes,
        mask(&[SqlSupportedResultSetType::SqlResultSetTypeForwardOnly as i32]),
    );
    let read_only = mask(&[SqlSupportedResultSetConcurrency::SqlResultSetConcurrencyReadOnly as i32]);
    info.append(SqlInfo::SqlSupportedConcurrenciesForResultSetUnspecified, 0i32);
    info.append(SqlInfo::SqlSupportedConcurrenciesForResultSetForwardOnly, read_only);
    info.append(SqlInfo::SqlSupportedConcurrenciesForResultSetScrollSensitive, 0i32);
    info.append(SqlInfo::SqlSupportedConcurrenciesForResultSetScrollInsensitive, 0i32);
    // a prepared statement binds a batch of parameter rows, a run each, as ADBC's bulk bind does
    info.append(SqlInfo::SqlBatchUpdatesSupported, true);
    info.append(SqlInfo::SqlNamedParametersSupported, false);
    info.append(SqlInfo::SqlLocatorsUpdateCopy, false);
    info.append(SqlInfo::SqlStoredFunctionsUsingCallSyntaxSupported, false);

    info.build().map_err(|error| error.to_string())
}

/// The JDBC types `SqlSupportsConvert` speaks of, each with the engine type it stands for and a value of it to cast.
const CONVERT: &[(SqlSupportsConvert, &str, &str)] = &[
    (SqlSupportsConvert::SqlConvertBigint, "BIGINT", "1"),
    (SqlSupportsConvert::SqlConvertBinary, "BLOB", "'\\x01'"),
    (SqlSupportsConvert::SqlConvertBit, "BOOLEAN", "true"),
    (SqlSupportsConvert::SqlConvertChar, "VARCHAR", "'1'"),
    (SqlSupportsConvert::SqlConvertDate, "DATE", "'2020-01-02'"),
    (SqlSupportsConvert::SqlConvertDecimal, "DECIMAL(18, 3)", "1.5"),
    (SqlSupportsConvert::SqlConvertFloat, "DOUBLE", "1.5"),
    (SqlSupportsConvert::SqlConvertInteger, "INTEGER", "1"),
    (SqlSupportsConvert::SqlConvertIntervalDayTime, "INTERVAL", "'1 day'"),
    (SqlSupportsConvert::SqlConvertIntervalYearMonth, "INTERVAL", "'1 month'"),
    (SqlSupportsConvert::SqlConvertLongvarbinary, "BLOB", "'\\x01'"),
    (SqlSupportsConvert::SqlConvertLongvarchar, "VARCHAR", "'1'"),
    (SqlSupportsConvert::SqlConvertNumeric, "DECIMAL(18, 3)", "1.5"),
    (SqlSupportsConvert::SqlConvertReal, "FLOAT", "1.5"),
    (SqlSupportsConvert::SqlConvertSmallint, "SMALLINT", "1"),
    (SqlSupportsConvert::SqlConvertTime, "TIME", "'01:02:03'"),
    (
        SqlSupportsConvert::SqlConvertTimestamp,
        "TIMESTAMP",
        "'2020-01-02 03:04:05'",
    ),
    (SqlSupportsConvert::SqlConvertTinyint, "TINYINT", "1"),
    (SqlSupportsConvert::SqlConvertVarbinary, "BLOB", "'\\x01'"),
    (SqlSupportsConvert::SqlConvertVarchar, "VARCHAR", "'1'"),
];

/// What `GetSqlInfo` reads of the engine, from a database of its own: what every session's connection has before
/// any extension or macro of its own.
struct Engine {
    /// its keywords, upper case
    keywords: Vec<String>,
    /// the names of its scalar functions and macros
    functions: BTreeSet<String>,
    /// for each JDBC type, those it casts to
    convert: BTreeMap<i32, Vec<i32>>,
}

impl Engine {
    fn read() -> pintaildb::Result<Self> {
        let database = pintaildb::Database::open_in_memory()?;
        let mut connection = database.connect()?;
        let mut names = |sql: &str| -> pintaildb::Result<Vec<String>> {
            let result = connection.query(sql)?;
            Ok((0..result.row_count())
                .filter_map(|row| result.value(0, row).try_to_string().ok())
                .collect())
        };
        let keywords = names("SELECT DISTINCT upper(keyword_name) AS k FROM pintaildb_keywords() ORDER BY k")?;
        let functions = names(
            "SELECT DISTINCT function_name FROM pintaildb_functions() WHERE function_type IN ('scalar', 'macro')",
        )?;
        let convert = conversions(&mut connection)?;
        Ok(Engine {
            keywords,
            functions: functions.into_iter().collect(),
            convert,
        })
    }
}

/// For each JDBC type of `CONVERT`, those whose engine types its engine type casts to. A cast is tried on a value:
/// the engine binds every cast and refuses one it has not got only when it runs it, as C++ does, with
/// "Unimplemented type for cast"; any other error (a value the target can't hold) still means the cast is there.
fn conversions(connection: &mut pintaildb::Connection) -> pintaildb::Result<BTreeMap<i32, Vec<i32>>> {
    let mut casts: BTreeMap<(&str, &str), bool> = BTreeMap::new();
    let mut convert = BTreeMap::new();
    for (from, from_type, value) in CONVERT {
        let mut targets = Vec::new();
        for (to, to_type, _) in CONVERT {
            let key = (*from_type, *to_type);
            let casts_to = match casts.get(&key) {
                Some(&known) => known,
                None => {
                    let sql = format!("SELECT CAST(CAST({value} AS {from_type}) AS {to_type})");
                    let known = match connection.query(&sql) {
                        Ok(_) => true,
                        Err(error) if error.to_string().contains("Unimplemented type for cast") => false,
                        Err(_) => true,
                    };
                    casts.insert(key, known);
                    known
                }
            };
            if casts_to {
                targets.push(*to as i32);
            }
        }
        convert.insert(*from as i32, targets);
    }
    Ok(convert)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_function_lists_name_what_the_engine_has() {
        let Engine {
            keywords, functions, ..
        } = Engine::read().unwrap();
        assert!(keywords.iter().any(|k| k == "SELECT"));
        assert!(keywords.iter().any(|k| k == "PIVOT"));
        assert_eq!(have(&["abs", "no_such_function"], &functions), ["ABS"]);
        for (group, some) in [(NUMERIC, "ATAN2"), (STRING, "LCASE"), (DATETIME, "DAYNAME")] {
            assert!(have(group, &functions).iter().any(|name| name == some), "{some}");
        }
        sql_info(100).unwrap();
    }

    #[test]
    fn conversions_are_the_casts_the_engine_has() {
        let convert = Engine::read().unwrap().convert;
        let to = |from: SqlSupportsConvert| convert[&(from as i32)].clone();
        let (varchar, date, integer) = (
            SqlSupportsConvert::SqlConvertVarchar as i32,
            SqlSupportsConvert::SqlConvertDate as i32,
            SqlSupportsConvert::SqlConvertInteger as i32,
        );
        // every type casts to text and to itself; text casts to every type
        for (from, targets) in &convert {
            assert!(
                targets.contains(&varchar) && targets.contains(from),
                "{from}: {targets:?}"
            );
        }
        assert_eq!(to(SqlSupportsConvert::SqlConvertVarchar).len(), CONVERT.len());
        // an integer is no date, and a date no integer, as in C++
        assert!(to(SqlSupportsConvert::SqlConvertInteger).contains(&varchar));
        assert!(!to(SqlSupportsConvert::SqlConvertInteger).contains(&date));
        assert!(!to(SqlSupportsConvert::SqlConvertDate).contains(&integer));
        assert!(to(SqlSupportsConvert::SqlConvertDate).contains(&(SqlSupportsConvert::SqlConvertTimestamp as i32)));
    }

    /// The casts among `CONVERT`'s engine types that C++ baseline 2.0.1 refuses with "Unimplemented type for cast".
    const CPP_REFUSES: &str = "
BIGINT -> BLOB
BIGINT -> DATE
BIGINT -> INTERVAL
BIGINT -> TIME
BIGINT -> TIMESTAMP
BLOB -> BIGINT
BLOB -> BOOLEAN
BLOB -> DATE
BLOB -> DECIMAL(18, 3)
BLOB -> DOUBLE
BLOB -> INTEGER
BLOB -> INTERVAL
BLOB -> FLOAT
BLOB -> SMALLINT
BLOB -> TIME
BLOB -> TIMESTAMP
BLOB -> TINYINT
BOOLEAN -> BLOB
BOOLEAN -> DATE
BOOLEAN -> INTERVAL
BOOLEAN -> TIME
BOOLEAN -> TIMESTAMP
DATE -> BIGINT
DATE -> BLOB
DATE -> BOOLEAN
DATE -> DECIMAL(18, 3)
DATE -> DOUBLE
DATE -> INTEGER
DATE -> INTERVAL
DATE -> FLOAT
DATE -> SMALLINT
DATE -> TIME
DATE -> TINYINT
DECIMAL(18, 3) -> BLOB
DECIMAL(18, 3) -> DATE
DECIMAL(18, 3) -> INTERVAL
DECIMAL(18, 3) -> TIME
DECIMAL(18, 3) -> TIMESTAMP
DOUBLE -> BLOB
DOUBLE -> DATE
DOUBLE -> INTERVAL
DOUBLE -> TIME
DOUBLE -> TIMESTAMP
INTEGER -> BLOB
INTEGER -> DATE
INTEGER -> INTERVAL
INTEGER -> TIME
INTEGER -> TIMESTAMP
INTERVAL -> BIGINT
INTERVAL -> BLOB
INTERVAL -> BOOLEAN
INTERVAL -> DATE
INTERVAL -> DECIMAL(18, 3)
INTERVAL -> DOUBLE
INTERVAL -> INTEGER
INTERVAL -> FLOAT
INTERVAL -> SMALLINT
INTERVAL -> TIME
INTERVAL -> TIMESTAMP
INTERVAL -> TINYINT
FLOAT -> BLOB
FLOAT -> DATE
FLOAT -> INTERVAL
FLOAT -> TIME
FLOAT -> TIMESTAMP
SMALLINT -> BLOB
SMALLINT -> DATE
SMALLINT -> INTERVAL
SMALLINT -> TIME
SMALLINT -> TIMESTAMP
TIME -> BIGINT
TIME -> BLOB
TIME -> BOOLEAN
TIME -> DATE
TIME -> DECIMAL(18, 3)
TIME -> DOUBLE
TIME -> INTEGER
TIME -> INTERVAL
TIME -> FLOAT
TIME -> SMALLINT
TIME -> TIMESTAMP
TIME -> TINYINT
TIMESTAMP -> BIGINT
TIMESTAMP -> BLOB
TIMESTAMP -> BOOLEAN
TIMESTAMP -> DECIMAL(18, 3)
TIMESTAMP -> DOUBLE
TIMESTAMP -> INTEGER
TIMESTAMP -> INTERVAL
TIMESTAMP -> FLOAT
TIMESTAMP -> SMALLINT
TIMESTAMP -> TINYINT
TINYINT -> BLOB
TINYINT -> DATE
TINYINT -> INTERVAL
TINYINT -> TIME
TINYINT -> TIMESTAMP
";

    #[test]
    fn the_engine_refuses_the_casts_cpp_refuses() {
        let mut connection = pintaildb::Database::open_in_memory().unwrap().connect().unwrap();
        conversions(&mut connection).unwrap();
        let mut refused = Vec::new();
        // each engine type once, with one of its values
        let types: BTreeMap<&str, &str> = CONVERT.iter().map(|(_, ty, value)| (*ty, *value)).collect();
        for (from, value) in &types {
            for to in types.keys() {
                let sql = format!("SELECT CAST(CAST({value} AS {from}) AS {to})");
                if let Err(error) = connection.query(&sql)
                    && error.to_string().contains("Unimplemented type for cast")
                {
                    refused.push(format!("{from} -> {to}"));
                }
            }
        }
        let mut cpp: Vec<String> = CPP_REFUSES
            .lines()
            .filter(|line| !line.is_empty())
            .map(String::from)
            .collect();
        cpp.sort();
        refused.sort();
        assert_eq!(refused, cpp);
    }

    #[test]
    fn a_mask_sets_the_bit_of_each_value() {
        assert_eq!(mask(&[]), 0);
        assert_eq!(mask(&[0, 3]), 0b1001);
    }
}
