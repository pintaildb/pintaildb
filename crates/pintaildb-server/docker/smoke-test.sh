#!/usr/bin/env bash
# Smoke test of a pintaildb-server image: checks what it says without a configuration, starts a container without TLS,
# waits until it is ready, checks that the notebook serves its web app (not the page that says how to build it), logs in
# to it and runs a query.
#
#   crates/pintaildb-server/docker/smoke-test.sh pintaildb-server
#
# The release runs it on each platform's image before pushing it to Docker Hub.
set -euo pipefail

image=${1:?usage: smoke-test.sh <image>}
name=pintaildb-smoke-$$
work=$(mktemp -d)
cleanup() {
    docker rm -f "$name" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT

# without a configuration the image says how to make one, also where Docker made a folder of a missing file
mkdir "$work/folder"
for mount in "" "$work/folder:/etc/pintaildb/pintaildb-server.toml:ro"; do
    if help=$(docker run --rm ${mount:+-v "$mount"} "$image" 2>&1); then
        echo "smoke test failed: the image started without a configuration" >&2
        exit 1
    fi
    if ! grep -q 'hash-password alice' <<<"$help" || { [ -n "$mount" ] && ! grep -q 'is a folder' <<<"$help"; }; then
        echo "smoke test failed: without a configuration the image said: $help" >&2
        exit 1
    fi
done
echo "without a configuration: says how to make one"

users=$(echo 'smoke-password' | docker run --rm -i "$image" hash-password smoke --database smoke)
# linux/amd64 has a second build, for x86-64-v3, which the entry point runs where the processor has it: the plain one
# must run too
if docker run --rm --entrypoint test "$image" -x /usr/local/lib/pintaildb/pintaildb-server-x86-64-v3; then
    echo 'smoke-password' | docker run --rm -i -e PINTAILDB_X86_64_V3=0 "$image" hash-password smoke --database smoke >/dev/null
    echo "the plain x86-64 build runs too"
fi
cat > "$work/pintaildb-server.toml" <<TOML
listen = "0.0.0.0:5432"
plaintext = true
data_dir = "/var/lib/pintaildb"

[http]
listen = "0.0.0.0:9187"

[notebook]
listen = "0.0.0.0:8766"
dir = "/var/lib/pintaildb/notebooks"

$users
TOML
# the container's user (uid 10001) reads it
chmod 644 "$work/pintaildb-server.toml"

docker run -d --name "$name" \
    -p 127.0.0.1::8766 -p 127.0.0.1::9187 \
    -v "$work/pintaildb-server.toml:/etc/pintaildb/pintaildb-server.toml:ro" \
    "$image" >/dev/null
notebook="http://$(docker port "$name" 8766/tcp | head -n1)"
http="http://$(docker port "$name" 9187/tcp | head -n1)"

fail() {
    echo "smoke test failed: $*" >&2
    docker logs "$name" >&2 || true
    exit 1
}

for _ in $(seq 60); do
    curl -fsS "$http/readyz" >/dev/null 2>&1 && break
    sleep 1
done
curl -fsS "$http/readyz" >/dev/null || fail "the server never became ready"
echo "ready: $http/readyz"

page=$(curl -fsS "$notebook/index.html") || fail "the notebook served no page"
if grep -q 'built without the web app' <<<"$page"; then
    fail "the image has the notebook's fallback page, not its web app"
fi
grep -q '/assets/' <<<"$page" || fail "the notebook's page loads no assets"
echo "notebook: the web app is in the image"

status=$(curl -sS -o /dev/null -w '%{http_code}' -c "$work/cookies" \
    --data-urlencode user=smoke --data-urlencode password=smoke-password "$notebook/login")
[ "$status" = 303 ] || fail "logging in to the notebook answered $status, not 303"
# the answer is an Arrow IPC stream, in which the string stands as it is
curl -fsS -b "$work/cookies" -H 'content-type: application/json' \
    -d "{\"sql\": \"SELECT 'smoke-' || (40 + 2) AS answer\"}" "$notebook/api/run" \
    | grep -aq 'smoke-42' || fail "the notebook's query gave no smoke-42"
echo "notebook: logged in and ran a query"

docker exec "$name" pintaildb-server healthcheck --config /etc/pintaildb/pintaildb-server.toml \
    || fail "the image's healthcheck failed"
echo "healthcheck: ok"
