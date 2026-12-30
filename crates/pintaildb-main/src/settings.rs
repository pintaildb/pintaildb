// Ported from cpp-baseline/src/main/config.cpp (option lookup, ResolveOrder, ResolveNullOrder),
// cpp-baseline/src/main/settings/custom_settings.cpp (DefaultNullOrderSetting, DefaultOrderSetting),
// cpp-baseline/src/execution/operator/helper/physical_{set,reset}.cpp and
// cpp-baseline/src/catalog/catalog.cpp (UnrecognizedConfigurationError) @ rust-port-baseline
//
//! Configuration options (`SET`, `RESET`, `PRAGMA x = y`). The settings themselves are generated
//! from the C++ baseline's `settings.json` ([`super::settings_table`]); values live per database (global)
//! and per connection (session), and a session value wins.
//!
//! Most settings tune performance, storage, extensions or logging, which pintail either does
//! not have yet or does not need, so their values are stored and that is faithful. The few
//! that change what a query returns are either honored (the default sort order, the
//! expression depth limit) or listed in [`UNHONORED`]: setting one of those to anything but
//! its default fails as not yet ported, so a test never sees a silently different result.

use super::settings_table::SETTINGS;
use pintaildb_common::string_util::{candidates_error_message, candidates_message, similarity_rating, top_n_strings};
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::file_system::{FileAccess, sanitize_allowed_path};
use pintaildb_core::execution::temporary::GpuMode;
pub(crate) use pintaildb_core::function::cast::cast_value;
pub use pintaildb_core::planner::binder::SettingRow;
pub use pintaildb_parser::ast::SetScope;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Where a setting may be set (`SettingScopeTarget`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingScope {
    GlobalOnly,
    LocalOnly,
    GlobalDefault,
    LocalDefault,
}

/// A configuration option (`ConfigurationOption`), generated from `settings.json`.
#[derive(Debug)]
pub struct SettingDefinition {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// The SQL type a value is cast to (`InputType`).
    pub input_type: &'static str,
    pub scope: SettingScope,
    /// The default as text, for the generic settings that have one.
    pub default_value: Option<&'static str>,
    /// The enum a value must name (`EnumUtil::FromString`), if the setting is checked that way.
    pub enum_name: Option<&'static str>,
    pub enum_values: &'static [&'static str],
    pub description: &'static str,
    pub is_debug: bool,
    pub is_deprecated: bool,
}

/// Settings that change query results or how SQL is read, whose effect pintail does not
/// implement yet.
const UNHONORED: &[&str] = &[
    "access_mode",
    "active_grammar_extensions",
    // `allow_parser_override_extension` is honored: it picks between parser extensions that override
    // the parser (`Parser::ParseQuery`), and pintail has none, so every value parses alike
    // `dialect_compatibility_mode` is honored: SPARK changes how GROUP BY ALL and ORDER BY ALL bind when the
    // parser reads ALL as a column, and the pintail parser always reads it as the keyword
    "legacy_disable_null_type",
    "schema",
    "search_path",
];

/// `config.AddExtensionOption` of the Parquet extension, which is compiled in, and settings of PintailDB's
/// own. The descriptions are PintailDB's own.
static EXTENSION_SETTINGS: [SettingDefinition; 14] = [
    extension_setting(
        "binary_as_string",
        "BOOLEAN",
        Some("false"),
        "Read Parquet `BINARY` columns that carry no string annotation as `VARCHAR` rather than `BLOB`.",
    ),
    extension_setting(
        "disable_parquet_prefetching",
        "BOOLEAN",
        Some("false"),
        "Turn off reading ahead the byte ranges a Parquet scan is about to need.",
    ),
    extension_setting(
        "parquet_aggregate_in_scan",
        "BOOLEAN",
        Some("true"),
        "Have a Parquet scan work out the GROUP BY above it by group for the row groups whose group columns are dictionary-encoded, rather than give out their rows.",
    ),
    extension_setting(
        "parquet_native_decoder",
        "BOOLEAN",
        Some("true"),
        "Read Parquet files with PintailDB's own page decoder where it supports every column read; `false` reads every file with the Arrow reader.",
    ),
    extension_setting(
        "prefetch_all_parquet_files",
        "BOOLEAN",
        Some("false"),
        "Accepted for compatibility; has no effect.",
    ),
    extension_setting(
        "parquet_prefetch_column_gap",
        "UBIGINT",
        None,
        "When reading ahead, byte ranges of a Parquet file closer than this many bytes are fetched in one request. `NULL` lets PintailDB choose.",
    ),
    extension_setting(
        "parquet_metadata_cache",
        "BOOLEAN",
        Some("false"),
        "Keep the metadata of Parquet files in memory, so reading the same files again skips parsing their footers.",
    ),
    extension_setting(
        "parquet_can_have_nan",
        "BOOLEAN",
        Some("false"),
        "Treat `FLOAT` and `DOUBLE` columns of Parquet files that do not record a NaN count as possibly holding NaN, so their min/max statistics are not used to skip row groups. The default of the `can_have_nan` option of Parquet scans.",
    ),
    extension_setting(
        "parquet_use_page_index",
        "BOOLEAN",
        Some("true"),
        "Use the page index of Parquet files, when they have one, to skip pages that cannot hold rows matching a query's filters.",
    ),
    extension_setting(
        "enable_geoparquet_conversion",
        "BOOLEAN",
        Some("true"),
        "Read and write geometry columns of Parquet files with GeoParquet metadata as `GEOMETRY`.",
    ),
    SettingDefinition {
        name: "trusted_extension_keys",
        aliases: &[],
        input_type: "VARCHAR[]",
        scope: SettingScope::GlobalOnly,
        default_value: None,
        enum_name: None,
        enum_values: &[],
        description: "The public keys, each 64 hexadecimal digits, whose signed extension files LOAD accepts without allow_unsigned_extensions.",
        is_debug: false,
        is_deprecated: false,
    },
    SettingDefinition {
        name: "remote_block_cache_directory",
        aliases: &[],
        input_type: "VARCHAR",
        scope: SettingScope::GlobalOnly,
        default_value: Some(""),
        enum_name: None,
        enum_values: &[],
        description: "A local folder where the blocks of remote database files (ATTACH of s3:// or http(s)://) are cached, so they are read from local disk when needed again, also by later processes. Empty (the default) turns the cache off.",
        is_debug: false,
        is_deprecated: false,
    },
    SettingDefinition {
        name: "remote_block_cache_max_size",
        aliases: &[],
        input_type: "VARCHAR",
        scope: SettingScope::GlobalOnly,
        default_value: Some("10GB"),
        enum_name: None,
        enum_values: &[],
        description: "How large the cache of remote database blocks in remote_block_cache_directory may grow, given as a size such as '10GB'; past it, the blocks of the files used least recently are deleted.",
        is_debug: false,
        is_deprecated: false,
    },
    SettingDefinition {
        name: "gpu",
        aliases: &[],
        input_type: "VARCHAR",
        scope: SettingScope::LocalDefault,
        default_value: Some(if GpuMode::AUTO_BY_DEFAULT { "auto" } else { "off" }),
        enum_name: Some("GpuMode"),
        enum_values: &["off", "auto", "force"],
        description: "Whether large aggregates over a table run on a GPU that shares the CPU's memory: 'off' never, 'auto' where that is expected to be faster (Apple silicon only), 'force' wherever it can, for tests. The default is 'auto' on Macs with Apple silicon, and 'off' elsewhere. The environment variable PINTAILDB_GPU, of the same values, applies where this is not set.",
        is_debug: false,
        is_deprecated: false,
    },
];

const fn extension_setting(
    name: &'static str,
    input_type: &'static str,
    default_value: Option<&'static str>,
    description: &'static str,
) -> SettingDefinition {
    SettingDefinition {
        name,
        aliases: &[],
        input_type,
        scope: SettingScope::GlobalDefault,
        default_value,
        enum_name: None,
        enum_values: &[],
        description,
        is_debug: false,
        is_deprecated: false,
    }
}

/// `DBConfig::GetOptionByName`: a setting by its name or an alias, case-insensitively.
pub fn find_setting(name: &str) -> Option<(usize, &'static SettingDefinition)> {
    // every statement asks for dozens of them
    static BY_NAME: LazyLock<HashMap<String, usize>> = LazyLock::new(|| {
        let mut by_name = HashMap::new();
        for (index, setting) in all_settings().enumerate() {
            for name in std::iter::once(&setting.name).chain(setting.aliases) {
                by_name.entry(name.to_ascii_lowercase()).or_insert(index);
            }
        }
        by_name
    });
    let index = match BY_NAME.get(name) {
        Some(index) => *index,
        None => *BY_NAME.get(&name.to_ascii_lowercase())?,
    };
    let setting = match index.checked_sub(SETTINGS.len()) {
        Some(extension) => &EXTENSION_SETTINGS[extension],
        None => &SETTINGS[index],
    };
    Some((index, setting))
}

/// `DBConfig::GetOptionByIndex`: every setting, those of the compiled-in extensions last.
pub fn all_settings() -> impl Iterator<Item = &'static SettingDefinition> {
    SETTINGS.iter().chain(&EXTENSION_SETTINGS)
}

/// `Catalog::UnrecognizedConfigurationError`.
fn unrecognized(name: &str) -> Error {
    let mut names: Vec<String> = SETTINGS
        .iter()
        .chain(&EXTENSION_SETTINGS)
        .map(|s| s.name.to_string())
        .collect();
    names.extend(SETTINGS.iter().flat_map(|s| s.aliases.iter().map(|a| a.to_string())));
    Error::new(
        ErrorKind::Catalog,
        format!(
            "unrecognized configuration parameter {name}\n{}",
            candidates_error_message(&names, name, "Did you mean")
        ),
    )
}

