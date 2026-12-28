"""The manual's settings page (docs/manual/src/config/settings.md), written from pintaildb_settings().

Usage: python3 tools/settings_page.py --pintail target/release/pintaildb [--out PATH]

Every setting the shell has gets a row: its name (and aliases), type, default, scope and description. The
settings are grouped by the map below; a setting the map does not name goes under "Other settings". A
default that depends on the machine (threads, memory, paths) is written as a note, from MACHINE_DEFAULTS,
not as the value of the machine that ran the script. The shell runs in an empty folder with an empty HOME,
so nothing the user has set changes the defaults.
"""
import argparse
import json
import os
import pathlib
import re
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / 'docs' / 'manual' / 'src' / 'config' / 'settings.md'

# settings left off the page: debugging aids for the engine's own tests
EXCLUDED = {'debug_checkpoint_scan_sleep_ms'}

# defaults that depend on the machine or the database, as the page states them
MACHINE_DEFAULTS = {
    'threads': 'the number of CPU cores',
    'gpu': '`auto` on Macs with Apple silicon, `off` elsewhere',
    'max_memory': '80% of the machine\'s memory',
    'http_client_pool_capacity': 'the number of CPU cores',
    'temp_directory': 'the database file\'s path with `.tmp` added; `.tmp` for a database in memory',
    'max_temp_directory_size': 'no limit (shown as "90% of available disk space")',
    'remote_block_cache_max_size': '10 GB (shown as "9.3 GiB")',
    'secret_directory': '`~/.pintaildb/stored_secrets`',
    'http_proxy': 'the `HTTP_PROXY` environment variable',
    'home_directory': 'the `HOME` environment variable',
    'pintaildb_api': 'the interface that opened the database',
}

# (title, sentence, names or name patterns); a setting goes in the first group that names it
GROUPS = [
    ('Memory, threads and temporary files',
     'How much memory and how many threads PintailDB uses, and where it spills. '
     'See [Memory, threads and temporary files](resources.md).',
     ['threads', 'external_threads', 'async_threads', 'max_memory', 'operator_memory_limit', 'temp_directory',
      'max_temp_directory_size', 'temp_file_encryption', 'pin_threads', 'allocator_*', 'enable_block_allocator',
      'scheduler_process_partial', 'max_streaming_buffer_size', 'preserve_insertion_order', 'read_ahead_depth']),
    ('Database files and transactions',
     'How database files are written, checkpointed and compressed. See [Database files](../storage/file.md) '
     'and [Compression](../storage/compression.md).',
     ['access_mode', 'checkpoint_*', 'wal_*', 'auto_checkpoint_skip_wal_threshold', 'default_block_size',
      'force_compression', 'disabled_compression_methods', 'fsync_mode', 'storage_*', 'enable_optimistic_write',
      'enable_fsst_vectors', 'initial_column_segment_size', 'max_vacuum_tasks', 'write_buffer_*',
      'zstd_min_string_length', 'variant_minimum_shredding_size', 'geometry_minimum_shredding_size',
      'standard_vector_size', 'immediate_transaction_mode', '*transaction_invalidation_policy',
      'disable_database_invalidation']),
    ('Files, Parquet and Arrow',
     'Reading and writing files. See [Parquet](../data/parquet.md) and [COPY](../data/copy.md).',
     ['binary_as_string', 'parquet_*', 'disable_parquet_prefetching', 'prefetch_all_parquet_files',
      'enable_geoparquet_conversion', 'ignore_unknown_crs', 'file_search_path', 'partitioned_write_*', 'arrow_*',
      '*external_file_cache*', 'cache_local_files']),
    ('HTTP and remote files',
     'Reading files over HTTP and from object storage. See [Remote files and secrets](../data/remote.md).',
     ['http_*', 'custom_user_agent', 'enable_http_metadata_cache', 'redact_http_logs', 'disabled_filesystems',
      'remote_block_cache_*']),
    ('Extensions',
     'Installing and loading extensions.',
     ['*extension*', 'autoinstall_*', 'autoload_*', 'active_grammar_extensions', 'default_grammar_extensions']),
    ('Security, secrets and access',
     'What the database may read and change.',
     ['enable_external_access', 'allowed_*', 'lock_configuration', '*secret*', 'password', 'username',
      'home_directory']),
    ('Query behaviour',
     'How SQL is read and evaluated.',
     ['default_order', 'default_null_order', 'default_collation', 'integer_division', 'ieee_floating_point_ops',
      'order_by_non_integer_literal', 'preserve_identifier_case', 'search_path', 'schema', 'current_dialect',
      'dialect_compatibility_mode', 'scalar_subquery_error_on_multiple_rows', 'disable_timestamptz_casts',
      'max_execution_time', 'max_expression_depth', 'pivot_limit', 'match_recognize_max_states', 'show_behavior',
      'errors_as_json', 'warnings_as_errors', 'catalog_error_max_schemas', 'enable_macro_dependencies',
      'enable_view_dependencies']),
    ('Optimizer and joins',
     'The query optimizer and the choice of join and scan methods.',
     ['enable_optimizer', 'disabled_optimizers', 'explain_output', '*_join*', 'index_scan_*',
      'late_materialization_max_rows', 'perfect_ht_threshold', 'ordered_aggregate_threshold', 'gpu',
      'pivot_filter_threshold', 'dynamic_or_filter_threshold', 'scalar_aggregate_merge_threshold']),
    ('Profiling, progress and logging',
     'Profiling output, the progress bar and the log.',
     ['enable_profiling', 'profil*', 'tracked_metrics', 'enable_progress_bar*', 'progress_bar_time', '*log*',
      'pintaildb_api']),
]
OTHER = ('Other settings', '', [])


