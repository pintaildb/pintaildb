#!/bin/sh
# Writes log_changes_NAME.db and its log, which ../log_changes.rs reads, with a version of the C++ baseline.
#
#   crates/pintaildb/tests/fixtures/log_changes.sh v156 /path/to/v1.5.6/shell
#   crates/pintaildb/tests/fixtures/log_changes.sh v201 /path/to/v2.0.1/shell -no-agent
set -eu
cd "$(dirname "$0")"
file=log_changes_$1.db
shift
rm -f "$file" "$file.wal"
{
  echo "ATTACH '$file' AS d (BLOCK_SIZE 16384); USE d;"
  echo "PRAGMA disable_checkpoint_on_shutdown; SET wal_autocheckpoint = '1TB';"
  cat log_changes.sql
  # nested schemas came with v2.0.0
  if [ "$file" = log_changes_v201.db ]; then
    echo "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE TABLE a.b.t (i INTEGER); INSERT INTO a.b.t VALUES (1);"
    echo "ALTER TABLE a.b.t ADD COLUMN j INTEGER DEFAULT 5; COMMENT ON TABLE a.b.t IS 'in a nested schema';"
  fi
} | "$@" -init /dev/null -batch -bail