/// `DBConfig::ParseLogicalType` for the input types of the settings pintail can store.
fn input_type(setting: &SettingDefinition) -> Result<LogicalType> {
    Ok(match setting.input_type {
        "VARCHAR" => LogicalType::VARCHAR,
        "BOOLEAN" => LogicalType::BOOLEAN,
        "UBIGINT" => LogicalType::UBIGINT,
        "BIGINT" => LogicalType::BIGINT,
        "DOUBLE" => LogicalType::DOUBLE,
        "VARCHAR[]" => LogicalType::list(LogicalType::VARCHAR),
        "MAP(VARCHAR, VARCHAR)" => LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
        other => return Err(pintaildb_core::unported(format!("settings of type {other}"))),
    })
}

/// `EXTENSION_SETTINGS` of `extension_entries.hpp`: the settings of the extensions.
const EXTENSION_SETTING_NAMES: &[&str] = &[
    "__iceberg_unsafe_struct_null_default_interp",
    "allow_asterisks_in_http_paths",
    "auto_fallback_to_full_download",
    "aws_default_credentials",
    "aws_network_calls_via_pintaildb",
    "azure_account_name",
    "azure_context_caching",
    "azure_credential_chain",
    "azure_endpoint",
    "azure_http_logging",
    "azure_http_logging_redact_headers",
    "azure_http_logging_redact_query_params",
    "azure_http_proxy",
    "azure_http_stats",
    "azure_proxy_password",
    "azure_proxy_user_name",
    "azure_read_buffer_size",
    "azure_read_transfer_chunk_size",
    "azure_read_transfer_concurrency",
    "azure_storage_connection_string",
    "azure_transport_option_type",
    "azure_write_block_size",
    "azure_write_staged_blocks_per_commit",
    "binary_as_string",
    "ca_cert_file",
    "calendar",
    "disable_parquet_prefetching",
    "ducklake_default_data_inlining_row_limit",
    "ducklake_default_version",
    "ducklake_max_retry_count",
    "ducklake_retry_backoff",
    "ducklake_retry_wait_ms",
    "ducklake_target_file_size",
    "ducklake_write_deletion_vectors",
    "enable_curl_server_cert_verification",
    "enable_geoparquet_conversion",
    "enable_global_s3_configuration",
    "enable_legacy_parser",
    "enable_server_cert_verification",
    "extra_http_headers",
    "force_download",
    "force_download_threshold",
    "gcs_user_project",
    "geometry_always_xy",
    "glue_create_bucketed_tables",
    "glue_get_partitions_segments",
    "glue_metadata_cache_scope",
    "glue_network_calls_via_pintaildb",
    "gpu_execution",
    "hf_max_per_page",
    "hive_partition_listing_threshold",
    "hnsw_ef_search",
    "hnsw_enable_experimental_persistence",
    "hnsw_prefilter",
    "http_keep_alive",
    "http_retries",
    "http_retry_backoff",
    "http_retry_wait_ms",
    "http_timeout",
    "httpfs_client_implementation",
    "httpfs_connection_caching",
    "httpfs_enable_credential_refresh",
    "iceberg_default_format_version",
    "iceberg_equality_delete_fast_filter",
    "iceberg_logging_post_body_truncate_limit",
    "iceberg_metadata_log_clock_skew_ms",
    "iceberg_test_force_token_expiry",
    "iceberg_unsafe_skip_puffin_verification",
    "iceberg_use_metadata_log",
    "iceberg_use_server_side_scan_planning",
    "json_geometry_format",
    "merge_http_secret_into_s3_request",
    "mysql_bit1_as_boolean",
    "mysql_debug_show_queries",
    "mysql_enable_filter_pushdown",
    "mysql_enable_remote_pushdown",
    "mysql_enable_transactions",
    "mysql_incomplete_dates_as_nulls",
    "mysql_pool_acquire_mode",
    "mysql_pool_connection_idle_timeout_millis",
    "mysql_pool_connection_max_lifetime_millis",
    "mysql_pool_enable_reaper_thread",
    "mysql_pool_enable_thread_local_cache",
    "mysql_pool_health_check_query",
    "mysql_pool_size",
    "mysql_pool_wait_timeout_millis",
    "mysql_session_time_zone",
    "mysql_time_as_time",
    "mysql_tinyint1_as_boolean",
    "parquet_can_have_nan",
    "parquet_metadata_cache",
    "parquet_prefetch_column_gap",
    "parquet_use_page_index",
    "pg_array_as_varchar",
    "pg_connection_cache",
    "pg_connection_limit",
    "pg_debug_show_queries",
    "pg_enable_filter_pushdown",
    "pg_idle_in_transaction_timeout_millis",
    "pg_null_byte_replacement",
    "pg_numeric_as_varchar",
    "pg_numeric_nan_as_null",
    "pg_oauth_token",
    "pg_pages_per_task",
    "pg_pool_acquire_mode",
    "pg_pool_enable_reaper_thread",
    "pg_pool_enable_thread_local_cache",
    "pg_pool_health_check_query",
    "pg_pool_idle_timeout_millis",
    "pg_pool_max_connections",
    "pg_pool_max_lifetime_millis",
    "pg_pool_wait_timeout_millis",
    "pg_query_mode",
    "pg_staleness_query",
    "pg_staleness_query_enabled",
    "pg_statement_timeout_millis",
    "pg_use_binary_copy",
    "pg_use_ctid_scan",
    "pg_use_information_schema_introspection",
    "pg_use_text_protocol",
    "prefetch_all_parquet_files",
    "quack_authentication_function",
    "quack_authorization_function",
    "quack_cache_max_rows",
    "quack_debug_drop_batch",
    "quack_debug_duplicate_sends",
    "quack_debug_emit_delay_ms",
    "quack_debug_fetch_delay_ms",
    "quack_debug_send_delay_ms",
    "quack_default_client_id",
    "quack_default_heartbeat_timeout",
    "quack_enable_reconnects",
    "quack_fetch_read_ahead",
    "quack_loaded_at_us",
    "quack_prepare_inline_rows",
    "quack_rebalance_buffer_bytes",
    "quack_result_ttl",
    "quack_server_keep_alive_timeout",
    "quack_server_max_connections",
    "quack_server_stream_buffer_bytes",
    "quack_target_batch_bytes",
    "rtree_index_scan_min_rows",
    "rtree_index_scan_ratio",
    "s3_access_key_id",
    "s3_allow_recursive_globbing",
    "s3_enable_deprecated_url_parameters",
    "s3_endpoint",
    "s3_kms_key_id",
    "s3_list_concurrency",
    "s3_region",
    "s3_requester_pays",
    "s3_secret_access_key",
    "s3_session_token",
    "s3_uploader_max_filesize",
    "s3_uploader_max_parts_per_file",
    "s3_url_compatibility_mode",
    "s3_url_scheme_aliases",
    "s3_url_style",
    "s3_use_global_endpoint",
    "s3_use_ssl",
    "s3_version_id_pinning",
    "sqlite_all_varchar",
    "sqlite_debug_show_queries",
    "sqlite_disable_multithreaded_scans",
    "timezone",
    "ui_local_port",
    "ui_polling_interval",
    "ui_remote_url",
    "unsafe_disable_etag_checks",
    "unsafe_enable_version_guessing",
    "whoami_hostname",
    "whoami_meta",
    "whoami_name",
    "whoami_provider",
    "whoami_region",
    "whoami_started_at",
];

/// `CompressionType`'s names.
const COMPRESSION_TYPES: [&str; 16] = [
    "AUTO",
    "UNCOMPRESSED",
    "CONSTANT",
    "RLE",
    "DICTIONARY",
    "PFOR",
    "BITPACKING",
    "FSST",
    "CHIMP",
    "PATAS",
    "ALP",
    "ALPRD",
    "ZSTD",
    "ROARING",
    "EMPTY",
    "DICT_FSST",
];

/// `CompressionTypeToString`, in the order of [`COMPRESSION_TYPES`].
const COMPRESSION_TYPE_NAMES: [&str; 16] = [
    "Auto",
    "Uncompressed",
    "Constant",
    "RLE",
    "Dictionary",
    "PFOR",
    "BitPacking",
    "FSST",
    "Chimp",
    "Patas",
    "ALP",
    "ALPRD",
    "ZSTD",
    "Roaring",
    "Empty Validity",
    "DICT_FSST",
];

/// `EnumUtil::FromString<CompressionType>` of a name that is none.
fn compression_type_error(input: &str) -> Error {
    let scores = COMPRESSION_TYPES
        .iter()
        .map(|v| (v.to_string(), similarity_rating(v, input)))
        .collect();
    Error::new(
        ErrorKind::NotImplemented,
        format!(
            "Enum value: unrecognized value \"{input}\" for enum \"CompressionType\"\n{}",
            candidates_message(&top_n_strings(scores), "Candidates")
        ),
    )
}

