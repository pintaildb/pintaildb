#!/usr/bin/env bash
# Smoke test of a pintaildb-cli image: runs queries from the command line and from a pipe, keeps a database in a mounted
# folder, and starts the notebook and checks that it serves its web app.
#
#   crates/pintaildb-cli/docker/smoke-test.sh pintaildb-cli
#
# The release runs it on each platform's image before pushing it to Docker Hub.
set -euo pipefail

image=${1:?usage: smoke-test.sh <image>}
name=pintaildb-cli-smoke-$$
work=$(mktemp -d)
cleanup() {
    docker rm -f "$name" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT

fail() {
    echo "smoke test failed: $*" >&2
    exit 1
}

result=$(docker run --rm "$image" -csv -c 'SELECT 40 + 2 AS answer')
grep -qx 42 <<<"$result" || fail "-c gave: $result"
result=$(echo 'SELECT 40 + 2 AS answer;' | docker run --rm -i "$image" -csv)
grep -qx 42 <<<"$result" || fail "a piped statement gave: $result"
echo "queries: ok"

# a database in a mounted folder, written as the caller's user and read by a second container
as=(--user "$(id -u):$(id -g)" -v "$work:/data")
docker run --rm "${as[@]}" "$image" shop.db -c "CREATE TABLE t AS SELECT 'kept-42' AS v"
[ -f "$work/shop.db" ] || fail "no database file in the mounted folder"
result=$(docker run --rm "${as[@]}" "$image" -csv shop.db -c 'SELECT v FROM t')
grep -qx kept-42 <<<"$result" || fail "the database gave: $result"
echo "a mounted folder: ok"

# the image's own user can write to /data when nothing is mounted
docker run --rm "$image" own.db -c 'CREATE TABLE t (i INTEGER)' || fail "the image's user cannot write to /data"

# linux/amd64 has a second build, for x86-64-v3, which the entry point runs where the processor has it: the plain one
# must run too
if docker run --rm --entrypoint test "$image" -x /usr/local/lib/pintaildb/pintaildb-x86-64-v3; then
    docker run --rm -e PINTAILDB_X86_64_V3=0 "$image" -c 'SELECT 1' >/dev/null
    echo "the plain x86-64 build runs too"
fi

docker run -d --name "$name" -p 127.0.0.1::8765 "$image" notebook --listen 0.0.0.0 --no-browser >/dev/null
notebook="http://$(docker port "$name" 8765/tcp | head -n1)"
for _ in $(seq 60); do
    page=$(curl -fsS "$notebook/index.html" 2>/dev/null) && break
    sleep 0.5
done
if [ -z "${page:-}" ]; then
    docker logs "$name" >&2
    fail "the notebook served no page"
fi
if grep -q 'built without the web app' <<<"$page"; then
    fail "the image has the notebook's fallback page, not its web app"
fi
grep -q '/assets/' <<<"$page" || fail "the notebook's page loads no assets"
grep -q 'token=' <<<"$(docker logs "$name" 2>&1)" || fail "the log shows no link to the notebook"
# `docker stop` reaches it, rather than kills it after its wait
docker stop -t 30 "$name" >/dev/null
code=$(docker inspect -f '{{.State.ExitCode}}' "$name")
[ "$code" != 137 ] || fail "the notebook did not stop on docker stop"
echo "notebook: ok"
