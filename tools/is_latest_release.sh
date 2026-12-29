#!/usr/bin/env bash
# Prints `true` if a release tag is the highest version there is, else `false`: a fix for an older release line (v0.2.6
# after v0.3.0) and a pre-release (v0.3.0-rc1) must not become `latest`. The tags come from standard input:
#
#   git ls-remote --tags origin 'v*' | tools/is_latest_release.sh v0.3.0
set -euo pipefail

tag=${1:?usage: git ls-remote --tags origin 'v*' | is_latest_release.sh TAG}
if ! [[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo false
    exit
fi
versions=$(sed -nE 's#^.*refs/tags/(v[0-9]+\.[0-9]+\.[0-9]+)$#\1#p')
# without the tag itself the list is not to be trusted, for example as it could not be read
grep -qxF "$tag" <<<"$versions" || { echo "$tag is not among the tags" >&2; exit 1; }
if [ "$(sort -V <<<"$versions" | tail -n 1)" = "$tag" ]; then echo true; else echo false; fi