/// The settings whose `OnSet` or `SetGlobal` refuses a NULL.
const NULL_REJECTING: &[&str] = &[
    "allocator_background_threads",
    "allow_community_extensions",
    "allow_extension_repositories",
    "allow_parser_override_extension",
    "allow_persistent_secrets",
    "allow_unredacted_secrets",
    "allow_unsigned_extensions",
    "allowed_configs",
    "allowed_directories",
    "allowed_paths",
    "arrow_output_version",
    "checkpoint_on_detach",
    "debug_checkpoint_abort",
    "debug_force_bitpacking_mode",
    "debug_physical_table_scan_execution_strategy",
    "debug_verify_progress",
    "debug_verify_statement",
    "debug_verify_vector",
    "debug_window_mode",
    "default_block_size",
    "default_transaction_invalidation_policy",
    "dialect_compatibility_mode",
    "enable_block_allocator",
    "enable_external_access",
    "enable_external_file_cache",
    "enable_logging",
    "enable_progress_bar",
    "enable_progress_bar_print",
    "explain_output",
    "extension_directories",
    "external_file_cache_local_max_block_size",
    "external_file_cache_remote_max_block_size",
    "external_file_cache_remote_min_block_size",
    "external_file_cache_request_sizing",
    "fsync_mode",
    "index_scan_percentage",
    "initial_column_segment_size",
    "lambda_syntax",
    "max_temp_directory_size",
    "pin_threads",
    "preserve_identifier_case",
    "progress_bar_time",
    "read_ahead_depth",
    "regex_match_operator_semantics",
    "show_behavior",
    "storage_block_prefetch",
    "table_function_identifier_conversion",
    "tracked_metrics",
    "validate_external_file_cache",
    "warnings_as_errors",
];

/// `OptimizerTypeFromString`'s names.
const OPTIMIZER_TYPES: &[&str] = &[
    "expression_rewriter",
    "filter_pullup",
    "filter_pushdown",
    "empty_result_pullup",
    "cte_filter_pusher",
    "regex_range",
    "in_clause",
    "join_order",
    "deliminator",
    "unnest_rewriter",
    "unused_columns",
    "statistics_propagation",
    "common_subexpressions",
    "common_aggregate",
    "column_lifetime",
    "limit_pushdown",
    "row_group_pruner",
    "top_n",
    "top_n_window_elimination",
    "build_side_probe_side",
    "compressed_materialization",
    "duplicate_groups",
    "reorder_filter",
    "sampling_pushdown",
    "join_filter_pushdown",
    "extension",
    "materialized_cte",
    "aggregate_function_rewriter",
    "late_materialization",
    "cte_inlining",
    "common_subplan",
    "join_elimination",
    "window_self_join",
    "window_join_pushdown",
    "projection_pullup",
    "outer_join_simplification",
    "window_rewriter",
    "partitioned_execution",
    "partial_aggregate_pushdown",
    "remote_pushdown",
    "grouping_sets",
    "type_pushdown",
    "scalar_fn_pushdown",
    "distinct_aggregate_rewrite",
    "aggregate_reuse",
    "projection_placement",
    "redundant_order_keys",
    "disjunctive_join_rewriter",
    "redundant_order",
    "self_join_aggregate",
    "scalar_aggregate_merge",
];

