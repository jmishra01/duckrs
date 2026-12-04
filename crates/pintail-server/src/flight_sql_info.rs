//! What the Flight SQL server says of itself and of its SQL in `GetSqlInfo`: the values ADBC's `GetInfo` and the
//! Flight SQL JDBC driver's `DatabaseMetaData` read. Keywords and function names come from the engine
//! (`duckdb_keywords()`, `duckdb_functions()`), so the lists name only what it has; the rest is how the engine's SQL
//! behaves with its default settings.

use arrow_flight::sql::metadata::{SqlInfoData, SqlInfoDataBuilder};
use arrow_flight::sql::{
    SqlInfo, SqlNullOrdering, SqlOuterJoinsSupportLevel, SqlSupportedCaseSensitivity, SqlSupportedElementActions,
    SqlSupportedGroupBy, SqlSupportedResultSetConcurrency, SqlSupportedResultSetType, SqlSupportedSubqueries,
    SqlSupportedTransaction, SqlSupportedUnions, SqlTransactionIsolationLevel, SupportedSqlGrammar,
};
use std::collections::BTreeSet;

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
    let (keywords, functions) = engine_names().map_err(|error| format!("flight: {error}"))?;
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

/// The engine's keywords (upper case) and the names of its scalar functions and macros, read from a database of
/// its own: what every session's connection has before any extension or macro of its own.
fn engine_names() -> pintail::Result<(Vec<String>, BTreeSet<String>)> {
    let database = pintail::Database::open_in_memory()?;
    let mut connection = database.connect()?;
    let mut names = |sql: &str| -> pintail::Result<Vec<String>> {
        let result = connection.query(sql)?;
        Ok((0..result.row_count())
            .filter_map(|row| result.value(0, row).try_to_string().ok())
            .collect())
    };
    let keywords = names("SELECT DISTINCT upper(keyword_name) AS k FROM duckdb_keywords() ORDER BY k")?;
    let functions =
        names("SELECT DISTINCT function_name FROM duckdb_functions() WHERE function_type IN ('scalar', 'macro')")?;
    Ok((keywords, functions.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_function_lists_name_what_the_engine_has() {
        let (keywords, functions) = engine_names().unwrap();
        assert!(keywords.iter().any(|k| k == "SELECT"));
        assert!(keywords.iter().any(|k| k == "PIVOT"));
        assert_eq!(have(&["abs", "no_such_function"], &functions), ["ABS"]);
        for (group, some) in [(NUMERIC, "ATAN2"), (STRING, "LCASE"), (DATETIME, "DAYNAME")] {
            assert!(have(group, &functions).iter().any(|name| name == some), "{some}");
        }
        sql_info(100).unwrap();
    }

    #[test]
    fn a_mask_sets_the_bit_of_each_value() {
        assert_eq!(mask(&[]), 0);
        assert_eq!(mask(&[0, 3]), 0b1001);
    }
}
