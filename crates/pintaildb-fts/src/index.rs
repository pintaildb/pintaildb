//! The PRAGMAs of the extension and the SQL they run (`fts_indexing.cpp`, `fts_index_builder.cpp`,
//! `fts_index_maintenance.cpp`, `fts_index_common.cpp` and `fts_sql_template.cpp`).
//!
//! An index is SQL: `PRAGMA create_fts_index` gives the statements that make the schema `fts_<schema>_<table>` with
//! its tables (`docs`, `terms`, `dict`, `stats`, `fields`, `stopwords`, and with `layered_search` the sidecars), the
//! macros `tokenize` and `match_bm25` (and the layered search macros), and with `incremental` the triggers that keep
//! the index in step with the table. The templates are the extension's, in `src/sql`.

use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{PragmaContext, PragmaUdf};
use pintaildb_parser::ast::{sql_identifier, sql_string};
use std::collections::{HashMap, HashSet};

/// The SQL templates (`FTS_SQL_ASSETS`): name and text.
mod assets {
    pub const SCHEMA_SETUP: (&str, &str) = ("schema_setup", include_str!("sql/index/schema_setup.sql"));
    pub const ENGLISH_STOPWORDS: (&str, &str) = ("english_stopwords", include_str!("sql/index/english_stopwords.sql"));
    pub const IMPORT_STOPWORDS: (&str, &str) = ("import_stopwords", include_str!("sql/index/import_stopwords.sql"));
    pub const TOKENIZE_MACRO: (&str, &str) = ("tokenize_macro", include_str!("sql/index/tokenize_macro.sql"));
    pub const INDEX_TABLES: (&str, &str) = ("index_tables", include_str!("sql/index/index_tables.sql"));
    pub const TOKENIZE_FIELD: (&str, &str) = ("tokenize_field", include_str!("sql/index/tokenize_field.sql"));
    pub const BUILD_RAW_DICT: (&str, &str) = ("build_raw_dict", include_str!("sql/index/build_raw_dict.sql"));
    pub const RAW_DICT_TABLE: (&str, &str) = ("raw_dict_table", include_str!("sql/index/raw_dict_table.sql"));
    pub const LAYERED_SIDECARS: (&str, &str) = ("layered_sidecars", include_str!("sql/index/layered_sidecars.sql"));
    pub const FIELD_SCORING_VALIDATION_CTES: (&str, &str) = (
        "field_scoring_validation_ctes",
        include_str!("sql/query/field_scoring_validation_ctes.sql"),
    );
    pub const FIELD_SCORING_CONFIG_CTES: (&str, &str) = (
        "field_scoring_config_ctes",
        include_str!("sql/query/field_scoring_config_ctes.sql"),
    );
    pub const FIELD_SCORING_SCORE_CTES: (&str, &str) = (
        "field_scoring_score_ctes",
        include_str!("sql/query/field_scoring_score_ctes.sql"),
    );
    pub const MATCH_BM25: (&str, &str) = ("match_bm25", include_str!("sql/query/match_bm25.sql"));
    pub const SEARCH_LAYERED_BM25: (&str, &str) =
        ("search_layered_bm25", include_str!("sql/query/search_layered_bm25.sql"));
    pub const MATCH_LAYERED_BM25: (&str, &str) =
        ("match_layered_bm25", include_str!("sql/query/match_layered_bm25.sql"));
    pub const SEARCH_LAYERED_BM25_QUERY: (&str, &str) = (
        "search_layered_bm25_query",
        include_str!("sql/query/search_layered_bm25_query.sql"),
    );
    pub const MATCH_LAYERED_BM25_QUERY: (&str, &str) = (
        "match_layered_bm25_query",
        include_str!("sql/query/match_layered_bm25_query.sql"),
    );
    pub const INCREMENTAL_INDEX_SETUP: (&str, &str) = (
        "incremental_index_setup",
        include_str!("sql/maintenance/incremental_index_setup.sql"),
    );
    pub const CLUSTERED_INCREMENTAL_INDEX_SETUP: (&str, &str) = (
        "clustered_incremental_index_setup",
        include_str!("sql/maintenance/clustered_incremental_index_setup.sql"),
    );
    pub const STATS_DELTA_UPDATE: (&str, &str) = (
        "stats_delta_update",
        include_str!("sql/maintenance/stats_delta_update.sql"),
    );
    pub const LAYERED_AFFECTED_TERM_IDS: (&str, &str) = (
        "layered_affected_term_ids",
        include_str!("sql/maintenance/layered_affected_term_ids.sql"),
    );
    pub const LAYERED_INSERT_NEW_TERMS: (&str, &str) = (
        "layered_insert_new_terms",
        include_str!("sql/maintenance/layered_insert_new_terms.sql"),
    );
    pub const LAYERED_INSERT_DF: (&str, &str) = (
        "layered_insert_df",
        include_str!("sql/maintenance/layered_insert_df.sql"),
    );
    pub const LAYERED_DELETE_BEFORE_TERMS: (&str, &str) = (
        "layered_delete_before_terms",
        include_str!("sql/maintenance/layered_delete_before_terms.sql"),
    );
    pub const LAYERED_DELETE_AFTER_DF: (&str, &str) = (
        "layered_delete_after_df",
        include_str!("sql/maintenance/layered_delete_after_df.sql"),
    );
    pub const INSERT_DOCS_CTE: (&str, &str) = ("insert_docs_cte", include_str!("sql/maintenance/insert_docs_cte.sql"));
    pub const INSERT_TOKEN_DOCS_CTE: (&str, &str) = (
        "insert_token_docs_cte",
        include_str!("sql/maintenance/insert_token_docs_cte.sql"),
    );
    pub const TOKENIZE_INSERTED_FIELD: (&str, &str) = (
        "tokenize_inserted_field",
        include_str!("sql/maintenance/tokenize_inserted_field.sql"),
    );
    pub const LAYERED_INSERT_TOKEN_CTES: (&str, &str) = (
        "layered_insert_token_ctes",
        include_str!("sql/maintenance/layered_insert_token_ctes.sql"),
    );
    pub const INSERT_TRIGGERS: (&str, &str) = ("insert_triggers", include_str!("sql/maintenance/insert_triggers.sql"));
    pub const CLUSTERED_INSERT_TOKEN_CTES: (&str, &str) = (
        "clustered_insert_token_ctes",
        include_str!("sql/maintenance/clustered_insert_token_ctes.sql"),
    );
    pub const CLUSTERED_INSERT_TRIGGERS: (&str, &str) = (
        "clustered_insert_triggers",
        include_str!("sql/maintenance/clustered_insert_triggers.sql"),
    );
    pub const TOKENIZE_DELETED_FIELD: (&str, &str) = (
        "tokenize_deleted_field",
        include_str!("sql/maintenance/tokenize_deleted_field.sql"),
    );
    pub const DELETE_TOKEN_CTES: (&str, &str) = (
        "delete_token_ctes",
        include_str!("sql/maintenance/delete_token_ctes.sql"),
    );
    pub const DELETE_TRIGGERS: (&str, &str) = ("delete_triggers", include_str!("sql/maintenance/delete_triggers.sql"));
    pub const CLUSTERED_DELETE_TRIGGERS: (&str, &str) = (
        "clustered_delete_triggers",
        include_str!("sql/maintenance/clustered_delete_triggers.sql"),
    );
}