/// The custom `OnSet` callbacks of the settings pintail honors: they normalize the value.
fn on_set(setting: &SettingDefinition, value: Value) -> Result<Value> {
    let text = || value.try_to_string().map(|s| s.to_lowercase());
    if let Some(enum_name) = setting.enum_name {
        let input = value.try_to_string()?;
        if !setting.enum_values.iter().any(|v| v.eq_ignore_ascii_case(&input)) {
            let scores = setting
                .enum_values
                .iter()
                .map(|v| (v.to_string(), similarity_rating(v, &input)))
                .collect();
            return Err(Error::new(
                ErrorKind::NotImplemented,
                format!(
                    "Enum value: unrecognized value \"{input}\" for enum \"{enum_name}\"\n{}",
                    candidates_message(&top_n_strings(scores), "Candidates")
                ),
            ));
        }
    }
    let invalid = |message: String| Err(Error::new(ErrorKind::InvalidInput, message));
    let number = || value.try_to_string().ok().and_then(|s| s.parse::<f64>().ok());
    match setting.name {
        // `ProfilingModeSetting::SetLocal`
        "profiling_mode" if !value.is_null() => {
            let mode = value.try_to_string()?.to_lowercase();
            if !matches!(mode.as_str(), "standard" | "detailed" | "all") {
                return Err(Error::new(
                    ErrorKind::Parser,
                    format!("Unrecognized profiling mode \"{mode}\", supported formats: [standard, detailed, all]"),
                ));
            }
            return Ok(Value::varchar(mode));
        }
        // `ProfilingCoverageSetting::SetLocal`: an enum, which `GetSetting` names as its value is called
        "profiling_coverage" if !value.is_null() => {
            let given = value.try_to_string()?;
            return match given.to_uppercase().as_str() {
                coverage @ ("SELECT" | "ALL") => Ok(Value::varchar(coverage)),
                _ => Err(Error::new(
                    ErrorKind::NotImplemented,
                    format!("Enum value of type ProfilingCoverage: '{given}' not implemented"),
                )),
            };
        }
        // `ParseMemoryLimit` and `StringUtil::BytesToHumanReadableString`: a size, kept as its bytes; a negative
        // one, `none` or `null` is no limit
        "max_streaming_buffer_size" | "operator_memory_limit" | "write_buffer_row_group_memory_limit" => {
            if value.is_null() {
                return Ok(Value::null(LogicalType::VARCHAR));
            }
            let input = value.try_to_string()?.trim().to_lowercase();
            return Ok(
                match pintaildb_core::execution::temporary::parse_memory_limit(&input)? {
                    Some(bytes) => Value::varchar(pintaildb_core::planner::binder::human_readable_bytes(bytes)),
                    None => Value::null(LogicalType::VARCHAR),
                },
            );
        }
        // `ValidateGrammarExtensionsExist`: pintail registers no grammar extension
        "active_grammar_extensions" | "default_grammar_extensions" => {
            // NULL is none
            if value.is_null() {
                return Value::list(LogicalType::VARCHAR, Vec::new());
            }
            if let pintaildb_common::value::ValueData::List(names) = value.data()
                && !names.is_empty()
            {
                // `GetGrammarExtensionNames`: names, each once
                let mut seen: Vec<String> = Vec::new();
                for name in names {
                    if name.is_null() {
                        return invalid(format!("'{}' list values cannot be NULL", setting.name));
                    }
                    let name = name.try_to_string()?;
                    if seen.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
                        return invalid(format!("'{}' list contains duplicate value '{name}'", setting.name));
                    }
                    seen.push(name);
                }
                let names = seen;
                return invalid(format!(
                    "Can't set '{}', the following extensions don't exist: {}",
                    setting.name,
                    names.join(",")
                ));
            }
        }
        // `ProfilingRendererSettingsSetting::SetLocal`: a value for each setting named
        "profiling_renderer_settings" => {
            if let pintaildb_common::value::ValueData::List(entries) = value.data() {
                for entry in entries {
                    if let pintaildb_common::value::ValueData::Struct(pair) = entry.data()
                        && pair.len() == 2
                        && pair[1].is_null()
                    {
                        return invalid(format!(
                            "profiling_renderer_settings: the value of \"{}\" cannot be NULL",
                            pair[0].try_to_string()?
                        ));
                    }
                }
            }
        }
        // `DefaultBlockSizeSetting::SetGlobal` (`Storage::VerifyBlockAllocSize`)
        "default_block_size" if !value.is_null() => {
            if let Ok(size) = value.try_to_string()?.trim().parse::<u64>() {
                if !size.is_power_of_two() {
                    return invalid(format!("the block size must be a power of two, got {size}"));
                }
                if size < 16384 {
                    return invalid(format!(
                        "the block size must be greater or equal than the minimum block size of 16384, got {size}"
                    ));
                }
                if size > 262144 {
                    return invalid(format!(
                        "the block size must be lesser or equal than the maximum block size of 262144, got {size}"
                    ));
                }
            }
        }
        // `ExternalFileCache{LocalMax,RemoteMax,RemoteMin}BlockSizeSetting::OnSet` (`ValidateExternalFileCacheBlockSize`)
        "external_file_cache_local_max_block_size"
        | "external_file_cache_remote_max_block_size"
        | "external_file_cache_remote_min_block_size" => {
            if value.is_null() {
                return invalid(format!("{} setting cannot be NULL", setting.name));
            }
            if value.as_i128() == Some(0) {
                return invalid(format!("Invalid option for {}: value must be positive", setting.name));
            }
            if let Some(size) = value.as_i128()
                && (size < 0 || (size & (size - 1)) != 0)
            {
                return invalid(format!(
                    "Invalid option for {}: block size must be a power of two, got {size}",
                    setting.name
                ));
            }
        }
        // `RegexMatchOperatorSemanticsSetting::OnSet`
        "regex_match_operator_semantics" => {
            if value.is_null() {
                return invalid("regex_match_operator_semantics setting cannot be NULL".to_string());
            }
            let input = value.try_to_string()?;
            const NAMES: [&str; 2] = ["PARTIAL", "FULL"];
            if !NAMES.iter().any(|name| name.eq_ignore_ascii_case(&input)) {
                let scores = NAMES
                    .iter()
                    .map(|name| (name.to_string(), similarity_rating(name, &input)))
                    .collect();
                return Err(Error::new(
                    ErrorKind::NotImplemented,
                    format!(
                        "Enum value: unrecognized value \"{input}\" for enum \"RegexMatchOperatorSemantics\"\n{}",
                        candidates_message(&top_n_strings(scores), "Candidates")
                    ),
                ));
            }
        }
        // `PreserveIdentifierCaseSetting::OnSet`: the 1.x boolean still works
        "preserve_identifier_case" => {
            if value.is_null() {
                return invalid("preserve_identifier_case setting cannot be NULL".to_string());
            }
            let input = value.try_to_string()?;
            if let Ok(boolean) = cast_value(&value, &LogicalType::BOOLEAN)
                && let pintaildb_common::value::ValueData::Bool(on) = boolean.data()
            {
                return Ok(Value::varchar(if *on { "preserve_case" } else { "lowercase" }));
            }
            match input.to_lowercase().as_str() {
                "preserve_case" | "lowercase" | "uppercase" => return Ok(Value::varchar(input.to_lowercase())),
                _ => {
                    return invalid(format!(
                        "Unrecognized parameter for option preserve_identifier_case \"{input}\", expected one of: \
                         preserve_case, lowercase, uppercase"
                    ));
                }
            }
        }
        // `CurrentDialectSetting::OnLocalSet`: there are no dialect extensions
        "current_dialect" if !value.is_null() => {
            return invalid(format!("Dialect \"{}\" is not installed", value.try_to_string()?));
        }
        "threads" if number().is_some_and(|n| n < 1.0) => {
            return Err(Error::new(ErrorKind::Syntax, "Must have at least 1 thread!"));
        }
        "progress_bar_time" if number().is_some_and(|n| n < 0.0) => {
            return invalid("progress_bar_time setting cannot be negative".into());
        }
        "index_scan_percentage" if !number().is_some_and(|n| (0.0..=1.0).contains(&n)) => {
            return invalid("the index scan percentage must be within [0, 1]".into());
        }
        "initial_column_segment_size" => match number() {
            Some(n) if n < 8.0 => {
                return invalid(
                    "The initial column segment size must be at least 8 bytes (default block header storage size)"
                        .into(),
                );
            }
            Some(n) if !(n as u64).is_power_of_two() => {
                return invalid("The initial column segment size must be a power of two".into());
            }
            _ => {}
        },
        "read_ahead_depth" if number().is_some_and(|n| n < -1.0) => {
            return invalid("read_ahead_depth must be -1 (automatic), 0 (disabled) or a positive number".into());
        }
        "http_client_pool_capacity" if number().is_some_and(|n| n <= 0.0) => {
            return invalid(
                "http_client_pool_capacity must be a positive integer, RESET it to return to the automatic value"
                    .into(),
            );
        }
        "profiling_mode" => {
            let mode = text()?;
            if !matches!(mode.as_str(), "standard" | "detailed" | "all") {
                return Err(Error::new(
                    ErrorKind::Parser,
                    format!("Unrecognized profiling mode \"{mode}\", supported formats: [standard, detailed, all]"),
                ));
            }
        }
        // `DisabledCompressionMethodsSetting`: what every column can fall back to stays
        "disabled_compression_methods" => {
            for entry in value.try_to_string()?.split(',') {
                let entry = entry.trim().to_lowercase();
                if entry == "none" {
                    break;
                }
                if entry.is_empty() {
                    continue;
                }
                if !COMPRESSION_TYPES.iter().any(|t| t.eq_ignore_ascii_case(&entry)) {
                    return Err(compression_type_error(&entry));
                }
                if matches!(entry.as_str(), "auto" | "constant" | "empty" | "uncompressed") {
                    return invalid(format!("Compression method {entry} cannot be disabled"));
                }
            }
        }
        // `DBConfig::AddAllowedConfig`
        "allowed_configs" => {
            if let pintaildb_common::value::ValueData::List(names) = value.data() {
                for name in names {
                    let name = name.try_to_string()?;
                    if name.is_empty() {
                        return invalid("Cannot provide an empty string for allowed_configs".into());
                    }
                    if name.eq_ignore_ascii_case("allowed_configs") || name.eq_ignore_ascii_case("lock_configuration") {
                        return invalid(format!("Cannot include \"{name}\" in allowed_configs"));
                    }
                    if find_setting(&name).is_none()
                        && !EXTENSION_SETTING_NAMES.iter().any(|s| s.eq_ignore_ascii_case(&name))
                    {
                        return invalid(format!("Unknown configuration option \"{name}\" in allowed_configs"));
                    }
                }
                // kept by their canonical names, so that an alias finds them (`CheckLock`)
                let canonical = names
                    .iter()
                    .map(|name| {
                        let name = name.try_to_string()?;
                        Ok(Value::varchar(
                            find_setting(&name).map_or(name.clone(), |(_, setting)| setting.name.to_string()),
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                return Value::list(LogicalType::VARCHAR, canonical);
            }
        }
        // `DisabledOptimizersSetting::SetGlobal`: `OptimizerTypeFromString` of each entry
        "disabled_optimizers" => {
            let list = value.try_to_string()?;
            for entry in list.split(',') {
                let entry = entry.trim().to_lowercase();
                if !entry.is_empty() && !OPTIMIZER_TYPES.contains(&entry.as_str()) {
                    let names: Vec<String> = OPTIMIZER_TYPES.iter().map(|s| s.to_string()).collect();
                    return Err(Error::new(
                        ErrorKind::Parser,
                        format!(
                            "Optimizer type \"{entry}\" not recognized\n{}",
                            candidates_error_message(&names, &entry, "Candidate optimizers")
                        ),
                    ));
                }
            }
        }
        _ => {}
    }
    Ok(match setting.name {
        // `ForceCompressionSetting::OnSet`: a `CompressionType` that can be forced
        "force_compression" => {
            let compression = text()?;
            if compression == "none" || compression == "auto" {
                return Ok(Value::varchar("auto"));
            }
            let input = value.try_to_string()?;
            let Some(found) = COMPRESSION_TYPES.iter().find(|t| t.eq_ignore_ascii_case(&compression)) else {
                return Err(compression_type_error(&input));
            };
            match *found {
                "CONSTANT" | "EMPTY" => {
                    return Err(Error::new(
                        ErrorKind::Parser,
                        "auto / constant cannot be used for force_compression",
                    ));
                }
                "CHIMP" | "PATAS" => {
                    let name = if *found == "CHIMP" { "Chimp" } else { "Patas" };
                    return Err(Error::new(
                        ErrorKind::Parser,
                        format!("Attempted to force a deprecated compression type ({name})"),
                    ));
                }
                _ => value,
            }
        }
        // `DefaultCollationSetting::OnSet`: the collation has to exist
        "default_collation" => {
            pintaildb_core::planner::collation::test_collation(&value.try_to_string()?)?;
            value
        }
        "default_null_order" => {
            let parameter = text()?;
            Value::varchar(match parameter.as_str() {
                "nulls_first" | "nulls first" | "null first" | "first" => "NULLS_FIRST",
                "nulls_last" | "nulls last" | "null last" | "last" => "NULLS_LAST",
                "nulls_first_on_asc_last_on_desc" | "sqlite" | "mysql" => "NULLS_FIRST_ON_ASC_LAST_ON_DESC",
                "nulls_last_on_asc_first_on_desc" | "postgres" => "NULLS_LAST_ON_ASC_FIRST_ON_DESC",
                _ => {
                    return Err(Error::new(
                        ErrorKind::Parser,
                        format!(
                            "Unrecognized parameter for option NULL_ORDER \"{parameter}\", expected either NULLS \
                             FIRST, NULLS LAST, SQLite, MySQL or Postgres"
                        ),
                    ));
                }
            })
        }
        "default_order" => {
            let parameter = text()?;
            Value::varchar(match parameter.as_str() {
                "ascending" | "asc" => "ASC",
                "descending" | "desc" => "DESC",
                _ => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "Unrecognized parameter for option DEFAULT_ORDER \"{parameter}\". Expected ASC or DESC."
                        ),
                    ));
                }
            })
        }
        // `MaxMemorySetting::SetGlobal` and `GetSetting`: a size, shown as one
        "max_memory" => {
            use pintaildb_core::execution::temporary::format_bytes;
            Value::varchar(format_bytes(max_memory_bytes(&value)?))
        }
        // `MaxTempDirectorySizeSetting::SetGlobal`
        "max_temp_directory_size" => {
            use pintaildb_core::execution::temporary::{format_bytes, parse_memory_limit};
            if value.is_null() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "max_temp_directory_size setting cannot be NULL",
                ));
            }
            let input = value.try_to_string()?;
            if input == pintaildb_core::execution::temporary::DEFAULT_TEMP_DIRECTORY_SIZE {
                value
            } else {
                Value::varchar(format_bytes(parse_memory_limit(&input)?.unwrap_or(u64::MAX)))
            }
        }
        // a size, shown as one, as `max_temp_directory_size`
        "remote_block_cache_max_size" => {
            use pintaildb_core::execution::temporary::{format_bytes, parse_memory_limit};
            if value.is_null() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "remote_block_cache_max_size setting cannot be NULL",
                ));
            }
            Value::varchar(format_bytes(
                parse_memory_limit(&value.try_to_string()?)?.unwrap_or(u64::MAX),
            ))
        }
        // `DisabledCompressionMethodsSetting::GetSetting`: the methods, once each in the order of `CompressionType`,
        // as `CompressionTypeToString` names them; `none` clears them
        "disabled_compression_methods" => {
            let mut disabled = [false; COMPRESSION_TYPES.len()];
            for entry in value.try_to_string()?.split(',') {
                let entry = entry.trim();
                if entry.eq_ignore_ascii_case("none") {
                    disabled = [false; COMPRESSION_TYPES.len()];
                    break;
                }
                if let Some(at) = COMPRESSION_TYPES.iter().position(|t| t.eq_ignore_ascii_case(entry)) {
                    disabled[at] = true;
                }
            }
            let names: Vec<&str> = COMPRESSION_TYPE_NAMES
                .iter()
                .zip(disabled)
                .filter_map(|(name, disabled)| disabled.then_some(*name))
                .collect();
            Value::varchar(names.join(","))
        }
        _ => value,
    })
}

