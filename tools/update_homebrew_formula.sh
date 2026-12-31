#!/usr/bin/env bash
# Moves the Homebrew formula (Formula/pintaildb.rb in github.com/pintaildb/homebrew-tap) to a release: its version, the
# archives' addresses and their checksums. The checksums come from standard input, a line `sha256:<digest> <file name>`
# for each file of the release:
#
#   gh release view v0.4.0 --json assets --jq '.assets[] | .digest + " " + .name' |
#       tools/update_homebrew_formula.sh v0.4.0 ../homebrew-tap/Formula/pintaildb.rb
#
# It changes nothing and fails if the formula has a newer version already, or if an archive has no checksum.
set -euo pipefail

usage="usage: update_homebrew_formula.sh TAG FORMULA < checksums"
tag=${1:?$usage}
formula=${2:?$usage}
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "$tag is not a release tag like v0.4.0" >&2; exit 1; }
version=${tag#v}

old=$(sed -nE 's/^  version "([0-9.]+)"$/\1/p' "$formula")
[ -n "$old" ] || { echo "$formula has no version" >&2; exit 1; }
if [ "$(printf '%s\n' "$old" "$version" | sort -V | tail -n 1)" != "$version" ]; then
    echo "the formula has $old already, which is newer than $version" >&2
    exit 1
fi

new=$(mktemp)
trap 'rm -f "$new"' EXIT
# the first input has the checksums, the second the formula, where each `sha256` line follows its `url` line
awk -v old="$old" -v version="$version" '
    function fail(message) { print message > "/dev/stderr"; failed = 1; exit 1 }
    BEGIN { gsub(/\./, "\\.", old) }
    FNR == NR { if ($1 ~ /^sha256:[0-9a-f]+$/ && length($1) == 71) sums[$2] = substr($1, 8); next }
    /^  version "/ { sub(/"[^"]*"/, "\"" version "\"") }
    /^ *url "/ {
        gsub("v" old, "v" version)
        file = $2
        gsub(/^.*\/|"/, "", file)
        if (!(file in sums)) fail("no checksum for " file)
    }
    /^ *sha256 "/ {
        if (file == "") fail("a sha256 line without a url line before it")
        sub(/"[^"]*"/, "\"" sums[file] "\"")
        file = ""
        archives++
    }
    { print }
    END { if (!failed && archives != 4) fail("expected 4 archives in the formula, found " archives + 0) }
' - "$formula" > "$new"
cat "$new" > "$formula"
