#!/bin/zsh
# The token-login check of pintaildb-server against a real OIDC provider (docs/PINTAILDB_SERVER_DESIGN.md §11, phase 3):
# Keycloak, in Docker, over HTTPS. It makes a realm with a client `pintail` (password grant, `aud` pintail, a
# hardcoded claim `pintaildb_databases` = "sales") and users carol (in [[users]], may open sales and hr) and dave (not
# in [[users]]: the claim lets him open sales only), then checks over Postgres (psql) and Flight SQL
# (tests/real_provider.rs) that:
#   - tokens log in, keys fetched from jwks_uri, carol to both databases, dave to sales only;
#   - a token of another user, and a token with a changed signature, are refused;
#   - a token of a key the provider made after the server fetched its keys logs in (the server fetches them again);
#   - a Postgres session ends at its first statement after its token expires;
#   - with postgres_auth = "oauthbearer", psql 18 logs in with oauth_issuer and oauth_client_id: libpq runs
#     Keycloak's device flow, whose code this script enters and approves in Keycloak's own pages, with curl;
#   - the audit log has the logins.
#
#   tools/oidc_acceptance/run.sh [keycloak image, default quay.io/keycloak/keycloak:25.0.5]
#
# The image must be there already: the script pulls nothing (docker run --pull never). Needs docker, psql, curl and
# jq, and builds pintaildb-server and the test in $CARGO_TARGET_DIR or target/ (debug). It works in a temporary
# directory with the test certificates of crates/pintaildb-server/tests/tls, and removes the container at the end.
set -eu
here=${0:a:h}
root=${here:h:h}
image=${1:-quay.io/keycloak/keycloak:25.0.5}
target=${CARGO_TARGET_DIR:-$root/target}
tls=$root/crates/pintaildb-server/tests/tls
kc_port=18443
pg_port=15433
flight_port=15434
issuer=https://localhost:$kc_port/realms/pintail
work=$(mktemp -d)
container=pintail-oidc-$$
mkdir -p $work/data

(cd $root && cargo build --offline -q -p pintaildb-server && cargo test --offline -q -p pintaildb-server --test real_provider --no-run 2>/dev/null)

docker run -d --pull never --name $container -p 127.0.0.1:$kc_port:8443 -v $tls:/tls:ro \
	-e KEYCLOAK_ADMIN=admin -e KEYCLOAK_ADMIN_PASSWORD=admin $image start-dev \
	--https-certificate-file=/tls/server.crt --https-certificate-key-file=/tls/server.key > /dev/null
server=
oauth_server=
cleanup() {
	[[ -n $server ]] && { kill $server 2>/dev/null || true; wait $server 2>/dev/null || true; }
	[[ -n $oauth_server ]] && { kill $oauth_server 2>/dev/null || true; wait $oauth_server 2>/dev/null || true; }
	docker rm -f $container > /dev/null 2>&1 || true
	rm -rf $work
}
trap cleanup EXIT
for _ in {1..120}; do
	curl -sf --cacert $tls/ca.crt https://localhost:$kc_port/realms/master > /dev/null && break
	sleep 1
done
curl -sf --cacert $tls/ca.crt https://localhost:$kc_port/realms/master > /dev/null || { docker logs $container | tail -20; exit 1; }

kc() { docker exec $container /opt/keycloak/bin/kcadm.sh "$@"; }
kc config credentials --server http://localhost:8080 --realm master --user admin --password admin 2>/dev/null
kc create realms -s realm=pintail -s enabled=true -s accessTokenLifespan=120 2>/dev/null
kc create clients -r pintail -s clientId=pintail -s publicClient=true -s directAccessGrantsEnabled=true \
	-s standardFlowEnabled=false -s 'attributes."oauth2.device.authorization.grant.enabled"=true' 2>/dev/null
client_id=$(kc get clients -r pintail -q clientId=pintail --fields id --format csv --noquotes)
kc create clients/$client_id/protocol-mappers/models -r pintail -s name=audience -s protocol=openid-connect \
	-s protocolMapper=oidc-audience-mapper -s 'config."included.custom.audience"=pintail' \
	-s 'config."access.token.claim"=true' 2>/dev/null
kc create clients/$client_id/protocol-mappers/models -r pintail -s name=databases -s protocol=openid-connect \
	-s protocolMapper=oidc-hardcoded-claim-mapper -s 'config."claim.name"=pintaildb_databases' \
	-s 'config."claim.value"=sales' -s 'config."jsonType.label"=String' -s 'config."access.token.claim"=true' 2>/dev/null
for user in carol dave; do
	kc create users -r pintail -s username=$user -s enabled=true -s email=$user@example.com -s emailVerified=true \
		-s firstName=$user -s lastName=Test 2>/dev/null
	kc set-password -r pintail --username $user --new-password pw-$user 2>/dev/null
done

