//! Test files of the C++ baseline that do not apply to PintailDB. They are reported as skipped, with the reason,
//! and left out of the pass rate. Only for PintailDB: the reference engine runs them.

/// Load the test extensions the C++ build makes (the extension files under `{BUILD_DIRECTORY}/test/extension`). PintailDB
/// has its own extension ABI, so those binaries cannot load; its own SDK has its own tests.
const CPP_TEST_EXTENSIONS: &[&str] = &[
    "test/extension/concurrent_load_extension.test",
    "test/extension/consistent_semicolon_extension_parse.test",
    "test/extension/explicit_extension_schema_testing.test",
    "test/extension/load_extension.test",
    "test/extension/load_extension_capi_v2.test",
    "test/extension/load_test_alias.test",
    "test/extension/loadable_parser_override.test",
    "test/extension/local_extension_coverage.test",
    "test/extension/reset_global_extension_option.test",
    "test/extension/test_add_grammar_extension.test",
    "test/extension/test_alias_point.test",
    "test/extension/test_custom_type_modifier_cast.test",
    "test/extension/test_extensible_filter.test",
    "test/extension/test_function_args_kwargs.test",
    "test/extension/test_function_named_args.test",
    "test/extension/test_loadable_dialect_extension.test",
    "test/extension/test_loadable_grammar_extension.test",
    "test/extension/test_loadable_grammar_extension_wrapped.test",
    "test/extension/test_loadable_optimizer.test",
    "test/extension/test_table_in_out_named_args.test",
    "test/extension/test_tags.test",
    "test/extension/volatile_aggregate.test",
    "test/extension/window_extension.test",
    "test/sql/extensions/aliasing.test",
    "test/sql/extensions/load_use_extension_one_query.test",
    "test/sql/extensions/quack_peeling.test",
];

/// Test the C++ baseline's `INSTALL`, extension directories and `CREATE EXTENSION REPOSITORY`. PintailDB's
/// extension system is its own (decided 2026-12-08); its repository is item 49e of `docs/REMAINING_WORK.md`.
const CPP_EXTENSION_REPOSITORIES: &[&str] = &[
    "test/extension/install_extension.test",
    "test/extension/install_extension_httpfs.test",
    "test/extension/install_httpfs_https_repository.test",
    "test/sql/extensions/allowed_directories_install.test",
    "test/sql/extensions/extension_repositories.test",
    "test/sql/extensions/extension_repositories_lock.test",
    "test/sql/extensions/extension_repository_not_autoloaded.test",
];

/// Expect an extension to be missing until it is autoloaded. PintailDB builds parquet, json, httpfs, tpch and the S3 and Azure secrets in.
const BUILT_IN_EXTENSIONS: &[&str] = &[
    "test/extension/autoloading_copy_function_target.test",
    "test/extension/autoloading_parquet_variant_type.test",
    "test/extension/wrong_function_type.test",
    // zstd, which comes with parquet, reads a `.zst` CSV the test expects to be refused
    "test/sql/copy/csv/zstd_crash.test",
    // tpch's dbgen, built in, runs where the test expects it to be missing
    "test/sql/error/extension_function_error.test",
    // the S3 and Azure secret types, which come with httpfs, aws and azure
    "test/sql/secrets/secret_autoloading_errors.test",
];

/// Why the test file `path` (relative to the baseline checkout) does not apply to PintailDB, if it does not.
pub fn reason(path: &str) -> Option<&'static str> {
    if CPP_TEST_EXTENSIONS.contains(&path) {
        Some("loads a test extension of the C++ build")
    } else if CPP_EXTENSION_REPOSITORIES.contains(&path) {
        Some("tests the C++ baseline's extension repositories")
    } else if BUILT_IN_EXTENSIONS.contains(&path) {
        Some("expects an extension PintailDB builds in to be missing")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_sorted_and_apart() {
        for list in [CPP_TEST_EXTENSIONS, CPP_EXTENSION_REPOSITORIES, BUILT_IN_EXTENSIONS] {
            assert!(list.windows(2).all(|w| w[0] < w[1]), "{list:?} is not sorted");
        }
        let all: Vec<_> = [CPP_TEST_EXTENSIONS, CPP_EXTENSION_REPOSITORIES, BUILT_IN_EXTENSIONS].concat();
        assert_eq!(all.len(), 39);
        assert!(all.iter().all(|p| reason(p).is_some()));
        assert_eq!(reason("test/sql/extensions/checked_load.test"), None);
    }
}