def query(pintail, sql):
    folder = tempfile.mkdtemp(prefix='settings-page-')
    env = dict(os.environ, HOME=folder, NO_COLOR='1')
    env.pop('HTTP_PROXY', None)
    r = subprocess.run([pintail, '-jsonlines', '-c', sql], capture_output=True, text=True, check=True,
                       cwd=folder, env=env)
    return [json.loads(line) for line in r.stdout.splitlines() if line.strip()]


def matches(name, pattern):
    return re.fullmatch(pattern.replace('*', '.*'), name) is not None


def group_of(name):
    for i, (_, _, patterns) in enumerate(GROUPS):
        if any(matches(name, p) for p in patterns):
            return i
    return len(GROUPS)


def cell(text):
    text = ' '.join(str(text).split())
    return text.replace('\\', '\\\\').replace('|', '\\|').replace('<', '&lt;').replace('>', '&gt;')


def default(row):
    if row['name'] in MACHINE_DEFAULTS:
        return MACHINE_DEFAULTS[row['name']]
    value = row['value']
    if value is None:
        return 'not set'
    if value == '':
        return 'empty'
    return f'`{cell(value)}`'


def main():
    ap = argparse.ArgumentParser(prog='settings_page.py')
    ap.add_argument('--pintail', required=True)
    ap.add_argument('--out', default=str(OUT))
    args = ap.parse_args()
    rows = query(os.path.abspath(args.pintail),
                 'SELECT name, value, description, input_type, scope, aliases '
                 'FROM pintaildb_settings() ORDER BY name')
    by_name = {r['name']: r for r in rows}
    # an alias has a row of its own; it is listed with the setting it names instead
    aliases = {a for r in rows for a in r['aliases'] or [] if a in by_name and a != r['name']}
    groups = [[] for _ in range(len(GROUPS) + 1)]
    for r in rows:
        if r['name'] in aliases or r['name'] in EXCLUDED:
            continue
        groups[group_of(r['name'])].append(r)

    out = ['# Settings', '',
           'Settings change how PintailDB works: how much memory and how many threads it uses, how it reads files, '
           'how it orders NULLs, and more. This page lists every setting, grouped by what it is about.', '',
           '## Reading and changing settings', '',
           '`SET name = value` changes a setting, `RESET name` sets it back to its default. The Scope column says '
           'where a plain `SET` applies: GLOBAL settings apply to the whole database (every connection), LOCAL '
           'settings to the current connection only. `SET GLOBAL name = value` and `SET SESSION name = value` '
           '(and `RESET GLOBAL name`, `RESET SESSION name`) choose the scope. Many settings take either; some '
           'take only one, such as `threads` (GLOBAL only) or `enable_profiling` (SESSION only), and the error '
           'says so: `option threads cannot be set locally`. `SET name TO value` is the same as `=`.', '',
           '```sql,no-run',
           "SET threads = 4;",
           "SET memory_limit = '2GB';",
           "SET SESSION default_null_order = 'nulls_first';",
           "RESET threads;",
           '```', '',
           '`current_setting(\'name\')` returns the value of one setting, and the table function '
           '`pintaildb_settings()` lists them all, with their value, description, type and scope. '
           '`SELECT * FROM pintaildb_settings() WHERE name LIKE \'%memory%\'` finds the ones about memory. '
           'The statements are described in [Other statements](../sql/other.md).', '',
           'Setting names are not case sensitive. In the tables below, "Default" is the value a new database starts '
           'with; where it depends on the machine, the table says how. Names after a comma are aliases: other '
           'names for the same setting.', '']
    if EXCLUDED:
        out += ['Left out: ' + ', '.join(f'`{n}`' for n in sorted(EXCLUDED)) +
                ', which only the engine\'s own tests use.', '']
    for (title, sentence, _), members in zip(GROUPS + [OTHER], groups):
        if not members:
            continue
        out += [f'## {title}', '']
        if sentence:
            out += [sentence, '']
        out += ['| Name | Type | Default | Scope | Description |', '|---|---|---|---|---|']
        for r in members:
            names = [r['name']] + [a for a in r['aliases'] or [] if a != r['name']]
            name = ', '.join(f'`{n}`' for n in names)
            description = cell(r['description']) if r['description'] else '—'
            out.append(f'| {name} | {cell(r["input_type"])} | {default(r)} | {r["scope"] or ""} | {description} |')
        out.append('')
    pathlib.Path(args.out).write_text('\n'.join(out), encoding='utf-8')
    print(f'wrote {args.out}: {sum(len(g) for g in groups)} settings')


if __name__ == '__main__':
    main()