token() {
	curl -sf --cacert $tls/ca.crt https://localhost:$kc_port/realms/pintail/protocol/openid-connect/token \
		-d grant_type=password -d client_id=pintail -d username=$1 -d password=pw-$1 | jq -r .access_token
}
# the key id of a token: its header's kid
kid() { echo ${1%%.*} | tr '_-' '/+' | jq -Rr '@base64d | fromjson | .kid'; }

cat > $work/server.toml <<TOML
listen = "127.0.0.1:$pg_port"
data_dir = "$work/data"
[tls]
cert = "$tls/server.crt"
key = "$tls/server.key"
[flight]
listen = "127.0.0.1:$flight_port"
[audit]
path = "$work/audit.jsonl"
statements = "none"
[oidc]
issuer = "$issuer"
audience = "pintail"
jwks_uri = "$issuer/protocol/openid-connect/certs"
jwks_ca_path = "$tls/ca.crt"
user_claim = "preferred_username"
leeway_secs = 0
databases_claim = "pintaildb_databases"
[[users]]
name = "carol"
databases = ["sales", "hr"]
TOML
$target/debug/pintaildb-server serve -c $work/server.toml 2> $work/server.log &
server=$!
for _ in {1..100}; do nc -z 127.0.0.1 $pg_port 2>/dev/null && break; sleep 0.1; done
# the first fetch of the keys
for _ in {1..50}; do grep -q "fetched" $work/server.log && break; sleep 0.1; done

failures=0
check() { # name, then a command that must succeed
	local name=$1
	shift
	if "$@" > $work/out 2>&1; then
		print "ok   $name"
	else
		print "FAIL $name"
		sed 's/^/     /' $work/out
		failures=$((failures + 1))
	fi
}
psql_as() { # user, token, database, sql
	PGPASSWORD=$2 psql "host=localhost port=$pg_port user=$1 dbname=$3 sslmode=verify-full sslrootcert=$tls/ca.crt" \
		-X -At -c "$4"
}
refused() { # what the error must say, then the command
	local want=$1
	shift
	if "$@" > $work/refused 2>&1; then
		echo "not refused"
		return 1
	fi
	grep -q "$want" $work/refused || { cat $work/refused; return 1; }
}

