#!/usr/bin/env bash
# One part of `cargo test --workspace`, for the jobs of .github/workflows/ci.yml that share the tests between them:
#
#   tools/test_part.sh units         the unit tests of libraries and programs, the examples (built only), the doc tests
#   tools/test_part.sh 2/3           the second of three parts of the test programs (`tests/*.rs` of every package)
#   tools/test_part.sh 2/3 --list    their names, without running them
#
# `units` and all the parts together run what `cargo test --workspace` runs. A part builds only its own test programs.
# They are dealt out in the order of their names, so a new one gets a part by itself.
set -euo pipefail

part="${1:?units, or a part such as 2/3}"

if [ "$part" = units ]; then
    status=0
    cargo test --workspace --no-fail-fast --lib --bins || status=$?
    cargo build --workspace --examples || status=$?
    cargo test --workspace --no-fail-fast --doc || status=$?
    exit $status
fi

if ! [[ "$part" =~ ^([1-9][0-9]*)/([1-9][0-9]*)$ ]] || ((BASH_REMATCH[1] > BASH_REMATCH[2])); then
    echo "not a part: $part" >&2
    exit 2
fi
number="${BASH_REMATCH[1]}"
parts="${BASH_REMATCH[2]}"

# two packages can have a test program of the same name: --test takes both
names=$(cargo metadata --no-deps --format-version 1 |
    jq -r '[.packages[].targets[] | select(.kind == ["test"] and .test) | .name] | unique | .[]' |
    awk -v number="$number" -v parts="$parts" '(NR - 1) % parts == number - 1')
if [ -z "$names" ]; then
    echo "no test programs in part $part" >&2
    exit 1
fi
if [ "${2:-}" = --list ]; then
    echo "$names"
    exit
fi

arguments=()
for name in $names; do
    arguments+=(--test "$name")
done
cargo test --workspace --no-fail-fast "${arguments[@]}"
