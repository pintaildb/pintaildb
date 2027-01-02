#!/usr/bin/env bash
# The checks of .github/workflows/ci.yml, run on this machine: run it before pushing main, so that a push starts CI only
# when CI should pass. It runs every step even when one fails, and ends with a list of what failed.
#
# Usage: tools/ci_local.sh [--baseline DIR] [--miri] [--no-corpus] [--no-notebook]
#   --baseline DIR  the DuckDB checkout whose test/ the corpus runs (default ../duckdb-pinned); it should be at
#                   DUCKDB_BASELINE of ci.yml
#   --miri          also run Miri on pintaildb-common, as CI does (an hour or more)
#   --no-corpus     skip the sqllogictest corpus and the parser corpus (about 15 minutes)
#   --no-notebook   skip the notebook's end-to-end tests in a browser
#
# The notebook's end-to-end tests run in a browser: Playwright's Chromium (npx playwright install chromium).
# Differences from CI: cargo test uses --no-fail-fast, so one failing test binary does not hide the others.
set -u
cd "$(dirname "$0")/.."

baseline=../duckdb-pinned
miri=0
corpus=1
notebook=1
while [ $# -gt 0 ]; do
    case "$1" in
        --baseline) baseline="$2"; shift 2 ;;
        --miri) miri=1; shift ;;
        --no-corpus) corpus=0; shift ;;
        --no-notebook) notebook=0; shift ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

out=target/ci-local
mkdir -p "$out"
failed=()
step() {
    local name="$1"; shift
    local log="$out/$name.log"
    local start=$SECONDS
    printf '%-14s ' "$name"
    if "$@" >"$log" 2>&1; then
        echo "ok ($((SECONDS - start)) s)"
    else
        echo "FAILED ($((SECONDS - start)) s), see $log"
        failed+=("$name")
    fi
}

want=$(sed -n 's/^  DUCKDB_BASELINE: *//p' .github/workflows/ci.yml)
have=$(git -C "$baseline" rev-parse HEAD 2>/dev/null || echo none)
if [ "$corpus" = 1 ] && [ "$have" != "$want" ]; then
    echo "warning: $baseline is at $have, CI runs the corpus of $want" >&2
fi

# lint
step fmt cargo fmt --all -- --check
step clippy cargo clippy -j 4 --workspace --all-targets \
    --features sqllogictest/reference-api,benchmark/reference-api -- -D warnings
# capi-header
step capi-header tools/make_capi_header.sh --check
# test: without debug info, as in CI
step test env CARGO_PROFILE_DEV_DEBUG=0 cargo test -j 4 --workspace --no-fail-fast
# sqllogictest
if [ "$corpus" = 1 ]; then
    step corpus sh -c "cargo build --release -p sqllogictest && target/release/sqllogictest -j 2 \
        --baseline-root '$baseline' --allow-failures --isolate --timeout 60 \
        --known-passing tools/sqllogictest/known_passing.txt --status-out '$out/STATUS.md'"
    step slow-files sh -c "target/release/sqllogictest -j 2 --baseline-root '$baseline' --isolate \
        --known-passing tools/sqllogictest/known_passing_slow.txt \
        \$(grep -v '^#' tools/sqllogictest/known_passing_slow.txt)"
    step parser-corpus cargo run --release -q -p pintaildb-parser --example corpus -- "$baseline" \
        --min-parse 99.9 --min-transform 99.99 --min-reject 88
fi
step doccheck sh -c "cargo build --release -p pintaildb-cli && python3 tools/doccheck.py --pintail target/release/pintaildb"
# notebook-e2e
if [ "$notebook" = 1 ]; then
    step notebook-e2e sh -c "cd crates/pintaildb-notebook/web && npm ci --ignore-scripts && npm run check && npm run build \
        && cargo build -p pintaildb-notebook && npm run e2e"
fi
# miri
if [ "$miri" = 1 ]; then
    step miri env MIRIFLAGS=-Zmiri-disable-isolation cargo +nightly miri test -p pintaildb-common
fi

if [ ${#failed[@]} -gt 0 ]; then
    echo "failed: ${failed[*]}"
    if [ -f "$out/test.log" ]; then
        grep -E '^test .* FAILED$|^error: test failed' "$out/test.log" | head -20
    fi
    exit 1
fi
echo "all passed"