carol=$(token carol)
dave=$(token dave)
check "postgres: carol's token opens sales" psql_as carol $carol sales "SELECT 1"
check "postgres: carol's token opens hr" psql_as carol $carol hr "SELECT 1"
check "postgres: dave (claim) opens sales" psql_as dave $dave sales "SELECT 1"
check "postgres: dave (claim) may not open hr" refused "permission denied" psql_as dave $dave hr "SELECT 1"
check "postgres: carol's token does not log in dave" refused "token authentication failed" psql_as dave $carol sales "SELECT 1"
forged=${carol%.*}.$( [[ ${carol##*.} == A* ]] && echo B || echo A )${${carol##*.}:1}
check "postgres: a changed signature is refused" refused "signature" psql_as carol $forged sales "SELECT 1"
check "flight: tokens of carol and dave, and a changed signature" \
	env PINTAILDB_FLIGHT=localhost:$flight_port PINTAILDB_CA=$tls/ca.crt LISTED_TOKEN=$carol CLAIMED_TOKEN=$dave \
	cargo test --offline -q --manifest-path $root/Cargo.toml -p pintaildb-server --test real_provider -- --ignored

# a new key, which the provider signs with from now on (a higher priority)
realm_id=$(kc get realms/pintail --fields id --format csv --noquotes)
kc create components -r pintail -s name=rotated -s providerId=rsa-generated -s providerType=org.keycloak.keys.KeyProvider \
	-s parentId=$realm_id -s 'config.priority=["500"]' -s 'config.keySize=["2048"]' 2>/dev/null
rotated=$(token carol)
check "the new token is signed with another key" test "$(kid $carol)" != "$(kid $rotated)"
check "postgres: a token of the new key logs in" psql_as carol $rotated sales "SELECT 1"

# OAUTHBEARER: a second server takes token logins as PostgreSQL 18's oauth method does, and psql gets its token
# with the device flow; the user's part of it (open the page, log in) is done here with curl
oauth_port=15435
sed -e "s/127.0.0.1:$pg_port/127.0.0.1:$oauth_port/" -e "s/127.0.0.1:$flight_port/127.0.0.1:$((flight_port + 2))/" \
	-e "s|$work/data|$work/data2|" -e "s|$work/audit.jsonl|$work/audit2.jsonl|" $work/server.toml > $work/oauth.toml
sed -i '' -e 's/^databases_claim = .*/&\
postgres_auth = "oauthbearer"\
scope = "openid"/' $work/oauth.toml
mkdir -p $work/data2
$target/debug/pintaildb-server serve -c $work/oauth.toml 2> $work/oauth.log &
oauth_server=$!
for _ in {1..100}; do nc -z 127.0.0.1 $oauth_port 2>/dev/null && break; sleep 0.1; done
for _ in {1..50}; do grep -q "JWKS fetched" $work/oauth.log && break; sleep 0.1; done
approve() { # the user's part of the device flow: the code psql shows, entered and logged in to as carol
	local code= jar=$work/cookies page action
	for _ in {1..100}; do
		code=$(grep -o 'enter the code: [A-Z0-9-]*' $work/psql-oauth.err 2>/dev/null | head -1 | sed 's/.*: //') || true
		[[ -n $code ]] && break
		sleep 0.1
	done
	[[ -n $code ]] || { echo "psql showed no code"; return 1; }
	form_action() { print -r -- $1 | grep -o 'action="[^"]*"' | head -1 | sed -e 's/^action="//' -e 's/"$//' -e 's/&amp;/\&/g' -e "s|^/|https://localhost:$kc_port/|"; }
	browse() { curl -sL --cacert $tls/ca.crt -c $jar -b $jar -w '\n%{http_code} %{url_effective}' "$@"; }
	page=$(browse "$issuer/device?user_code=$code")
	print -r -- "device page: ${page##*$'\n'}"
	if ! print -r -- $page | grep -q 'name="username"'; then # the code is asked for on a page of its own first
		action=$(form_action $page)
		print -r -- "code form: $action"
		page=$(browse --data-urlencode "device_user_code=$code" "$action")
		print -r -- "after the code: ${page##*$'\n'}"
	fi
	action=$(form_action $page)
	print -r -- "login form: $action"
	page=$(browse -d username=carol -d password=pw-carol "$action")
	print -r -- "after login: ${page##*$'\n'}"
	if print -r -- $page | grep -q 'name="accept"'; then # a consent page
		action=$(form_action $page)
		page=$(browse -d accept=Yes "$action")
		print -r -- "after consent: ${page##*$'\n'}"
	fi
	print -r -- $page | grep -o '<title>[^<]*</title>\|kc-page-title[^<]*<' | head -3
}
oauthbearer() {
	PGOAUTHDEBUG=UNSAFE PGOAUTHCAFILE=$tls/ca.crt psql \
		"host=localhost port=$oauth_port user=carol dbname=sales sslmode=verify-full sslrootcert=$tls/ca.crt oauth_issuer=$issuer oauth_client_id=pintail" \
		-X -At -c "SELECT 'oauth ' || current_database()" > $work/psql-oauth.out 2> $work/psql-oauth.err &
	local psql=$!
	# psql polls the provider until the code expires (10 min): a minute is plenty
	{ sleep 60; kill $psql 2>/dev/null; } &
	local watchdog=$!
	approve > $work/approve.log 2>&1 || true
	wait $psql
	local exit_code=$?
	kill $watchdog 2>/dev/null || true
	((exit_code == 0)) || { cat $work/approve.log; grep -v "^\[libcurl\]" $work/psql-oauth.err | tail -15; return 1; }
	grep -q '^oauth sales$' $work/psql-oauth.out || { cat $work/psql-oauth.out; grep -v "^\[libcurl\]" $work/psql-oauth.err | tail -15; return 1; }
}
check "postgres: psql 18 logs in with OAUTHBEARER and the device flow" oauthbearer
check "oauthbearer: the discovery round is no failed login" zsh -c "
	jq -e -s '[.[] | select(.event == \"login\" and .outcome == \"failed\")] | length == 0' $work/audit2.jsonl &&
	jq -e -s '[.[] | select(.event == \"login\" and .outcome == \"ok\" and .user == \"carol\")] | length == 1' $work/audit2.jsonl"
kill $oauth_server 2>/dev/null || true; wait $oauth_server 2>/dev/null || true; oauth_server=

# a session ends with its token: tokens of 15 s from now on
kc update realms/pintail -s accessTokenLifespan=15 2>/dev/null
short=$(token carol)
expiring() {
	{ echo "SELECT 'before';"; sleep 18; echo "SELECT 'after';"; } |
		PGPASSWORD=$short psql "host=localhost port=$pg_port user=carol dbname=sales sslmode=verify-full sslrootcert=$tls/ca.crt" -X -At 2>&1 |
		tee $work/expiring
	grep -q '^before$' $work/expiring && grep -q 'expired' $work/expiring && ! grep -q '^after$' $work/expiring
}
check "postgres: a session ends when its token expires" expiring

check "the audit log has the logins" zsh -c "
	jq -e -s '[.[] | select(.event == \"login\" and .outcome == \"ok\" and .user == \"dave\")] | length >= 2' $work/audit.jsonl &&
	jq -e -s '[.[] | select(.event == \"login\" and .outcome == \"failed\")] | length >= 3' $work/audit.jsonl &&
	jq -e -s '[.[] | select(.event == \"session closed\" and .ended == \"token expired\")] | length == 1' $work/audit.jsonl"

if ((failures > 0)); then
	print "\n$failures checks failed; the server's log:"
	tail -30 $work/server.log
	exit 1
fi
print "\nall checks passed"
