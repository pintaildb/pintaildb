#!/usr/bin/env bash
# Runs the azure extension's sqllogictest files against Azurite (Azure Storage's emulator), as the extension's CI
# does: its test data uploaded to the `testing-private` and `testing-public` containers, and the environment of
# its scripts/env_azurite.
#
# Usage: tools/azurite/run.sh <azure extension checkout> [test file ...]
#   The checkout is the azure extension's repository at the commit duckdb/.github/config/extensions/azure.cmake
#   pins (it has test/sql and data/). Azurite must already listen on 127.0.0.1:28000, for example:
#     npm install --prefix <dir> azurite
#     <dir>/node_modules/.bin/azurite-blob --blobHost 127.0.0.1 --blobPort 28000 --location <dir>/data \
#       --skipApiVersionCheck --loose
#   With no test file, every file the extension tests locally (those that need no real Azure account).
set -euo pipefail

checkout=$(cd "$1" && pwd)
shift
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

python3 -I "$here/setup.py" "$checkout/data"

export AZURE_STORAGE_ACCOUNT=devstoreaccount1
export AZURE_STORAGE_CONNECTION_STRING="DefaultEndpointsProtocol=http;AccountName=devstoreaccount1;AccountKey=Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==;BlobEndpoint=http://127.0.0.1:28000/devstoreaccount1;"
export AZ_DATA_DIR=testing-private
export AZ_TEMP_DIR="writes/pintail/$(date -u +%Y%m%dT%H%M%SZ)-$$"
export AZ_STORAGE_ACCOUNT=devstoreaccount1

if [ $# -eq 0 ]; then
    set -- test/sql/azure.test test/sql/azure_secret.test test/sql/azure_glob.test test/sql/azure_writes.test \
        test/sql/azure_etag.test test/sql/azure_vfs_ops.test test/sql/http.test
fi

cd "$root"
exec cargo run --offline -q -p sqllogictest --bin sqllogictest -- --baseline-root "$checkout" \
    -j 2 --continue-on-failure --verbose "$@"
