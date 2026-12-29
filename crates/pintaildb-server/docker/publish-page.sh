#!/usr/bin/env bash
# Puts an image's page on Docker Hub: a short description from below and a DOCKERHUB.md as the overview. The image is
# the server's (server, the default) or the shell's (cli).
#
#   crates/pintaildb-server/docker/publish-page.sh --check [server|cli]                only checks Docker Hub's limits
#   crates/pintaildb-server/docker/publish-page.sh pintaildb/pintaildb-server          publishes the server's page
#   crates/pintaildb-server/docker/publish-page.sh pintaildb/pintaildb-cli cli         publishes the shell's page
#
# Publishing needs DOCKERHUB_USERNAME and DOCKERHUB_TOKEN in the environment; the token must have the scope
# "Read, Write, Delete", as Docker Hub lets no smaller one change a page. .github/workflows/dockerhub-page.yml runs this.
set -euo pipefail

target=${1:?usage: publish-page.sh --check|<namespace>/<image> [server|cli]}
kind=${2:-server}
case $kind in
    server)
        short='Fast analytical SQL database: Postgres protocol, a notebook in the browser, TLS and backups'
        page=$(dirname "$0")/DOCKERHUB.md ;;
    cli)
        short='The PintailDB shell: fast analytical SQL on CSV, Parquet, JSON and database files'
        page=$(dirname "$0")/../../pintaildb-cli/docker/DOCKERHUB.md ;;
    *)
        echo "Docker Hub page: the image is server or cli, not $kind" >&2
        exit 1 ;;
esac
api=${DOCKERHUB_API:-https://hub.docker.com/v2}

fail() {
    echo "Docker Hub page: $*" >&2
    exit 1
}

# Docker Hub's limits, in bytes
[ "$(printf %s "$short" | wc -c)" -le 100 ] || fail "the short description is over 100 bytes"
[ -s "$page" ] || fail "$page is missing or empty"
[ "$(wc -c < "$page")" -le 25000 ] || fail "$page is over 25000 bytes"
# the page stands on another site, where a link relative to the repository leads nowhere
if grep -nE '\]\(' "$page" | grep -vE '\]\((https://|#)'; then
    fail "the links above are not https:// addresses"
fi
# the page shows the default configuration, which must be the image's
[ "$kind" != server ] || [[ "$(<"$page")" == *"$(<"$(dirname "$0")/default.toml")"* ]] \
    || fail "$page does not show default.toml as it is"
if [ "$target" = --check ]; then
    echo "Docker Hub page: ok"
    exit 0
fi

: "${DOCKERHUB_USERNAME:?}" "${DOCKERHUB_TOKEN:?}"
answer=$(mktemp)
trap 'rm -f "$answer"' EXIT

# the secrets go through jq's environment and curl's standard input, so no process list shows them
status=$(jq -n '{identifier: env.DOCKERHUB_USERNAME, secret: env.DOCKERHUB_TOKEN}' \
    | curl -sS -o "$answer" -w '%{http_code}' -H 'Content-Type: application/json' --data-binary @- "$api/auth/token")
[ "$status" = 200 ] || fail "logging in answered $status"
token=$(jq -r '.access_token // empty' "$answer")
[ -n "$token" ] || fail "logging in gave no token"

status=$(jq -n --arg short "$short" --rawfile page "$page" '{description: $short, full_description: $page}' \
    | curl -sS -o "$answer" -w '%{http_code}' -X PATCH -H 'Content-Type: application/json' \
        -H @<(printf 'Authorization: Bearer %s\n' "$token") --data-binary @- "$api/repositories/$target/")
case "$status" in
    200) echo "Docker Hub page: published https://hub.docker.com/r/$target" ;;
    401 | 403) fail "changing the page answered $status: DOCKERHUB_TOKEN needs the scope \"Read, Write, Delete\"" ;;
    *) fail "changing the page answered $status: $(head -c 500 "$answer")" ;;
esac