// ------------------------------------------------------------------------------------------------ templates

/// `SQLTemplateArgument`: SQL put in place of a placeholder.
struct Arg(String);

impl Arg {
    /// `Identifier`: an identifier, quoted where it needs to be.
    fn identifier(value: &str) -> Self {
        Self(sql_identifier(value))
    }

    /// `QualifiedIdentifier`
    fn qualified(parts: &[&str]) -> Self {
        Self(
            parts
                .iter()
                .map(|part| sql_identifier(part))
                .collect::<Vec<_>>()
                .join("."),
        )
    }

    /// `StringLiteral`
    fn string(value: &str) -> Self {
        Self(sql_string(value))
    }

    fn integer(value: usize) -> Self {
        Self(value.to_string())
    }

    /// `TrustedSQL`: SQL of the extension's own, or another rendered template.
    fn sql(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

fn is_placeholder_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `RenderSQLTemplate`: the template with each `{{name}}` replaced by its binding. A placeholder without a binding,
/// a binding without a placeholder, or a malformed one is an internal error, as in the extension.
fn render(asset: (&str, &str), bindings: Vec<(&str, Arg)>) -> String {
    let (source, template) = asset;
    let mut map = HashMap::new();
    for (name, arg) in &bindings {
        assert!(
            is_placeholder_name(name),
            "Malformed binding '{name}' for SQL template '{source}'"
        );
        assert!(
            map.insert(*name, arg.0.as_str()).is_none(),
            "Duplicate binding '{name}' for SQL template '{source}'"
        );
    }
    let mut result = String::with_capacity(template.len());
    let mut used = HashSet::new();
    let mut rest = template;
    loop {
        let open = rest.find("{{");
        if let Some(close) = rest.find("}}")
            && open.is_none_or(|open| close < open)
        {
            panic!("Malformed placeholder in SQL template '{source}'");
        }
        let Some(open) = open else {
            result.push_str(rest);
            break;
        };
        result.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        let close = after
            .find("}}")
            .filter(|close| after.find("{{").is_none_or(|next| *close < next))
            .unwrap_or_else(|| panic!("Malformed placeholder in SQL template '{source}'"));
        let name = &after[..close];
        assert!(
            is_placeholder_name(name),
            "Malformed placeholder '{{{{{name}}}}}' in SQL template '{source}'"
        );
        let value = map
            .get(name)
            .unwrap_or_else(|| panic!("Missing binding '{name}' for SQL template '{source}'"));
        result.push_str(value);
        used.insert(name.to_string());
        rest = &after[close + 2..];
    }
    for (name, _) in &bindings {
        assert!(
            used.contains(*name),
            "Unknown binding '{name}' for SQL template '{source}'"
        );
    }
    result
}

// ------------------------------------------------------------------------------------------------ names

/// `QualifiedName`: a table, its schema, and its database ("" for the default one).
#[derive(Clone, Debug, Default)]
struct QualifiedName {
    catalog: String,
    schema: String,
    name: String,
}

/// `QualifiedName::ParseComponents`: the parts of a dotted name, with double-quoted parts unquoted.
fn parse_components(input: &str) -> Result<Vec<String>> {
    let error = |message: &str| Err(Error::new(ErrorKind::Parser, format!("{message} (input: {input})")));
    let bytes = input.as_bytes();
    let mut parts = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let mut entry = Vec::new();
        if bytes[at] == b'"' {
            at += 1;
            let mut closed = false;
            while at < bytes.len() {
                if bytes[at] == b'"' {
                    if bytes.get(at + 1) == Some(&b'"') {
                        entry.push(b'"');
                        at += 2;
                        continue;
                    }
                    at += 1;
                    closed = true;
                    break;
                }
                entry.push(bytes[at]);
                at += 1;
            }
            if !closed {
                return error("Unterminated quote in qualified name!");
            }
            if entry.is_empty() {
                return error("Zero-length delimited identifier in qualified name!");
            }
            if at < bytes.len() && bytes[at] != b'.' {
                return error("Unexpected character after a quoted identifier in a qualified name!");
            }
        } else {
            while at < bytes.len() && bytes[at] != b'.' {
                if bytes[at] == b'"' {
                    return error("Unexpected quote in the middle of a qualified name component!");
                }
                entry.push(bytes[at]);
                at += 1;
            }
        }
        parts.push(String::from_utf8_lossy(&entry).into_owned());
        if at < bytes.len() {
            at += 1;
        }
    }
    Ok(parts)
}

/// `GetQualifiedName`: the name parsed, with the default schema of its database when it names none.
fn qualified_name(context: &dyn PragmaContext, text: &str) -> Result<QualifiedName> {
    let mut parts = parse_components(text)?;
    let name = parts.pop().unwrap_or_default();
    let schema = parts.pop().unwrap_or_default();
    let catalog = parts.pop().unwrap_or_default();
    if !schema.is_empty() {
        return Ok(QualifiedName { catalog, schema, name });
    }
    let Some(schema) = context.default_schema(&catalog) else {
        return Err(Error::new(
            ErrorKind::Catalog,
            format!(
                "cannot resolve '{text}' - catalog '{catalog}' has no default schema, qualify the name with a schema"
            ),
        ));
    };
    Ok(QualifiedName { catalog, schema, name })
}

/// `GetFTSSchemaName`
fn fts_schema_name(q: &QualifiedName) -> String {
    format!("fts_{}_{}", q.schema, q.name)
}

/// `GetFTSSchema`
fn fts_schema(q: &QualifiedName) -> String {
    let mut result = if q.catalog.is_empty() {
        String::new()
    } else {
        sql_identifier(&q.catalog) + "."
    };
    result += &sql_identifier(&fts_schema_name(q));
    result
}

/// `GetFTSSchemaArgument`
fn fts_schema_arg(q: &QualifiedName) -> Arg {
    let name = fts_schema_name(q);
    if q.catalog.is_empty() {
        Arg::qualified(&[&name])
    } else {
        Arg::qualified(&[&q.catalog, &name])
    }
}

/// `GetQualifiedTableArgument`
fn table_arg(q: &QualifiedName) -> Arg {
    if q.catalog.is_empty() {
        Arg::qualified(&[&q.schema, &q.name])
    } else {
        Arg::qualified(&[&q.catalog, &q.schema, &q.name])
    }
}

fn trigger_names(q: &QualifiedName, kind: &str, suffixes: &[&str]) -> Vec<String> {
    let prefix = format!("__fts_{}_{kind}_", fts_schema_name(q));
    suffixes.iter().map(|suffix| format!("{prefix}{suffix}")).collect()
}

fn insert_trigger_names(q: &QualifiedName) -> Vec<String> {
    trigger_names(
        q,
        "ai",
        &["00_docs", "10_dict_insert", "20_terms", "30_dict_df", "40_stats"],
    )
}

fn clustered_insert_trigger_names(q: &QualifiedName) -> Vec<String> {
    trigger_names(
        q,
        "ai",
        &["00_docs", "10_dict_insert", "20_terms_store", "30_dict_df", "40_stats"],
    )
}

fn delete_trigger_names(q: &QualifiedName) -> Vec<String> {
    trigger_names(
        q,
        "ad",
        &["00_dict_df", "10_terms", "15_stats", "20_docs", "30_dict_prune"],
    )
}

fn clustered_delete_trigger_names(q: &QualifiedName) -> Vec<String> {
    trigger_names(
        q,
        "ad",
        &["00_dict_df", "10_terms_store", "15_stats", "20_docs", "30_dict_prune"],
    )
}

fn layered_insert_trigger_names(q: &QualifiedName) -> Vec<String> {
    trigger_names(
        q,
        "ai",
        &[
            "15_term_stats",
            "16_term_stats_by_len",
            "17_term_grams",
            "18_raw_dict",
            "19_term_prefixes",
            "35_term_stats_df",
            "36_term_stats_by_len_df",
            "37_raw_dict_df",
        ],
    )
}

fn layered_delete_trigger_names(q: &QualifiedName) -> Vec<String> {
    trigger_names(
        q,
        "ad",
        &[
            "05_raw_dict_df",
            "21_term_prefixes_prune",
            "22_raw_dict_prune",
            "23_term_stats_df",
            "24_term_stats_by_len_df",
            "25_term_grams_prune",
            "26_term_stats_by_len_prune",
            "27_term_stats_prune",
        ],
    )
}

/// `GetFTSTriggerNames`: every trigger an index may have, including the delete trigger of indexes made before delta
/// statistics.
fn all_trigger_names(q: &QualifiedName) -> Vec<String> {
    let mut result = insert_trigger_names(q);
    result.extend(layered_insert_trigger_names(q));
    result.extend(delete_trigger_names(q));
    result.extend(clustered_insert_trigger_names(q));
    result.extend(clustered_delete_trigger_names(q));
    result.extend(layered_delete_trigger_names(q));
    result.push(format!("__fts_{}_ad_40_stats", fts_schema_name(q)));
    result
}

fn build_terms_table(q: &QualifiedName) -> String {
    sql_identifier(&format!("__fts_build_terms_{}", fts_schema_name(q)))
}

fn build_dict_table(q: &QualifiedName) -> String {
    sql_identifier(&format!("__fts_build_dict_{}", fts_schema_name(q)))
}

fn terms_storage_table() -> String {
    sql_identifier("__terms_storage")
}

fn build_raw_dict_table(q: &QualifiedName) -> String {
    sql_identifier(&format!("__fts_build_raw_dict_{}", fts_schema_name(q)))
}

fn index_name(q: &QualifiedName, suffix: &str) -> String {
    sql_identifier(&format!("__fts_{}_{suffix}", fts_schema_name(q)))
}

/// `FieldLengthAggregateList`
fn field_length_aggregates(field_count: usize) -> String {
    let fields: Vec<String> = (0..field_count)
        .map(|field| format!("count(*) FILTER (WHERE fieldid = {field})::BIGINT"))
        .collect();
    format!("list_value({})", fields.join(", "))
}

/// `ZeroFieldLengthList`
fn zero_field_lengths(field_count: usize, ty: &str) -> String {
    let fields: Vec<String> = (0..field_count).map(|_| format!("0::{ty}")).collect();
    format!("list_value({})", fields.join(", "))
}

/// `StatsFieldAggregateList`
fn stats_field_aggregates(field_count: usize, aggregate: &str, fallback: &str, ty: &str) -> String {
    let fields: Vec<String> = (0..field_count)
        .map(|field| {
            let mut expression = format!("{aggregate}(list_extract(docs.field_lens, {}))", field + 1);
            if !fallback.is_empty() {
                expression = format!("coalesce({expression}, {fallback})");
            }
            format!("{expression}::{ty}")
        })
        .collect();
    format!("list_value({})", fields.join(", "))
}

// ------------------------------------------------------------------------------------------------ the index

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stopwords {
    None,
    English,
    Table,
}

/// `FTSIndexConfig`
struct Config {
    input_table: QualifiedName,
    input_id: String,
    input_values: Vec<String>,
    stemmer: String,
    stopwords: Stopwords,
    stopwords_table: QualifiedName,
    tokenizer: String,
    ignore: String,
    strip_accents: bool,
    lower: bool,
    incremental: bool,
    cluster_terms: bool,
    layered_search: bool,
    structured_queries: bool,
}

fn schema_setup(q: &QualifiedName) -> String {
    render(assets::SCHEMA_SETUP, vec![("fts_schema", fts_schema_arg(q))])
}

fn stopwords_script(config: &Config) -> String {
    match config.stopwords {
        Stopwords::None => String::new(),
        // the list of English stopwords of "The SMART system"
        Stopwords::English => render(
            assets::ENGLISH_STOPWORDS,
            vec![("fts_schema", fts_schema_arg(&config.input_table))],
        ),
        Stopwords::Table => render(
            assets::IMPORT_STOPWORDS,
            vec![
                ("fts_schema", fts_schema_arg(&config.input_table)),
                ("stopwords_table", table_arg(&config.stopwords_table)),
            ],
        ),
    }
}

fn tokenize_macro(q: &QualifiedName, tokenizer: &str, ignore: &str, strip_accents: bool, lower: bool) -> String {
    let mut expr = "s::VARCHAR".to_string();
    if strip_accents {
        expr = format!("strip_accents({expr})");
    }
    if lower {
        expr = format!("lower({expr})");
    }
    if tokenizer == "opensearch_standard" {
        expr = format!("fts_tokenize_opensearch_standard({expr})");
    } else {
        let delimiter = format!("({ignore})|\\s+");
        expr = format!("string_split_regex({expr}, {})", sql_string(&delimiter));
    }
    render(
        assets::TOKENIZE_MACRO,
        vec![("fts_schema", fts_schema_arg(q)), ("token_expression", Arg::sql(expr))],
    )
}

fn index_tables(config: &Config) -> String {
    let q = &config.input_table;
    let (terms, dict, raw_dict) = (build_terms_table(q), build_dict_table(q), build_raw_dict_table(q));
    let layered = config.layered_search;
    let term_expression = if config.stemmer == "none" {
        "t.w".to_string()
    } else {
        format!("stem(t.w, {})", sql_string(&config.stemmer))
    };
    let stopwords_filter = if config.stopwords == Stopwords::None {
        String::new()
    } else {
        format!("AND t.w NOT IN (SELECT sw FROM {}.stopwords)", fts_schema(q))
    };
    let mut field_values = Vec::new();
    let mut tokenize_fields = Vec::new();
    for (i, value) in config.input_values.iter().enumerate() {
        field_values.push(format!("({i}, {})", sql_string(value)));
        tokenize_fields.push(render(
            assets::TOKENIZE_FIELD,
            vec![
                ("fts_schema", fts_schema_arg(q)),
                ("input_value", Arg::identifier(value)),
                ("field_id", Arg::integer(i)),
                ("input_table", table_arg(q)),
            ],
        ));
    }
    let (build_raw_dict, raw_dict_table) = if layered {
        (
            render(
                assets::BUILD_RAW_DICT,
                vec![
                    ("build_raw_dict_table", Arg::sql(raw_dict.clone())),
                    ("build_terms_table", Arg::sql(terms.clone())),
                    ("build_dict_table", Arg::sql(dict.clone())),
                ],
            ),
            render(
                assets::RAW_DICT_TABLE,
                vec![
                    ("fts_schema", fts_schema_arg(q)),
                    ("build_raw_dict_table", Arg::sql(raw_dict.clone())),
                ],
            ),
        )
    } else {
        (String::new(), String::new())
    };
    let raw_dict_join = if layered {
        format!(
            "JOIN temp.{raw_dict} AS build_raw_dict ON build_raw_dict.raw_term = build_terms.raw_term AND \
             build_raw_dict.termid = build_dict.termid"
        )
    } else {
        String::new()
    };
    let terms_order_by = match (config.cluster_terms, layered) {
        (true, true) => "ORDER BY build_dict.termid, build_raw_dict.rawtermid, build_terms.fieldid, build_terms.docid",
        (true, false) => "ORDER BY build_dict.termid, build_terms.fieldid, build_terms.docid",
        (false, _) => "",
    };
    let fields = config.input_values.len();
    render(
        assets::INDEX_TABLES,
        vec![
            ("fts_schema", fts_schema_arg(q)),
            ("field_values", Arg::sql(field_values.join(", "))),
            ("build_terms_table", Arg::sql(terms)),
            ("build_dict_table", Arg::sql(dict)),
            ("build_raw_dict_table", Arg::sql(raw_dict)),
            ("union_fields_query", Arg::sql(tokenize_fields.join(" UNION ALL "))),
            ("term_expression", Arg::sql(term_expression)),
            (
                "raw_term_select",
                Arg::sql(if layered { "t.w AS raw_term," } else { "" }),
            ),
            ("stopwords_filter", Arg::sql(stopwords_filter)),
            ("raw_term_output", Arg::sql(if layered { "ss.raw_term," } else { "" })),
            ("field_length_aggregates", Arg::sql(field_length_aggregates(fields))),
            ("input_id", Arg::identifier(&config.input_id)),
            ("zero_field_lengths", Arg::sql(zero_field_lengths(fields, "BIGINT"))),
            ("input_table", table_arg(q)),
            ("build_raw_dict", Arg::sql(build_raw_dict)),
            (
                "rawtermid_select",
                Arg::sql(if layered { "build_raw_dict.rawtermid," } else { "" }),
            ),
            ("raw_dict_join", Arg::sql(raw_dict_join)),
            ("terms_order_by", Arg::sql(terms_order_by)),
            ("raw_dict_table", Arg::sql(raw_dict_table)),
            (
                "average_field_lengths",
                Arg::sql(stats_field_aggregates(fields, "avg", "", "DOUBLE")),
            ),
            (
                "total_field_lengths",
                Arg::sql(stats_field_aggregates(fields, "sum", "0", "HUGEINT")),
            ),
        ],
    )
}

fn layered_sidecars(q: &QualifiedName) -> String {
    render(
        assets::LAYERED_SIDECARS,
        vec![
            ("fts_schema", fts_schema_arg(q)),
            ("term_stats_term_index", Arg::sql(index_name(q, "term_stats_term_idx"))),
            ("term_grams_gram_index", Arg::sql(index_name(q, "term_grams_gram_idx"))),
            (
                "term_prefixes_prefix_index",
                Arg::sql(index_name(q, "term_prefixes_prefix_idx")),
            ),
        ],
    )
}

/// `FieldScoringValidationCTEs`, with the names the CTEs read their parameters by.
fn field_scoring_validation(q: &QualifiedName, names: [&str; 6]) -> String {
    let [params, field_weights, field_b, scoring_model, tie_breaker, default_b] = names;
    render(
        assets::FIELD_SCORING_VALIDATION_CTES,
        vec![
            ("fts_schema", fts_schema_arg(q)),
            ("params", Arg::identifier(params)),
            ("field_weights", Arg::identifier(field_weights)),
            ("field_b", Arg::identifier(field_b)),
            ("scoring_model", Arg::identifier(scoring_model)),
            ("tie_breaker", Arg::identifier(tie_breaker)),
            ("default_b", Arg::identifier(default_b)),
        ],
    )
}

const DEFAULT_VALIDATION_NAMES: [&str; 6] = [
    "params",
    "field_weights",
    "field_b",
    "scoring_model",
    "tie_breaker",
    "default_b",
];

fn field_scoring_config(q: &QualifiedName) -> String {
    render(
        assets::FIELD_SCORING_CONFIG_CTES,
        vec![
            ("fts_schema", fts_schema_arg(q)),
            (
                "field_scoring_validation_ctes",
                Arg::sql(field_scoring_validation(q, DEFAULT_VALIDATION_NAMES)),
            ),
        ],
    )
}

fn field_scoring_score(q: &QualifiedName) -> String {
    render(
        assets::FIELD_SCORING_SCORE_CTES,
        vec![("fts_schema", fts_schema_arg(q))],
    )
}

fn match_macro(q: &QualifiedName, stemmer: &str) -> String {
    render(
        assets::MATCH_BM25,
        vec![
            ("fts_schema", fts_schema_arg(q)),
            ("stemmer", Arg::string(stemmer)),
            ("field_scoring_config_ctes", Arg::sql(field_scoring_config(q))),
            ("field_scoring_score_ctes", Arg::sql(field_scoring_score(q))),
        ],
    )
}

fn layered_search_table_macro(q: &QualifiedName, stemmer: &str) -> String {
    render(
        assets::SEARCH_LAYERED_BM25,
        vec![
            ("fts_schema", fts_schema_arg(q)),
            ("stemmer", Arg::string(stemmer)),
            ("field_scoring_config_ctes", Arg::sql(field_scoring_config(q))),
            ("field_scoring_score_ctes", Arg::sql(field_scoring_score(q))),
        ],
    )
}

fn layered_match_macro(q: &QualifiedName) -> String {
    render(assets::MATCH_LAYERED_BM25, vec![("fts_schema", fts_schema_arg(q))])
}

/// `StructuredLayeredSearchMacroScript`: the macros of JSON queries.
fn structured_layered_search_macros(q: &QualifiedName) -> String {
    let table = render(
        assets::SEARCH_LAYERED_BM25_QUERY,
        vec![
            ("fts_schema", fts_schema_arg(q)),
            (
                "field_scoring_validation_ctes",
                Arg::sql(field_scoring_validation(
                    q,
                    [
                        "query_params",
                        "scoring_weights",
                        "scoring_field_b",
                        "scoring_model",
                        "scoring_tie_breaker",
                        "bm25_b",
                    ],
                )),
            ),
        ],
    );
    let matching = render(
        assets::MATCH_LAYERED_BM25_QUERY,
        vec![("fts_schema", fts_schema_arg(q))],
    );
    table + &matching
}

fn layered_search_macros(q: &QualifiedName, stemmer: &str, structured: bool) -> String {
    let mut result = layered_search_table_macro(q, stemmer) + &layered_match_macro(q);
    if structured {
        result += &structured_layered_search_macros(q);
    }
    result
}

/// `FTSIndexBuilder::Create`
fn create_index(config: &Config, drop_existing_triggers: bool) -> String {
    let q = &config.input_table;
    let mut result = String::new();
    if drop_existing_triggers {
        result += &drop_triggers(q);
    }
    result += &schema_setup(q);
    result += &stopwords_script(config);
    result += &tokenize_macro(q, &config.tokenizer, &config.ignore, config.strip_accents, config.lower);
    result += &index_tables(config);
    result += &match_macro(q, &config.stemmer);
    if config.layered_search {
        result += &layered_sidecars(q);
        result += &layered_search_macros(q, &config.stemmer, config.structured_queries);
    }
    if config.incremental {
        result += &maintenance(config);
    }
    result
}

// ------------------------------------------------------------------------------------------------ maintenance

/// `StatsDeltaFieldList`
fn stats_delta_fields(field_count: usize, operation: &str, average: bool) -> String {
    let fields: Vec<String> = (0..field_count)
        .map(|field| {
            let value = format!(
                "list_extract(fts_stats.total_field_lens, {}) {operation} delta.field_len_{field}",
                field + 1
            );
            if average {
                format!("({value})::DOUBLE / (fts_stats.num_docs {operation} delta.num_docs)")
            } else {
                format!("({value})::HUGEINT")
            }
        })
        .collect();
    format!("list_value({})", fields.join(", "))
}

/// `StatsDeltaUpdateStatement`
fn stats_delta_update(q: &QualifiedName, input_id: &str, field_count: usize, insert: bool) -> String {
    let operation = if insert { "+" } else { "-" };
    let transition_table = if insert { "fts_new_rows" } else { "fts_old_rows" };
    let delta_fields: Vec<String> = (0..field_count)
        .map(|field| {
            format!(
                "coalesce(sum(list_extract(docs.field_lens, {})), 0)::HUGEINT AS field_len_{field}",
                field + 1
            )
        })
        .collect();
    render(
        assets::STATS_DELTA_UPDATE,
        vec![
            ("fts_schema", fts_schema_arg(q)),
            ("operation", Arg::sql(operation)),
            (
                "average_field_lengths",
                Arg::sql(stats_delta_fields(field_count, operation, true)),
            ),
            (
                "total_field_lengths",
                Arg::sql(stats_delta_fields(field_count, operation, false)),
            ),
            (
                "delta_field_lengths",
                Arg::sql(delta_fields.join(",\n                       ")),
            ),
            ("transition_table", Arg::identifier(transition_table)),
            ("input_id", Arg::identifier(input_id)),
        ],
    )
}

/// `FTSIndexMaintenance::DropTriggers`
fn drop_triggers(q: &QualifiedName) -> String {
    let table = table_arg(q).0;
    all_trigger_names(q)
        .iter()
        .map(|name| format!("DROP TRIGGER IF EXISTS {} ON {table};", sql_identifier(name)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn layered_affected_term_ids(q: &QualifiedName, token_ctes: &str) -> String {
    token_ctes.to_string()
        + &render(
            assets::LAYERED_AFFECTED_TERM_IDS,
            vec![("fts_schema", fts_schema_arg(q))],
        )
}

fn layered_insert_new_terms(q: &QualifiedName, token_ctes: &str) -> String {
    let names = layered_insert_trigger_names(q);
    render(
        assets::LAYERED_INSERT_NEW_TERMS,
        vec![
            ("trigger_15_term_stats", Arg::identifier(&names[0])),
            ("trigger_16_term_stats_by_len", Arg::identifier(&names[1])),
            ("trigger_17_term_grams", Arg::identifier(&names[2])),
            ("trigger_18_raw_dict", Arg::identifier(&names[3])),
            ("trigger_19_term_prefixes", Arg::identifier(&names[4])),
            ("input_table", table_arg(q)),
            ("fts_schema", fts_schema_arg(q)),
            ("token_ctes", Arg::sql(token_ctes)),
        ],
    )
}

fn layered_insert_df(q: &QualifiedName, token_ctes: &str, input_id: &str) -> String {
    let names = layered_insert_trigger_names(q);
    render(
        assets::LAYERED_INSERT_DF,
        vec![
            ("trigger_35_term_stats_df", Arg::identifier(&names[5])),
            ("trigger_36_term_stats_by_len_df", Arg::identifier(&names[6])),
            ("trigger_37_raw_dict_df", Arg::identifier(&names[7])),
            ("input_table", table_arg(q)),
            ("fts_schema", fts_schema_arg(q)),
            ("input_id", Arg::identifier(input_id)),
            ("affected_termids", Arg::sql(layered_affected_term_ids(q, token_ctes))),
        ],
    )
}

fn layered_delete_before_terms(q: &QualifiedName, input_id: &str) -> String {
    let names = layered_delete_trigger_names(q);
    render(
        assets::LAYERED_DELETE_BEFORE_TERMS,
        vec![
            ("trigger_05_raw_dict_df", Arg::identifier(&names[0])),
            ("input_table", table_arg(q)),
            ("fts_schema", fts_schema_arg(q)),
            ("input_id", Arg::identifier(input_id)),
        ],
    )
}

fn layered_delete_after_df(q: &QualifiedName, token_ctes: &str) -> String {
    let names = layered_delete_trigger_names(q);
    render(
        assets::LAYERED_DELETE_AFTER_DF,
        vec![
            ("trigger_21_term_prefixes_prune", Arg::identifier(&names[1])),
            ("trigger_22_raw_dict_prune", Arg::identifier(&names[2])),
            ("trigger_23_term_stats_df", Arg::identifier(&names[3])),
            ("trigger_24_term_stats_by_len_df", Arg::identifier(&names[4])),
            ("trigger_25_term_grams_prune", Arg::identifier(&names[5])),
            ("trigger_26_term_stats_by_len_prune", Arg::identifier(&names[6])),
            ("trigger_27_term_stats_prune", Arg::identifier(&names[7])),
            ("input_table", table_arg(q)),
            ("fts_schema", fts_schema_arg(q)),
            ("affected_termids", Arg::sql(layered_affected_term_ids(q, token_ctes))),
        ],
    )
}

/// `BuildInsertedFieldQueries`: the queries that tokenize the fields of the inserted rows, and the select list of
/// those fields.
fn inserted_field_queries(q: &QualifiedName, input_values: &[String]) -> (Vec<String>, String) {
    let mut selects = Vec::new();
    let mut queries = Vec::new();
    for value in input_values {
        let identifier = sql_identifier(value);
        selects.push(format!("fts_new_rows.{identifier} AS {identifier}"));
        queries.push(render(
            assets::TOKENIZE_INSERTED_FIELD,
            vec![
                ("fts_schema", fts_schema_arg(q)),
                ("input_value", Arg::identifier(value)),
                ("input_value_string", Arg::string(value)),
            ],
        ));
    }
    (queries, selects.join(",\n                   "))
}

/// The CTEs of the new documents (`INSERT_DOCS_CTE` and `INSERT_TOKEN_DOCS_CTE`).
fn new_docs_ctes(q: &QualifiedName, input_id: &str, select_list: &str) -> (String, String) {
    let cte = |asset| {
        render(
            asset,
            vec![
                ("fts_schema", fts_schema_arg(q)),
                ("input_id", Arg::identifier(input_id)),
                ("input_value_select_list", Arg::sql(select_list)),
            ],
        )
    };
    (cte(assets::INSERT_DOCS_CTE), cte(assets::INSERT_TOKEN_DOCS_CTE))
}

/// `InsertTriggerScript`
fn insert_triggers(config: &Config, layered: bool) -> String {
    let q = &config.input_table;
    let (queries, select_list) = inserted_field_queries(q, &config.input_values);
    let union_fields = queries.join(" UNION ALL ");
    let (docs_cte, token_docs_cte) = new_docs_ctes(q, &config.input_id, &select_list);
    let token_ctes = render(
        assets::LAYERED_INSERT_TOKEN_CTES,
        vec![
            ("new_docs_cte", Arg::sql(token_docs_cte)),
            ("union_fields_query", Arg::sql(union_fields.clone())),
            ("stemmer", Arg::string(&config.stemmer)),
            ("fts_schema", fts_schema_arg(q)),
        ],
    );
    let names = insert_trigger_names(q);
    let fields = config.input_values.len();
    let raw_dict_join = if layered {
        format!(
            "JOIN {}.raw_dict AS rd ON rd.raw_term = ss.raw_term AND rd.termid = d.termid",
            fts_schema(q)
        )
    } else {
        String::new()
    };
    render(
        assets::INSERT_TRIGGERS,
        vec![
            ("trigger_00_docs", Arg::identifier(&names[0])),
            ("trigger_10_dict_insert", Arg::identifier(&names[1])),
            ("trigger_20_terms", Arg::identifier(&names[2])),
            ("trigger_30_dict_df", Arg::identifier(&names[3])),
            ("trigger_40_stats", Arg::identifier(&names[4])),
            ("input_table", table_arg(q)),
            ("fts_schema", fts_schema_arg(q)),
            ("docs_new_docs_cte", Arg::sql(docs_cte)),
            ("union_fields_query", Arg::sql(union_fields)),
            ("stemmer", Arg::string(&config.stemmer)),
            ("field_length_aggregates", Arg::sql(field_length_aggregates(fields))),
            ("zero_field_lengths", Arg::sql(zero_field_lengths(fields, "BIGINT"))),
            ("token_ctes", Arg::sql(token_ctes.clone())),
            (
                "layered_insert_new_terms_triggers",
                Arg::sql(if layered {
                    layered_insert_new_terms(q, &token_ctes)
                } else {
                    String::new()
                }),
            ),
            (
                "terms_insert_columns",
                Arg::sql(if layered {
                    "docid, fieldid, termid, rawtermid"
                } else {
                    "docid, fieldid, termid"
                }),
            ),
            (
                "rawtermid_select",
                Arg::sql(if layered { ", rd.rawtermid" } else { "" }),
            ),
            ("raw_dict_join", Arg::sql(raw_dict_join)),
            (
                "insert_terms_order_by",
                Arg::sql(if layered {
                    "ORDER BY d.termid, rd.rawtermid, ss.fieldid, ss.docid"
                } else {
                    ""
                }),
            ),
            ("input_id", Arg::identifier(&config.input_id)),
            (
                "layered_insert_df_triggers",
                Arg::sql(if layered {
                    layered_insert_df(q, &token_ctes, &config.input_id)
                } else {
                    String::new()
                }),
            ),
            (
                "stats_delta_update",
                Arg::sql(stats_delta_update(q, &config.input_id, fields, true)),
            ),
        ],
    )
}

/// `ClusteredInsertTriggerScript`
fn clustered_insert_triggers(config: &Config) -> String {
    let q = &config.input_table;
    let (queries, select_list) = inserted_field_queries(q, &config.input_values);
    let union_fields = queries.join(" UNION ALL ");
    let (docs_cte, token_docs_cte) = new_docs_ctes(q, &config.input_id, &select_list);
    let token_ctes = render(
        assets::CLUSTERED_INSERT_TOKEN_CTES,
        vec![
            ("new_docs_cte", Arg::sql(token_docs_cte)),
            ("union_fields_query", Arg::sql(union_fields.clone())),
            ("stemmer", Arg::string(&config.stemmer)),
            ("fts_schema", fts_schema_arg(q)),
        ],
    );
    let names = clustered_insert_trigger_names(q);
    let fields = config.input_values.len();
    render(
        assets::CLUSTERED_INSERT_TRIGGERS,
        vec![
            ("trigger_00_docs", Arg::identifier(&names[0])),
            ("trigger_10_dict_insert", Arg::identifier(&names[1])),
            ("trigger_20_terms_store", Arg::identifier(&names[2])),
            ("trigger_30_dict_df", Arg::identifier(&names[3])),
            ("trigger_40_stats", Arg::identifier(&names[4])),
            ("input_table", table_arg(q)),
            ("fts_schema", fts_schema_arg(q)),
            ("docs_new_docs_cte", Arg::sql(docs_cte)),
            ("union_fields_query", Arg::sql(union_fields)),
            ("stemmer", Arg::string(&config.stemmer)),
            ("field_length_aggregates", Arg::sql(field_length_aggregates(fields))),
            ("zero_field_lengths", Arg::sql(zero_field_lengths(fields, "BIGINT"))),
            ("token_ctes", Arg::sql(token_ctes)),
            ("terms_storage_table", Arg::sql(terms_storage_table())),
            ("input_id", Arg::identifier(&config.input_id)),
            (
                "stats_delta_update",
                Arg::sql(stats_delta_update(q, &config.input_id, fields, true)),
            ),
        ],
    )
}

/// `DeleteTriggerScript`
fn delete_triggers(config: &Config, layered: bool) -> String {
    let q = &config.input_table;
    let queries: Vec<String> = config
        .input_values
        .iter()
        .map(|value| {
            render(
                assets::TOKENIZE_DELETED_FIELD,
                vec![
                    ("fts_schema", fts_schema_arg(q)),
                    ("input_value", Arg::identifier(value)),
                ],
            )
        })
        .collect();
    let token_ctes = render(
        assets::DELETE_TOKEN_CTES,
        vec![
            ("union_fields_query", Arg::sql(queries.join(" UNION ALL "))),
            ("stemmer", Arg::string(&config.stemmer)),
            ("fts_schema", fts_schema_arg(q)),
        ],
    );
    let names = delete_trigger_names(q);
    let fields = config.input_values.len();
    render(
        assets::DELETE_TRIGGERS,
        vec![
            ("trigger_00_dict_df", Arg::identifier(&names[0])),
            ("trigger_10_terms", Arg::identifier(&names[1])),
            ("trigger_15_stats", Arg::identifier(&names[2])),
            ("trigger_20_docs", Arg::identifier(&names[3])),
            ("trigger_30_dict_prune", Arg::identifier(&names[4])),
            ("input_table", table_arg(q)),
            ("fts_schema", fts_schema_arg(q)),
            ("input_id", Arg::identifier(&config.input_id)),
            (
                "layered_delete_before_terms_triggers",
                Arg::sql(if layered {
                    layered_delete_before_terms(q, &config.input_id)
                } else {
                    String::new()
                }),
            ),
            (
                "stats_delta_update",
                Arg::sql(stats_delta_update(q, &config.input_id, fields, false)),
            ),
            (
                "layered_delete_after_df_triggers",
                Arg::sql(if layered {
                    layered_delete_after_df(q, &token_ctes)
                } else {
                    String::new()
                }),
            ),
        ],
    )
}

/// `ClusteredDeleteTriggerScript`
fn clustered_delete_triggers(config: &Config) -> String {
    let q = &config.input_table;
    let names = clustered_delete_trigger_names(q);
    render(
        assets::CLUSTERED_DELETE_TRIGGERS,
        vec![
            ("trigger_00_dict_df", Arg::identifier(&names[0])),
            ("trigger_10_terms_store", Arg::identifier(&names[1])),
            ("trigger_15_stats", Arg::identifier(&names[2])),
            ("trigger_20_docs", Arg::identifier(&names[3])),
            ("trigger_30_dict_prune", Arg::identifier(&names[4])),
            ("terms_storage_table", Arg::sql(terms_storage_table())),
            ("input_table", table_arg(q)),
            ("fts_schema", fts_schema_arg(q)),
            (
                "stats_delta_update",
                Arg::sql(stats_delta_update(
                    q,
                    &config.input_id,
                    config.input_values.len(),
                    false,
                )),
            ),
            ("input_id", Arg::identifier(&config.input_id)),
        ],
    )
}

/// `FTSIndexMaintenance::Create`: the triggers of an incremental index.
fn maintenance(config: &Config) -> String {
    let q = &config.input_table;
    let mut result = render(
        assets::INCREMENTAL_INDEX_SETUP,
        vec![
            (
                "index_name",
                Arg::identifier(&format!("__fts_{}_docs_name_idx", fts_schema_name(q))),
            ),
            ("fts_schema", fts_schema_arg(q)),
        ],
    );
    if config.layered_search {
        result += &insert_triggers(config, true);
        result += &delete_triggers(config, true);
    } else if config.cluster_terms {
        result += &render(
            assets::CLUSTERED_INCREMENTAL_INDEX_SETUP,
            vec![
                ("fts_schema", fts_schema_arg(q)),
                ("terms_storage_table", Arg::sql(terms_storage_table())),
            ],
        );
        result += &clustered_insert_triggers(config);
        result += &clustered_delete_triggers(config);
    } else {
        result += &insert_triggers(config, false);
        result += &delete_triggers(config, false);
    }
    result
}

// ------------------------------------------------------------------------------------------------ the PRAGMAs

fn text(value: &Value) -> String {
    match value.data() {
        ValueData::Bytes(text) => String::from_utf8_lossy(text).into_owned(),
        _ => value.try_to_string().unwrap_or_default(),
    }
}

fn index_missing(q: &QualifiedName) -> Error {
    Error::new(
        ErrorKind::Catalog,
        format!(
            "a FTS index does not exist on table '{}.{}'. Create one with 'PRAGMA create_fts_index()'.",
            q.schema, q.name
        ),
    )
}

fn table_exists(context: &dyn PragmaContext, q: &QualifiedName) -> Result<bool> {
    Ok(context.table(&q.catalog, &q.schema, &q.name, false)?.is_some())
}

/// `PRAGMA drop_fts_index(input_table)`
pub(crate) struct DropIndex;

impl PragmaUdf for DropIndex {
    fn query(&self, context: &dyn PragmaContext, parameters: &[Value], _: &[(String, Value)]) -> Result<String> {
        let q = qualified_name(context, &text(&parameters[0]))?;
        if !context.schema_exists(&q.catalog, &fts_schema_name(&q)) {
            return Err(index_missing(&q));
        }
        let mut result = String::new();
        if table_exists(context, &q)? && context.supports_triggers(&q.catalog) {
            result += &drop_triggers(&q);
            result += "\n";
        }
        result += &format!("DROP SCHEMA {} CASCADE;", fts_schema(&q));
        Ok(result)
    }
}

/// `PRAGMA create_fts_index(input_table, input_id, input_values..., options)`
pub(crate) struct CreateIndex;

impl PragmaUdf for CreateIndex {
    fn query(&self, context: &dyn PragmaContext, parameters: &[Value], named: &[(String, Value)]) -> Result<String> {
        let q = qualified_name(context, &text(&parameters[0]))?;
        context.table(&q.catalog, &q.schema, &q.name, true)?;
        let option = |name: &str| named.iter().find(|(n, _)| n == name).map(|(_, value)| value);
        let string = |name: &str, default: &str| option(name).map_or_else(|| default.to_string(), text);
        let boolean = |name: &str, default: bool| {
            option(name).map_or(default, |value| matches!(value.data(), ValueData::Bool(true)))
        };
        let stemmer = string("stemmer", "porter");
        let tokenizer = string("tokenizer", "regex");
        let stopwords = string("stopwords", "english");
        let ignore = string("ignore", "[0-9!@#$%^&*()_+={}\\[\\]:;<>,.?~\\\\/\\|''\"`-]+");
        if tokenizer != "regex" && tokenizer != "opensearch_standard" {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Unrecognized tokenizer '{tokenizer}'. Supported tokenizers are: ['regex', 'opensearch_standard']"
                ),
            ));
        }
        let strip_accents = boolean("strip_accents", tokenizer != "opensearch_standard");
        let lower = boolean("lower", true);
        let overwrite = boolean("overwrite", false);
        let incremental = boolean("incremental", false);
        let layered_search = boolean("layered_search", false);
        let cluster_terms = boolean("cluster_terms", false) || layered_search;
        let structured_queries = context.extension_loaded("json");
        if tokenizer == "opensearch_standard" && strip_accents && option("strip_accents").is_some() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "strip_accents=true is not supported with tokenizer 'opensearch_standard'. OpenSearch's standard \
                 analyzer lowercases tokens but does not strip accents; use strip_accents=false.",
            ));
        }
        let mut stopwords_table = QualifiedName::default();
        if stopwords != "english" && stopwords != "none" {
            stopwords_table = qualified_name(context, &stopwords)?;
            context.table(
                &stopwords_table.catalog,
                &stopwords_table.schema,
                &stopwords_table.name,
                true,
            )?;
        }
        if context.schema_exists(&q.catalog, &fts_schema_name(&q)) && !overwrite {
            return Err(Error::new(
                ErrorKind::Catalog,
                format!(
                    "a FTS index already exists on table '{}.{}'. Supply 'overwrite=1' to overwrite, or drop the \
                     existing index with 'PRAGMA drop_fts_index()' before creating a new one.",
                    q.schema, q.name
                ),
            ));
        }
        let doc_id = text(&parameters[1]);
        let columns = context
            .table(&q.catalog, &q.schema, &q.name, true)?
            .expect("a table that must exist");
        let column = |name: &str| columns.iter().find(|column| column.name.eq_ignore_ascii_case(name));
        let no_column = |name: &str| {
            Error::new(
                ErrorKind::Catalog,
                format!("Table '{}.{}' does not have a column named '{name}'!", q.schema, q.name),
            )
        };
        let Some(id_column) = column(&doc_id) else {
            return Err(no_column(&doc_id));
        };
        let mut values = Vec::new();
        for parameter in &parameters[2..] {
            let name = text(parameter);
            if name == "*" {
                values = columns
                    .iter()
                    .filter(|column| column.ty == pintaildb_common::types::LogicalType::VARCHAR)
                    .map(|column| column.name.clone())
                    .collect();
                break;
            }
            if column(&name).is_none() {
                return Err(no_column(&name));
            }
            values.push(name);
        }
        if values.is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "at least one column must be supplied for indexing!",
            ));
        }
        if incremental && !context.supports_triggers(&q.catalog) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "incremental FTS indexes require trigger support. Persistent databases must use storage version \
                 v2.0.0 or higher; reattach/create the database with STORAGE_VERSION 'v2.0.0', or omit \
                 incremental=true to create a rebuild-only FTS index.",
            ));
        }
        if incremental && !id_column.not_null {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "incremental FTS indexes require the document id column to be NOT NULL",
            ));
        }
        let drop_existing_triggers = table_exists(context, &q)? && context.supports_triggers(&q.catalog);
        let config = Config {
            input_table: q,
            input_id: doc_id,
            input_values: values,
            stemmer,
            stopwords: match stopwords.as_str() {
                "none" => Stopwords::None,
                "english" => Stopwords::English,
                _ => Stopwords::Table,
            },
            stopwords_table,
            tokenizer,
            ignore,
            strip_accents,
            lower,
            incremental,
            cluster_terms,
            layered_search,
            structured_queries,
        };
        Ok(create_index(&config, drop_existing_triggers))
    }
}