/// The default of the setting at `index`: what the database set as its own (`DBConfig::SetDefaultTempDirectory`),
/// else [`default_value`].
fn database_default(index: usize, setting: &SettingDefinition, global: &SettingValues) -> Option<Value> {
    global.2.get(&index).cloned().or_else(|| default_value(setting))
}

/// Sets the default of `name` this database has, which RESET goes back to (`DBConfig::SetDefaultTempDirectory`
/// makes `temp_directory` the database file's with `.tmp`, or `.tmp` in memory).
/// `MaxMemorySetting::SetGlobal`: the bytes `memory_limit` is set to, exactly, from a size or a percentage of the
/// machine's memory.
pub fn max_memory_bytes(value: &Value) -> Result<u64> {
    use pintaildb_core::execution::temporary::{parse_memory_limit, physical_memory};
    let input = value.try_to_string()?;
    Ok(match input.strip_suffix('%') {
        Some(percentage) => {
            let percentage: f64 = percentage
                .trim()
                .parse()
                .ok()
                .filter(|p| (0.0..=100.0).contains(p))
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidInput,
                        format!("Unable to parse valid percentage (input: {input})"),
                    )
                })?;
            let memory = physical_memory().unwrap_or(u64::MAX) as f64;
            // C++ rounds a tiny percentage down to whole bytes, but never to none
            ((percentage * memory / 100.0) as u64).max(1)
        }
        None => parse_memory_limit(&input)?.unwrap_or(u64::MAX),
    })
}

pub fn set_database_default(name: &str, value: Value, global: &mut SettingValues) {
    if let Some((index, _)) = find_setting(name) {
        global.2.insert(index, value);
    }
}

/// The default value of a setting, if it has one (`DBConfig::TryGetDefaultValue`).
fn default_value(setting: &SettingDefinition) -> Option<Value> {
    // `StandardVectorSizeSetting::GetSetting`
    if setting.name == "standard_vector_size" {
        return Some(Value::ubigint(pintaildb_common::STANDARD_VECTOR_SIZE as u64));
    }
    // the `GetSetting` of the settings with their own implementation: what `DBConfigOptions` and
    // `ClientConfig` start with
    match setting.name {
        "custom_user_agent"
        | "disabled_compression_methods"
        | "disabled_filesystems"
        | "disabled_optimizers"
        | "profiling_output" => return Some(Value::varchar("")),
        // `HTTPProxySetting::ResetGlobal`: the `HTTP_PROXY` environment variable
        "http_proxy" => return Some(Value::varchar(std::env::var("HTTP_PROXY").unwrap_or_default())),
        "allowed_configs"
        | "allowed_directories"
        | "allowed_paths"
        | "trusted_extension_keys"
        | "extension_directories"
        | "active_grammar_extensions"
        | "default_grammar_extensions" => {
            return Value::list(LogicalType::VARCHAR, Vec::new()).ok();
        }
        "enable_progress_bar" => return Some(Value::boolean(false)),
        "enable_progress_bar_print" | "allow_persistent_secrets" => return Some(Value::boolean(true)),
        "progress_bar_time" => return Some(Value::bigint(2000)),
        // `MaxMemorySetting::GetSetting` of what `DBConfig::SetDefaultMaxMemory` set: 80% of the machine's memory
        "max_memory" => {
            use pintaildb_core::execution::temporary::{default_memory_limit, format_bytes};
            return Some(Value::varchar(format_bytes(default_memory_limit() as u64)));
        }
        // `ThreadsSetting::GetSetting` of what `DBConfig` starts with: every thread the machine has
        "threads" => {
            let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
            return Some(Value::bigint(threads as i64));
        }
        "profiling_coverage" => return Some(Value::varchar("SELECT")),
        "default_secret_storage" => return Some(Value::varchar("local_file")),
        "checkpoint_threshold" => return Some(Value::varchar("16.0 MiB")),
        // `ProfilingRendererSettingsSetting::GetSetting`: no settings, an empty MAP
        "profiling_renderer_settings" => {
            let ty = LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR);
            return Value::new(ty, pintaildb_common::value::ValueData::List(Vec::new())).ok();
        }
        // `HTTPTransportManager::AutomaticCapacity`: derived from the machine, at least 1
        "http_client_pool_capacity" => {
            let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
            return Some(Value::bigint(threads.max(1) as i64));
        }
        // `ClientConfig::streaming_buffer_size`
        "max_streaming_buffer_size" => return Some(Value::varchar("10.0 MiB")),
        // `MaxTempDirectorySizeSetting::GetSetting`: nothing set, and no temporary directory in use
        "max_temp_directory_size" => {
            return Some(Value::varchar(
                pintaildb_core::execution::temporary::DEFAULT_TEMP_DIRECTORY_SIZE,
            ));
        }
        _ => {}
    }
    let text = setting.default_value?;
    let ty = input_type(setting).ok()?;
    let value = cast_value(&Value::varchar(text), &ty).ok()?;
    on_set(setting, value.clone()).ok().or(Some(value))
}

/// Setting values of one scope. The database's (global) values also hold the extension options registered at run
/// time (the extension options of `DBConfig::user_settings`), whose values sit after those of the built-in settings.
#[derive(Debug, Default, Clone)]
pub struct SettingValues(HashMap<usize, Value>, Vec<ExtensionOption>, HashMap<usize, Value>);

/// `ExtensionOption`: an option registered while the database runs (`DBConfig::AddExtensionOption`, as
/// `pintaildb_register_config_option` does), set, reset and read as any other.
#[derive(Debug, Clone)]
pub struct ExtensionOption {
    pub name: String,
    pub description: String,
    pub ty: LogicalType,
    pub default_value: Value,
    /// The scope a SET without one uses (`default_scope`): anything but `Global` means the session
    pub default_scope: SetScope,
    /// `set_function`: what checks a value SET gives it, after the cast, and the value it stores instead. It is
    /// given the scope the statement named (`Automatic` if none); RESET calls it too, with the default and the scope
    /// it resolves to.
    pub on_set: Option<fn(SetScope, &Value) -> Result<Value>>,
}

/// Where a current value comes from (`SettingLookupResult::GetScope`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingLookupScope {
    Local,
    Global,
}

/// The index of the values of the extension option `at` of the registered ones.
fn extension_index(at: usize) -> usize {
    SETTINGS.len() + EXTENSION_SETTINGS.len() + at
}

/// `DBConfig::TryGetExtensionOption`: a registered extension option by name, case-insensitively, with the index of
/// its values.
fn find_extension_option<'a>(name: &str, global: &'a SettingValues) -> Option<(usize, &'a ExtensionOption)> {
    global
        .1
        .iter()
        .enumerate()
        .find(|(_, option)| option.name.eq_ignore_ascii_case(name))
        .map(|(at, option)| (extension_index(at), option))
}

/// `DBConfig::AddExtensionOption` (`HasExtensionOption` first, as `pintaildb_register_config_option` checks): adds
/// `option`, whose default, unless NULL, becomes its global value. An extension option of that name is an error.
pub fn add_extension_option(option: ExtensionOption, global: &mut SettingValues) -> Result<()> {
    if find_extension_option(&option.name, global).is_some() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("extension option \"{}\" already exists", option.name),
        ));
    }
    let index = extension_index(global.1.len());
    if !option.default_value.is_null() {
        global.0.insert(index, option.default_value.clone());
    }
    global.1.push(option);
    Ok(())
}

/// `ExtensionOption::ResolveScope`: `true` means global. Extension options support both scopes.
fn extension_scope(option: &ExtensionOption, scope: SetScope) -> bool {
    let scope = if scope == SetScope::Automatic {
        option.default_scope
    } else {
        scope
    };
    scope == SetScope::Global
}

/// `TryGetCurrentSetting`: the current value of `name` and where it comes from: the session's, else the database's,
/// else the default (global); `None` for no such setting, or one without a value.
pub fn lookup_setting(
    name: &str,
    global: &SettingValues,
    session: &SettingValues,
) -> Option<(Value, SettingLookupScope)> {
    let (index, setting) = match find_setting(name) {
        Some((index, setting)) => (index, Some(setting)),
        None => (find_extension_option(name, global)?.0, None),
    };
    if let Some(value) = session.0.get(&index) {
        return Some((value.clone(), SettingLookupScope::Local));
    }
    if let Some(value) = global.0.get(&index) {
        return Some((value.clone(), SettingLookupScope::Global));
    }
    database_default(index, setting?, global).map(|value| (value, SettingLookupScope::Global))
}

/// `UserSettings::TryGetSetting`: the value `SET` gave a setting, of the session or else the database; `None` where
/// it has its default.
pub fn user_setting(name: &str, global: &SettingValues, session: &SettingValues) -> Option<Value> {
    let index = match find_setting(name) {
        Some((index, _)) => index,
        None => find_extension_option(name, global)?.0,
    };
    session.0.get(&index).or_else(|| global.0.get(&index)).cloned()
}

/// `PhysicalSet::GetSettingScope`: the scope `SET` without a scope uses, and the checks of an
/// explicit one. `true` means global.
fn resolve_scope(setting: &SettingDefinition, scope: SetScope) -> Result<bool> {
    resolve_scope_of(setting, scope, false)
}

