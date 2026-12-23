#!/usr/bin/env bash
# Smoke test of a pintaildb-server image: starts it with its default configuration, then with one of its own without TLS,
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
    docker volume rm "$name" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT

# Without a configuration: the default one, with a random password that the log shows once and the volume keeps, until
# PINTAILDB_PASSWORD sets another
default_run() {
    docker rm -f "$name" >/dev/null 2>&1 || true
    docker run -d --name "$name" -p 127.0.0.1::8766 -v "$name:/var/lib/pintaildb" "$@" "$image" >/dev/null
    for _ in $(seq 60); do
        docker exec "$name" pintaildb-server healthcheck --config /etc/pintaildb/pintaildb-server.toml \
            >/dev/null 2>&1 && return
        [ "$(docker inspect -f '{{.State.Running}}' "$name")" = true ] || break
        sleep 0.5
    done
    echo "smoke test failed: not ready with the default configuration" >&2
    docker logs "$name" >&2
    exit 1
}
# default_login <password> <status>
default_login() {
    status=$(curl -sS -o /dev/null -w '%{http_code}' -c "$work/default-cookies" --data-urlencode user=pintaildb --data-urlencode "password=$1" \
        "http://$(docker port "$name" 8766/tcp | head -n1)/login")
    if [ "$2" = in ] && [ "$status" != 303 ] || [ "$2" = out ] && [ "$status" = 303 ]; then
        echo "smoke test failed: the default user's login answered $status, expected to be $2" >&2
        exit 1
    fi
}
default_run
password=$(docker logs "$name" 2>&1 | sed -n 's/.*with the password \([0-9a-f]\{32\}\) .*/\1/p')
[ -n "$password" ] || { echo "smoke test failed: the log shows no password" >&2; exit 1; }
default_login "$password" in
# a new volume has a database, which the notebook opens without asking
curl -fsS -b "$work/default-cookies" -H 'content-type: application/json' \
    -d "{\"sql\": \"SELECT 'default-' || (40 + 2) AS answer\"}" "http://$(docker port "$name" 8766/tcp | head -n1)/api/run" \
    | grep -aq 'default-42' || { echo "smoke test failed: the default notebook ran no query" >&2; exit 1; }
default_login wrong out
default_run
if docker logs "$name" 2>&1 | grep -q "$password"; then
    echo "smoke test failed: the password is in the log again" >&2
    exit 1
fi
default_login "$password" in
default_run -e PINTAILDB_PASSWORD='a "new" $pass\word'
default_login 'a "new" $pass\word' in
default_login "$password" out
docker rm -f "$name" >/dev/null
echo "without a configuration: starts with the default one, and its passwords work"

# where Docker made a folder of a missing file, the image says so
mkdir "$work/folder"
if said=$(docker run --rm -v "$work/folder:/etc/pintaildb/pintaildb-server.toml:ro" "$image" 2>&1) \
    || ! grep -q 'is a folder' <<<"$said"; then
    echo "smoke test failed: with a folder as its configuration the image said: $said" >&2
    exit 1
fi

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