/// `PRAGMA create_fts_boolean_query_macros(input_table)`: the JSON query macros of a layered index made without them.
pub(crate) struct CreateBooleanQueryMacros;

impl PragmaUdf for CreateBooleanQueryMacros {
    fn query(&self, context: &dyn PragmaContext, parameters: &[Value], _: &[(String, Value)]) -> Result<String> {
        if !context.extension_loaded("json") {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "create_fts_boolean_query_macros requires the json extension to be loaded first",
            ));
        }
        let q = qualified_name(context, &text(&parameters[0]))?;
        let schema = fts_schema_name(&q);
        if !context.schema_exists(&q.catalog, &schema) {
            return Err(index_missing(&q));
        }
        if context.table(&q.catalog, &schema, "term_stats", false)?.is_none() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "create_fts_boolean_query_macros requires an FTS index created with layered_search=true",
            ));
        }
        Ok(structured_layered_search_macros(&q))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components() {
        assert_eq!(parse_components("a.b").unwrap(), ["a", "b"]);
        assert_eq!(parse_components("\"my docs\"").unwrap(), ["my docs"]);
        assert_eq!(
            parse_components("\"stop words\".\"terms\"\"list\"").unwrap(),
            ["stop words", "terms\"list"]
        );
        assert!(parse_components("\"x").is_err());
    }

    #[test]
    fn templates() {
        assert_eq!(
            render(
                ("t", "A {{x}} B {{y}}"),
                vec![("x", Arg::sql("1")), ("y", Arg::identifier("my t"))]
            ),
            "A 1 B \"my t\""
        );
    }
}