/// [`resolve_scope`] for SET (`reset` false) or RESET. A setting with its own implementation (no
/// generic default) has no scope to check: what it cannot do is a missing `set_local` or
/// `set_global` callback (`PhysicalSet::SetVariable`, `PhysicalReset`).
fn resolve_scope_of(setting: &SettingDefinition, scope: SetScope, reset: bool) -> Result<bool> {
    let invalid = |message: String| Err(Error::new(ErrorKind::InvalidInput, message));
    let custom = setting.default_value.is_none();
    let callback_missing = |locally: bool| {
        let place = if locally { "locally" } else { "globally" };
        let message = if reset {
            format!("option \"{}\" cannot be reset {place}", setting.name)
        } else {
            format!("option {} cannot be set {place}", setting.name)
        };
        Err(Error::new(ErrorKind::Catalog, message))
    };
    match scope {
        SetScope::Local | SetScope::Session if custom && setting.scope == SettingScope::GlobalOnly => {
            callback_missing(true)
        }
        SetScope::Global if custom && setting.scope == SettingScope::LocalOnly => callback_missing(false),
        SetScope::Automatic => Ok(matches!(
            setting.scope,
            SettingScope::GlobalOnly | SettingScope::GlobalDefault
        )),
        SetScope::Local | SetScope::Session if setting.scope == SettingScope::GlobalOnly => invalid(format!(
            "Setting \"{}\" cannot be set as a session variable - it can only be set globally",
            setting.name
        )),
        SetScope::Local | SetScope::Session => Ok(false),
        SetScope::Global if setting.scope == SettingScope::LocalOnly => invalid(format!(
            "Setting \"{}\" cannot be set as a global variable - it can only be set per session",
            setting.name
        )),
        SetScope::Global => Ok(true),
        SetScope::Variable => Err(pintaildb_core::unported("SET VARIABLE")),
    }
}

/// `PhysicalSet::SetVariable`: validates `value` for the setting `name` and stores it in the
/// global or session values.
pub fn set_variable(
    name: &str,
    scope: SetScope,
    value: &Value,
    global: &mut SettingValues,
    session: &mut SettingValues,
) -> Result<()> {
    if scope == SetScope::Variable {
        return Err(pintaildb_core::unported("SET VARIABLE"));
    }
    check_lock(name, global, session)?;
    let Some((index, setting)) = find_setting(name) else {
        // `PhysicalSet::SetExtensionVariable`: the value cast to the option's type, in the resolved scope
        let (index, option) = find_extension_option(name, global).ok_or_else(|| unrecognized(name))?;
        let is_global = extension_scope(option, scope);
        let value = cast_value(value, &option.ty).map_err(|error| match error.kind {
            ErrorKind::Conversion => Error::new(
                ErrorKind::InvalidInput,
                format!("Failed to cast value: {}", error.message),
            ),
            _ => error,
        })?;
        let value = match option.on_set {
            Some(on_set) => on_set(scope, &value)?,
            None => value,
        };
        check_disabled_for_good(&option.name, index, &value, global)?;
        let target = if is_global { global } else { session };
        target.0.insert(index, value);
        return Ok(());
    };
    read_only(setting.name)?;
    let is_global = resolve_scope(setting, scope)?;
    if value.is_null() {
        let invalid = |message: String| Err(Error::new(ErrorKind::InvalidInput, message));
        match setting.name {
            "threads" | "external_threads" | "async_threads" | "ordered_aggregate_threshold" => {
                return invalid(format!("{} must be a positive integer", setting.name));
            }
            "perfect_ht_threshold" => return invalid("perfect_ht_threshold must be an integer".into()),
            "http_client_pool_capacity" => {
                return invalid("http_client_pool_capacity must be a positive integer".into());
            }
            name if NULL_REJECTING.contains(&name) => return invalid(format!("{name} setting cannot be NULL")),
            _ => {}
        }
    }
    // `PerfectHtThresholdSetting::OnSet` sees the value before it is cast
    if setting.name == "perfect_ht_threshold"
        && let Some(bits) = value.as_i128()
        && !(0..=32).contains(&bits)
    {
        return Err(Error::new(
            ErrorKind::Parser,
            "Perfect HT threshold out of range: should be within range 0 - 32",
        ));
    }
    // `Value::CastAs`: a value that does not cast is not one of the setting's
    let value = cast_value(value, &input_type(setting)?).map_err(|error| match error.kind {
        ErrorKind::Conversion => Error::new(
            ErrorKind::InvalidInput,
            format!("Failed to cast value: {}", error.message),
        ),
        _ => error,
    })?;
    running_only(setting.name)?;
    let value = on_set(setting, value)?;
    let value = file_access_on_set(setting.name, value, global, session)?;
    if UNHONORED.contains(&setting.name) && Some(&value) != default_value(setting).as_ref() {
        return Err(pintaildb_core::unported(format!("the {} setting", setting.name)));
    }
    let target = if is_global { global } else { session };
    target.0.insert(index, value);
    Ok(())
}

/// `S3URLParametersOption::Set`: an option that, once set to false for the database, keeps it: NULL and true can be
/// changed, an explicit false cannot.
fn check_disabled_for_good(name: &str, index: usize, next: &Value, global: &SettingValues) -> Result<()> {
    const DISABLED_FOR_GOOD: &[&str] = &["s3_enable_deprecated_url_parameters"];
    if !DISABLED_FOR_GOOD.iter().any(|option| option.eq_ignore_ascii_case(name)) {
        return Ok(());
    }
    let is_false = |value: &Value| matches!(value.data(), pintaildb_common::value::ValueData::Bool(false));
    if global.0.get(&index).is_some_and(is_false) && !is_false(next) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("{name} cannot be changed after being explicitly disabled"),
        ));
    }
    Ok(())
}

/// `DBConfig::CheckLock`: with `lock_configuration`, only `schema`, `search_path` and what
/// `allowed_configs` names (by canonical name) can change.
pub fn check_lock(name: &str, global: &SettingValues, session: &SettingValues) -> Result<()> {
    let locked = current_value("lock_configuration", global, session)
        .is_some_and(|value| matches!(value.data(), pintaildb_common::value::ValueData::Bool(true)));
    if !locked || name.eq_ignore_ascii_case("schema") || name.eq_ignore_ascii_case("search_path") {
        return Ok(());
    }
    let canonical = |name: &str| find_setting(name).map_or_else(|| name.to_string(), |(_, s)| s.name.to_string());
    let wanted = canonical(name);
    if let Some(allowed) = current_value("allowed_configs", global, session)
        && let pintaildb_common::value::ValueData::List(names) = allowed.data()
    {
        for allowed in names {
            if allowed
                .try_to_string()
                .is_ok_and(|a| canonical(&a).eq_ignore_ascii_case(&wanted))
            {
                return Ok(());
            }
        }
    }
    Err(Error::new(
        ErrorKind::InvalidInput,
        format!("Cannot change configuration option {name} - the configuration has been locked"),
    ))
}

/// `CustomUserAgentSetting`, `PintailDBAPISetting` and `AccessModeSetting`: set when the database starts, not after.
fn running_only(name: &str) -> Result<()> {
    if matches!(name, "custom_user_agent" | "pintaildb_api" | "access_mode") {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Cannot change {name} setting while database is running"),
        ));
    }
    Ok(())
}

/// `PhysicalReset`: forgets the value of `name` in the scope `RESET` names.
pub fn reset_variable(
    name: &str,
    scope: SetScope,
    global: &mut SettingValues,
    session: &mut SettingValues,
) -> Result<()> {
    if scope == SetScope::Variable {
        return Err(pintaildb_core::unported("RESET VARIABLE"));
    }
    check_lock(name, global, session)?;
    let Some((index, setting)) = find_setting(name) else {
        // `PhysicalReset::ResetExtensionVariable`: the default, globally unless NULL (`DBConfig::ResetOption`), or
        // as the session's value
        let (index, option) = find_extension_option(name, global).ok_or_else(|| unrecognized(name))?;
        let default = option.default_value.clone();
        let is_global = extension_scope(option, scope);
        if let Some(on_set) = option.on_set {
            on_set(if is_global { SetScope::Global } else { SetScope::Session }, &default)?;
        }
        check_disabled_for_good(&option.name, index, &default, global)?;
        if is_global {
            if default.is_null() {
                global.0.remove(&index);
            } else {
                global.0.insert(index, default);
            }
        } else {
            session.0.insert(index, default);
        }
        return Ok(());
    };
    read_only(setting.name)?;
    running_only(setting.name)?;
    if matches!(
        setting.name,
        "allowed_directories" | "allowed_paths" | "remote_block_cache_directory"
    ) {
        check_external_access_enabled(setting.name, global, session)?;
    }
    if setting.name == "temp_directory" {
        check_temp_directory_change(global, session)?;
    }
    // `DisabledFileSystemsSetting::ResetGlobal`: nothing disabled, which a disabled one refuses
    if setting.name == "disabled_filesystems" {
        disabled_file_systems("", global, session)?;
    }
    if resolve_scope_of(setting, scope, true)? {
        global.0.remove(&index);
    } else {
        session.0.remove(&index);
    }
    Ok(())
}

/// Whether `enable_external_access` is on.
pub fn external_access_enabled(global: &SettingValues, session: &SettingValues) -> bool {
    current_value("enable_external_access", global, session)
        .is_none_or(|value| !matches!(value.data(), pintaildb_common::value::ValueData::Bool(false)))
}

