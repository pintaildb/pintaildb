#!/usr/bin/env bash
# Copies the C++ baseline's PEG grammar into this crate. Run after moving the rust-port-baseline marker.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
pintaildb="${1:-$here/../../../cpp-baseline}"
cp "$pintaildb/src/include/duckdb/parser/peg/inlined_grammar.gram" "$here/grammar/inlined_grammar.gram"
cp "$pintaildb"/src/parser/peg/grammar/keywords/*.list "$here/grammar/keywords/"
echo "Synced grammar from $(git -C "$pintaildb" rev-parse --short=11 HEAD)"
