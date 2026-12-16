#!/usr/bin/env bash
# Publishes the Python package `pintaildb` to PyPI by hand, with the files GitHub built and tested.
#
#   tools/publish_python.sh --dry-run    downloads and checks the files, uploads nothing
#   tools/publish_python.sh --test       uploads to TestPyPI
#   tools/publish_python.sh              uploads to PyPI, after asking
#
# The files are those of the latest successful run of the Python workflow (.github/workflows/python.yml) for a push to
# main, or of the run given with `--run ID`. The script stops if the code has changed since that run, or if a wheel is
# missing. uv asks for the user name (`__token__`) and the password (an API token of PyPI or TestPyPI), or takes the
# token from $UV_PUBLISH_TOKEN. After an upload that broke off, run it again: files already there are skipped.
#
# A `v*` tag publishes the same files without this script, once PyPI's trusted publisher is set up.
# Needs gh (logged in) and uv.
set -euo pipefail

repo=pintaildb/pintaildb
package=pintaildb
fail() { echo "publish_python: $*" >&2; exit 1; }

target=pypi run='' dry=false
while [ $# -gt 0 ]; do
	case $1 in
	--test) target=testpypi ;;
	--dry-run) dry=true ;;
	--run) [ $# -ge 2 ] || fail "--run needs the ID of a run"; run=$2; shift ;;
	-h | --help) sed -n '2,/^set /{/^set /d;s/^# \{0,1\}//;p;}' "$0"; exit ;;
	*) fail "unknown option $1 (see --help)" ;;
	esac
	shift
done
for tool in gh uv git; do command -v $tool >/dev/null || fail "$tool is not installed"; done
cd "$(dirname "$0")/.."

given=$run
if [ -z "$run" ]; then
	run=$(gh run list --repo $repo --workflow python.yml --branch main --event push --status success --limit 1 \
		--json databaseId --jq '.[0].databaseId // empty')
	[ -n "$run" ] || fail "the Python workflow has no successful run on main"
fi
read -r workflow event conclusion commit < <(gh run view "$run" --repo $repo \
	--json workflowName,event,conclusion,headSha --jq '[.workflowName, .event, (.conclusion | if . == "" then "unfinished" else . end), .headSha] | join(" ")') ||
	fail "no run $run in $repo"
[ "$workflow" = Python ] || fail "run $run is of the workflow $workflow, not Python"
[ "$event" != pull_request ] || fail "run $run is of a pull request, not of main"
[ "$conclusion" = success ] || fail "run $run did not succeed ($conclusion): https://github.com/$repo/actions/runs/$run
If GitHub only had no machine free for a job, run the failed jobs again: gh run rerun $run --repo $repo --failed"
git cat-file -e "$commit^{commit}" 2>/dev/null || git fetch --quiet origin
git cat-file -e "$commit^{commit}" 2>/dev/null || fail "commit $commit of run $run is not in this repository"

# what the workflow builds from; a commit that changes nothing else has no run of its own
if [ -z "$given" ] && ! git diff --quiet "$commit" -- crates Cargo.toml Cargo.lock; then
	fail "the code here is not what the latest successful run ($run, commit ${commit:0:8}) built.
Push it and wait for the Python workflow to pass (gh run list --repo $repo --workflow python.yml), or give the
older run on purpose with --run $run"
fi

version=$(git show "$commit:Cargo.toml" | sed -n 's/^version = "\(.*\)"$/\1/p' | head -1)
[ -n "$version" ] || fail "no version in Cargo.toml of $commit"

files=$(mktemp -d)
trap 'rm -rf "$files"' EXIT
echo "Downloading $package $version, run $run, commit ${commit:0:8}"
gh run download "$run" --repo $repo --dir "$files" --pattern 'wheel-*' --pattern sdist ||
	fail "could not download the files of run $run (GitHub deletes them after 90 days)"

# one file for each system, and the source
upload=()
for name in 'manylinux*_x86_64.whl' 'manylinux*_aarch64.whl' 'macosx_*_arm64.whl' 'macosx_*_x86_64.whl' 'win_amd64.whl' .tar.gz; do
	case $name in
	.tar.gz) pattern="$package-$version.tar.gz" ;;
	*) pattern="$package-$version-*-$name" ;;
	esac
	found=$(find "$files" -type f -name "$pattern")
	[ -n "$found" ] || fail "run $run has no $pattern"
	[ "$(echo "$found" | wc -l)" -eq 1 ] || fail "run $run has more than one $pattern"
	upload+=("$found")
done
for file in "${upload[@]}"; do echo "  $(du -h "$file" | cut -f1)  $(basename "$file")"; done

if $dry; then
	echo "Dry run: nothing was uploaded."
	exit
fi
if [ $target = testpypi ]; then
	uv publish --publish-url https://test.pypi.org/legacy/ --check-url https://test.pypi.org/simple/ "${upload[@]}"
	echo "Published: https://test.pypi.org/project/$package/$version/"
else
	echo "This publishes $package $version to PyPI for everyone. A file there can never be replaced."
	read -r -p "Type the version to go on: " answer
	[ "$answer" = "$version" ] || fail "nothing was uploaded"
	uv publish --check-url https://pypi.org/simple/ "${upload[@]}"
	echo "Published: https://pypi.org/project/$package/$version/"
fi
