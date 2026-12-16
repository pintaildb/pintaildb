#!/bin/sh
# Writes crates/pintaildb-capi/include/pintaildb.h from the crate with cbindgen (cargo install cbindgen).
# cbindgen expands the crate's macros, which needs a nightly toolchain (rustup toolchain install nightly).
# With --check, fails if the header in the repository is not what cbindgen writes.
set -eu
cd "$(dirname "$0")/../crates/pintaildb-capi"
out=include/pintaildb.h
if [ "${1:-}" = "--check" ]; then
    tmp=$(mktemp)
    trap 'rm -f "$tmp"' EXIT
    RUSTUP_TOOLCHAIN=nightly cbindgen --quiet --config cbindgen.toml --output "$tmp"
    if ! diff -u "$out" "$tmp"; then
        echo "crates/pintaildb-capi/$out is out of date: run tools/make_capi_header.sh" >&2
        exit 1
    fi
else
    RUSTUP_TOOLCHAIN=nightly cbindgen --quiet --config cbindgen.toml --output "$out"
fi