/// What may still be read and written while `enable_external_access` is off; `None` while it is on.
pub fn file_access(global: &SettingValues, session: &SettingValues) -> Option<FileAccess> {
    if external_access_enabled(global, session) {
        return None;
    }
    let list = |name: &str| -> std::collections::BTreeSet<String> {
        current_value(name, global, session)
            .map(|value| list_items(&value))
            .unwrap_or_default()
            .iter()
            .filter_map(|value| value.try_to_string().ok())
            .collect()
    };
    Some(FileAccess {
        paths: list("allowed_paths"),
        directories: list("allowed_directories"),
    })
}

/// Adds `path` to `allowed_paths` (`DBConfig::AddAllowedPath`).
pub fn add_allowed_path(path: &str, global: &mut SettingValues) {
    let Some((index, _)) = find_setting("allowed_paths") else {
        return;
    };
    let mut paths: std::collections::BTreeSet<String> = global
        .0
        .get(&index)
        .map(list_items)
        .unwrap_or_default()
        .iter()
        .filter_map(|value| value.try_to_string().ok())
        .collect();
    paths.insert(sanitize_allowed_path(path));
    global.0.insert(index, varchar_list(paths));
}

/// Lets one connection's session read and write `path` while `enable_external_access` is off: its own
/// `allowed_paths` become the database's with `path` and the WAL files beside it added. Not reachable
/// from SQL; for the program that embeds the database (no C++ counterpart).
pub fn allow_session_path(path: &str, global: &SettingValues, session: &mut SettingValues) {
    let Some((index, _)) = find_setting("allowed_paths") else {
        return;
    };
    if !session.0.contains_key(&index)
        && let Some(value) = global.0.get(&index)
    {
        session.0.insert(index, value.clone());
    }
    for suffix in ["", ".wal", ".wal.checkpoint", ".wal.recovery"] {
        add_allowed_path(&format!("{path}{suffix}"), session);
    }
}

/// The items of a LIST value; none for anything else.
fn list_items(value: &Value) -> Vec<Value> {
    match value.data() {
        pintaildb_common::value::ValueData::List(items) => items.clone(),
        _ => Vec::new(),
    }
}

fn varchar_list(items: impl IntoIterator<Item = String>) -> Value {
    Value::list(LogicalType::VARCHAR, items.into_iter().map(Value::varchar).collect()).expect("a list of VARCHAR")
}

fn check_external_access_enabled(name: &str, global: &SettingValues, session: &SettingValues) -> Result<()> {
    if external_access_enabled(global, session) {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::InvalidInput,
        format!("Cannot change {name} when enable_external_access is disabled"),
    ))
}

/// `TempDirectorySetting::SetGlobal` and `ResetGlobal`.
fn check_temp_directory_change(global: &SettingValues, session: &SettingValues) -> Result<()> {
    if external_access_enabled(global, session) {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::Permission,
        "Modifying the temp_directory has been disabled by configuration",
    ))
}

/// `FileSystemRegistry::SetDisabledFileSystems`: the file systems named, without blanks, sorted.
/// One that is disabled stays so.
fn disabled_file_systems(text: &str, global: &SettingValues, session: &SettingValues) -> Result<String> {
    let mut names: Vec<String> = Vec::new();
    for name in text.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if names.iter().any(|n| n == name) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Duplicate disabled file system \"{name}\""),
            ));
        }
        names.push(name.to_string());
    }
    let before = current_value("disabled_filesystems", global, session)
        .filter(|v| !v.is_null())
        .and_then(|v| v.try_to_string().ok())
        .unwrap_or_default();
    for disabled in before.split(',').filter(|n| !n.is_empty()) {
        if !names.iter().any(|n| n == disabled) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("File system \"{disabled}\" has been disabled previously, it cannot be re-enabled"),
            ));
        }
    }
    names.sort();
    Ok(names.join(","))
}

/// `EnableExternalAccessSetting::OnSet`, `AllowedDirectoriesSetting::SetGlobal` and
/// `AllowedPathsSetting::SetGlobal`: the paths are kept as `SanitizeAllowedPath` makes them.
fn file_access_on_set(name: &str, value: Value, global: &SettingValues, session: &SettingValues) -> Result<Value> {
    match name {
        "enable_external_access" => {
            if matches!(value.data(), pintaildb_common::value::ValueData::Bool(true)) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "Cannot enable external access while database is running",
                ));
            }
            Ok(value)
        }
        // `WarningsAsErrorsSetting::OnSet`: warnings go through the logger
        "warnings_as_errors" => {
            if value.is_null() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "warnings_as_errors setting cannot be NULL",
                ));
            }
            let enabled = get_setting("enable_logging", global, session).is_ok_and(|v| {
                v.as_i128().is_some_and(|n| n != 0)
                    || matches!(v.data(), pintaildb_common::value::ValueData::Bool(true))
            });
            if matches!(value.data(), pintaildb_common::value::ValueData::Bool(true)) && !enabled {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "Cannot set 'warnings_as_errors=true'; no logger is available. To solve, run: 'SET \
                     enable_logging=true;'",
                ));
            }
            Ok(value)
        }
        // `TempDirectorySetting::SetGlobal`: NULL is no directory, as the empty string
        "temp_directory" => {
            check_temp_directory_change(global, session)?;
            Ok(if value.is_null() { Value::varchar("") } else { value })
        }
        "disabled_filesystems" => {
            let text = if value.is_null() {
                String::new()
            } else {
                value.try_to_string()?
            };
            Ok(Value::varchar(disabled_file_systems(&text, global, session)?))
        }
        // each key 64 hexadecimal digits, kept in lower case and once
        "trusted_extension_keys" => {
            let mut keys = std::collections::BTreeSet::new();
            for item in list_items(&value) {
                let text = item.try_to_string()?;
                let key = text.trim().to_ascii_lowercase();
                if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "trusted_extension_keys: \"{text}\" is not an ed25519 public key, which is 64 hexadecimal digits"
                        ),
                    ));
                }
                keys.insert(key);
            }
            Ok(varchar_list(keys))
        }
        // a folder PintailDB writes to, which a client locked out of the files may not choose
        "remote_block_cache_directory" => {
            check_external_access_enabled(name, global, session)?;
            Ok(value)
        }
        "allowed_directories" | "allowed_paths" => {
            check_external_access_enabled(name, global, session)?;
            let mut items = std::collections::BTreeSet::new();
            for item in list_items(&value) {
                let mut path = sanitize_allowed_path(&item.try_to_string()?);
                if name == "allowed_directories" {
                    if path.is_empty() {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "Cannot provide an empty string for allowed_directory",
                        ));
                    }
                    if !path.ends_with('/') {
                        path.push('/');
                    }
                }
                items.insert(path);
            }
            Ok(varchar_list(items))
        }
        _ => Ok(value),
    }
}

/// Stores `value` as the global value of `name`, as it is: for the settings whose value lives
/// elsewhere and is read from there (`GetSetting`), such as the logging settings.
pub fn store_global(name: &str, value: Value, global: &mut SettingValues) {
    if let Some((index, _)) = find_setting(name) {
        global.0.insert(index, value);
    }
}

/// The current value of a setting: the session's, else the database's, else the default.
/// `current_setting`.
pub fn get_setting(name: &str, global: &SettingValues, session: &SettingValues) -> Result<Value> {
    if find_setting(name).is_none() {
        if let Some((_, option)) = find_extension_option(name, global) {
            let value = lookup_setting(name, global, session).map(|(value, _)| value);
            return Ok(value.unwrap_or_else(|| Value::null(option.ty.clone())));
        }
        return Err(unrecognized(name));
    }
    let value = current_value(name, global, session).unwrap_or_else(Value::sql_null);
    // `ForceVariantShredding::GetSetting`: no type set is the name of the invalid type
    if matches!(
        find_setting(name).map(|(_, setting)| setting.name),
        Some("debug_force_variant_shredding")
    ) && (value.is_null() || value.try_to_string().is_ok_and(|text| text.is_empty()))
    {
        return Ok(Value::varchar("INVALID"));
    }
    Ok(value)
}

pub fn current_value(name: &str, global: &SettingValues, session: &SettingValues) -> Option<Value> {
    let Some((index, setting)) = find_setting(name) else {
        return lookup_setting(name, global, session).map(|(value, _)| value);
    };
    session
        .0
        .get(&index)
        .or_else(|| global.0.get(&index))
        .cloned()
        .or_else(|| database_default(index, setting, global))
}

/// `PintailDBSettingsInit`: every setting with its current value, each alias as a row of its
/// own, sorted by name.
pub fn list_settings(global: &SettingValues, session: &SettingValues) -> Vec<SettingRow> {
    let mut rows = Vec::new();
    for (index, setting) in SETTINGS.iter().chain(&EXTENSION_SETTINGS).enumerate() {
        let extension = index >= SETTINGS.len();
        let mut scope = if extension || setting.scope != SettingScope::LocalOnly {
            "GLOBAL"
        } else {
            "LOCAL"
        };
        let value = if let Some(value) = session.0.get(&index) {
            scope = "LOCAL";
            Some(value.clone())
        } else if let Some(value) = global.0.get(&index) {
            scope = "GLOBAL";
            Some(value.clone())
        } else {
            database_default(index, setting, global)
        };
        let row = SettingRow {
            name: Cow::Borrowed(setting.name),
            value,
            description: Cow::Borrowed(setting.description),
            input_type: Cow::Borrowed(setting.input_type),
            scope,
            aliases: setting.aliases,
            is_debug: setting.is_debug,
            is_deprecated: setting.is_deprecated,
        };
        for alias in setting.aliases {
            rows.push(SettingRow {
                name: Cow::Borrowed(alias),
                aliases: &[],
                ..row.clone()
            });
        }
        rows.push(row);
    }
    // `config.GetExtensionSettings()`: the options registered at run time, global unless the session set one
    for option in &global.1 {
        let (value, scope) = match lookup_setting(&option.name, global, session) {
            Some((value, SettingLookupScope::Local)) => (Some(value), "LOCAL"),
            Some((value, SettingLookupScope::Global)) => (Some(value), "GLOBAL"),
            None => (None, "GLOBAL"),
        };
        rows.push(SettingRow {
            name: Cow::Owned(option.name.clone()),
            value,
            description: Cow::Owned(option.description.clone()),
            input_type: Cow::Owned(option.ty.to_string()),
            scope,
            aliases: &[],
            is_debug: false,
            is_deprecated: false,
        });
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows
}

/// `StandardVectorSizeSetting::SetGlobal` and `ResetGlobal`: what the build fixed can't be set.
fn read_only(name: &str) -> Result<()> {
    if name == "standard_vector_size" {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "standard_vector_size is a read-only setting determined at compile time",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_is_found_by_every_name() {
        // the first one with the name, as going through all of them finds it
        let first = |name: &str| {
            let is_named = |s: &SettingDefinition| s.name == name || s.aliases.contains(&name);
            all_settings().position(is_named)
        };
        let mut names = 0;
        for setting in all_settings() {
            for name in std::iter::once(setting.name).chain(setting.aliases.iter().copied()) {
                let mixed = name[..1].to_uppercase() + &name[1..];
                for written in [name, &name.to_uppercase(), &mixed] {
                    let (index, found) = find_setting(written).unwrap_or_else(|| panic!("{written}"));
                    assert_eq!(Some(index), first(name), "{written}");
                    assert!(std::ptr::eq(found, all_settings().nth(index).unwrap()), "{written}");
                }
                names += 1;
            }
        }
        assert!(names > all_settings().count());
        for unknown in ["", "no_such_setting", "threads "] {
            assert!(find_setting(unknown).is_none(), "{unknown}");
        }
        // which one was meant is still found by going through all of them
        let error = unrecognized("max_memry");
        assert!(error.message.contains("max_memory"), "{}", error.message);
    }

    #[test]
    fn list_settings_rows() {
        let (mut global, mut session) = (SettingValues::default(), SettingValues::default());
        let rows = list_settings(&global, &session);
        assert!(rows.windows(2).all(|w| w[0].name <= w[1].name));
        // an alias is a row of its own, without aliases
        let alias = rows.iter().find(|r| r.name == "null_order").unwrap();
        assert!(alias.aliases.is_empty());
        let row = rows.iter().find(|r| r.name == "default_null_order").unwrap();
        assert_eq!(row.aliases, &["null_order"]);
        assert_eq!(row.value, Some(Value::varchar("NULLS_LAST")));
        assert!(!row.description.is_empty());
        set_variable(
            "default_null_order",
            SetScope::Session,
            &Value::varchar("first"),
            &mut global,
            &mut session,
        )
        .unwrap();
        let rows = list_settings(&global, &session);
        let row = rows.iter().find(|r| r.name == "default_null_order").unwrap();
        assert_eq!(
            (row.scope, row.value.clone()),
            ("LOCAL", Some(Value::varchar("NULLS_FIRST")))
        );
        // VARCHAR[] settings can be stored; allowed directories are kept sanitized, ending in `/`
        set_variable(
            "extension_directories",
            SetScope::Automatic,
            &Value::list(LogicalType::VARCHAR, vec![Value::varchar("/tmp")]).unwrap(),
            &mut global,
            &mut session,
        )
        .unwrap();
        set_variable(
            "allowed_directories",
            SetScope::Automatic,
            &Value::list(LogicalType::VARCHAR, vec![Value::varchar("/tmp/a/../b")]).unwrap(),
            &mut global,
            &mut session,
        )
        .unwrap();
        let access = |g: &SettingValues, s: &SettingValues| file_access(g, s);
        assert_eq!(access(&global, &session), None);
        set_variable(
            "enable_external_access",
            SetScope::Automatic,
            &Value::boolean(false),
            &mut global,
            &mut session,
        )
        .unwrap();
        let policy = access(&global, &session).unwrap();
        assert!(policy.can_access("/tmp/b/x.csv", false));
        assert!(policy.can_access("/tmp/b", true));
        assert!(!policy.can_access("/tmp/b/../c.csv", false));
        assert!(!policy.can_access("/tmp/bc.csv", false));
        let err = set_variable(
            "enable_external_access",
            SetScope::Automatic,
            &Value::boolean(true),
            &mut global,
            &mut session,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Cannot enable external access"), "{err}");
        let err = reset_variable("allowed_directories", SetScope::Automatic, &mut global, &mut session).unwrap_err();
        assert!(err.to_string().contains("enable_external_access is disabled"), "{err}");
    }

    #[test]
    fn extension_options() {
        let (mut global, mut session) = (SettingValues::default(), SettingValues::default());
        let option = |name: &str, default_scope| ExtensionOption {
            name: name.into(),
            description: "an option".into(),
            ty: LogicalType::INTEGER,
            default_value: Value::integer(42),
            default_scope,
            on_set: None,
        };
        add_extension_option(option("my_option", SetScope::Session), &mut global).unwrap();
        assert!(add_extension_option(option("MY_OPTION", SetScope::Global), &mut global).is_err());
        add_extension_option(option("my_global", SetScope::Global), &mut global).unwrap();
        // the default is the global value
        assert_eq!(
            lookup_setting("my_option", &global, &session),
            Some((Value::integer(42), SettingLookupScope::Global))
        );
        // SET without a scope uses the option's default scope; the value is cast to its type
        set_variable(
            "my_option",
            SetScope::Automatic,
            &Value::varchar("7"),
            &mut global,
            &mut session,
        )
        .unwrap();
        set_variable(
            "my_global",
            SetScope::Automatic,
            &Value::bigint(8),
            &mut global,
            &mut session,
        )
        .unwrap();
        assert_eq!(
            lookup_setting("my_option", &global, &session),
            Some((Value::integer(7), SettingLookupScope::Local))
        );
        assert_eq!(get_setting("my_global", &global, &session).unwrap(), Value::integer(8));
        let rows = list_settings(&global, &session);
        let row = rows.iter().find(|r| r.name == "my_option").unwrap();
        assert_eq!((row.scope, &*row.input_type), ("LOCAL", "INTEGER"));
        let err = set_variable(
            "my_option",
            SetScope::Automatic,
            &Value::varchar("x"),
            &mut global,
            &mut session,
        );
        assert!(err.is_err());
        // RESET puts the default back, in the session or globally
        reset_variable("my_option", SetScope::Automatic, &mut global, &mut session).unwrap();
        reset_variable("my_global", SetScope::Automatic, &mut global, &mut session).unwrap();
        assert_eq!(current_value("my_option", &global, &session), Some(Value::integer(42)));
        assert_eq!(current_value("my_global", &global, &session), Some(Value::integer(42)));
    }

    #[test]
    fn set_and_reset() {
        let (mut global, mut session) = (SettingValues::default(), SettingValues::default());
        let current = |g: &SettingValues, s: &SettingValues| current_value("default_null_order", g, s).unwrap();
        assert_eq!(current(&global, &session), Value::varchar("NULLS_LAST"));
        set_variable(
            "null_order",
            SetScope::Automatic,
            &Value::varchar("postgres"),
            &mut global,
            &mut session,
        )
        .unwrap();
        assert_eq!(
            current(&global, &session),
            Value::varchar("NULLS_LAST_ON_ASC_FIRST_ON_DESC")
        );
        set_variable(
            "default_null_order",
            SetScope::Session,
            &Value::varchar("first"),
            &mut global,
            &mut session,
        )
        .unwrap();
        assert_eq!(current(&global, &session), Value::varchar("NULLS_FIRST"));
        reset_variable("default_null_order", SetScope::Session, &mut global, &mut session).unwrap();
        assert_eq!(
            current(&global, &session),
            Value::varchar("NULLS_LAST_ON_ASC_FIRST_ON_DESC")
        );
        // threads is a global-only setting of type BIGINT
        set_variable(
            "threads",
            SetScope::Automatic,
            &Value::integer(4),
            &mut global,
            &mut session,
        )
        .unwrap();
        let err = set_variable(
            "threads",
            SetScope::Local,
            &Value::integer(4),
            &mut global,
            &mut session,
        )
        .unwrap_err();
        // a setting of its own implementation lacks `set_local` (`PhysicalSet::SetVariable`)
        assert!(
            err.to_string().contains("option threads cannot be set locally"),
            "{err}"
        );
        let err = set_variable(
            "thread",
            SetScope::Automatic,
            &Value::integer(4),
            &mut global,
            &mut session,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Catalog Error: unrecognized configuration parameter thread\n\nDid you mean: \"threads\""),
            "{err}"
        );
        // a result-changing setting that is not implemented
        let err = set_variable(
            "legacy_disable_null_type",
            SetScope::Automatic,
            &Value::boolean(true),
            &mut global,
            &mut session,
        )
        .unwrap_err();
        assert!(err.to_string().contains("is not yet ported"), "{err}");
        set_variable(
            "integer_division",
            SetScope::Automatic,
            &Value::boolean(false),
            &mut global,
            &mut session,
        )
        .unwrap();
    }
}
