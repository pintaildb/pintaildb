#!/bin/zsh
# The object-storage check of PintailDB against a real S3 (docs/OBJECT_STORAGE_DESIGN.md §5, phase 4g): MinIO, in
# Docker. C++ baseline writes a database file and Parquet files locally; they go into a bucket; then it checks that:
#   - the pintaildb shell reads the Parquet files from s3:// (one, and a glob) with C++'s results on the local files;
#   - the pintaildb shell ATTACHes C++'s database file from s3://, read-only, with C++'s results;
#   - a COPY TO s3:// of more than 5 MiB (a multipart upload) is there whole: C++ reads the object back;
#   - pintaildb-server serves the remote database of [[databases]] read-only with the keys of [s3] (a credentials
#     file of mode 600), over Postgres (psql): C++'s results, an INSERT refused, and /metrics counting its remote
#     bytes and requests;
#   - with C++'s httpfs installed (`INSTALL httpfs` done beforehand), C++ reads the bucket too.
#
#   tools/s3_acceptance/run.sh [minio binary or docker image]
#
# MinIO publishes no images any more (its releases are source only), so the default is a binary built from a release
# tag, at $MINIO or ~/.local/share/pintail-acceptance/bin/minio:
#   git clone --depth 1 --branch RELEASE.2025-10-15T17-29-55Z https://github.com/minio/minio <dir>
#   (cd <dir> && go build -trimpath -o ~/.local/share/pintail-acceptance/bin/minio .)
# An argument that is not a file is a docker image already there: the script pulls nothing (docker run --pull
# never). C++'s httpfs is only used if it is installed. Needs psql, curl (for --aws-sigv4) and nc, and the C++
# shell at $PINTAILDB (default ../cpp-baseline-build/release/pintaildb). It builds pintaildb and pintaildb-server in
# $CARGO_TARGET_DIR or target/ (release), works in a temporary directory, and stops MinIO at the end.
set -eu
here=${0:a:h}
root=${here:h:h}
minio=${1:-${MINIO:-$HOME/.local/share/pintail-acceptance/bin/minio}}
target=${CARGO_TARGET_DIR:-$root/target}
pintaildb=${PINTAILDB:-$root/../cpp-baseline-build/release/duckdb}
s3_port=19000
pg_port=15443
http_port=19187
key=pintail-acceptance
secret=pintail-acceptance-secret
work=$(mktemp -d)
container=pintail-s3-$$

(cd $root && cargo build --offline -q --release -p pintaildb-cli -p pintaildb-server)
pintail=$target/release/pintaildb

server=
minio_pid=
if [[ -f $minio ]]; then
	MINIO_ROOT_USER=$key MINIO_ROOT_PASSWORD=$secret $minio server $work/minio-data --quiet \
		--address 127.0.0.1:$s3_port --console-address 127.0.0.1:$((s3_port + 1)) > $work/minio.log 2>&1 &
	minio_pid=$!
else
	docker run -d --pull never --name $container -p 127.0.0.1:$s3_port:9000 \
		-e MINIO_ROOT_USER=$key -e MINIO_ROOT_PASSWORD=$secret $minio server /data > /dev/null
fi
cleanup() { # `if`, not `[[ ]] &&`: under set -e a false test would end the function there
	if [[ -n $server ]]; then
		kill $server 2>/dev/null || true
		wait $server 2>/dev/null || true
	fi
	if [[ -n $minio_pid ]]; then
		kill $minio_pid 2>/dev/null || true
		wait $minio_pid 2>/dev/null || true
	else
		docker rm -f $container > /dev/null 2>&1 || true
	fi
	rm -rf $work
}
trap cleanup EXIT
for _ in {1..100}; do
	curl -sf http://127.0.0.1:$s3_port/minio/health/ready > /dev/null && break
	sleep 0.2
done
curl -sf http://127.0.0.1:$s3_port/minio/health/ready > /dev/null ||
	{ [[ -n $minio_pid ]] && tail -20 $work/minio.log || docker logs $container | tail -20; exit 1; }

s3() { # method, path (bucket/key), then curl's arguments
	local method=$1 object=$2 # not `path`, which zsh ties to $PATH
	shift 2
	curl -sf --aws-sigv4 "aws:amz:us-east-1:s3" --user $key:$secret -X $method "$@" http://127.0.0.1:$s3_port/$object
}
s3 PUT bucket > /dev/null

# C++ writes the files
mkdir -p $work/local/parts
$pintaildb -no-agent $work/local/cpp.pintaildb -c "
	CREATE TABLE orders AS SELECT range AS id, range % 97 AS customer, ((range * 7) % 1000 * 0.1)::DECIMAL(9, 1) AS amount,
		DATE '2020-01-01' + (range % 1500)::INTEGER AS day, 'order ' || range AS note FROM range(2000000);
	CREATE VIEW totals AS SELECT customer, sum(amount) AS total, count(*) AS n FROM orders GROUP BY customer;
	COPY orders TO '$work/local/orders.parquet' (ROW_GROUP_SIZE 100000);
	COPY (SELECT * FROM orders WHERE id < 300000) TO '$work/local/parts/a.parquet';
	COPY (SELECT * FROM orders WHERE id >= 300000 AND id < 500000) TO '$work/local/parts/b.parquet';
	CHECKPOINT;"
for file in cpp.pintaildb orders.parquet parts/a.parquet parts/b.parquet; do
	s3 PUT bucket/$file -T $work/local/$file > /dev/null
done

secret_sql="CREATE SECRET s (TYPE s3, KEY_ID '$key', SECRET '$secret', REGION 'us-east-1', \
ENDPOINT '127.0.0.1:$s3_port', USE_SSL false, URL_STYLE 'path');"
cpp() { $pintaildb -no-agent -csv -noheader -c "$1"; } # agent mode (AI_AGENT set) prints no CSV
pt() { $pintail -csv -noheader -c "$secret_sql $1"; } # CREATE SECRET prints nothing, as in C++'s shell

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
same() { # the outputs of two commands are the same, and not empty
	local a b
	a=$(eval "$1") || { echo "failed: $1"; return 1; }
	b=$(eval "$2") || { echo "failed: $2"; return 1; }
	[[ -n $a && $a == "$b" ]] || { print -r -- "$a"; print -r -- "--- is not ---"; print -r -- "$b"; return 1; }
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

totals="SELECT customer, sum(amount), count(*), min(day), max(note) FROM orders GROUP BY customer ORDER BY customer"
check "shell: Parquet from s3:// as C++ reads it locally" same \
	"cpp \"${totals//orders/'$work/local/orders.parquet'}\"" "pt \"${totals//orders/'s3://bucket/orders.parquet'}\""
check "shell: a glob of s3:// Parquet files" same \
	"cpp \"SELECT count(*), sum(id) FROM '$work/local/parts/*.parquet'\"" \
	"pt \"SELECT count(*), sum(id) FROM 's3://bucket/parts/*.parquet'\""
check "shell: ATTACH of C++'s database from s3://" same \
	"cpp \"ATTACH '$work/local/cpp.pintaildb' AS c (READ_ONLY); SELECT * FROM c.totals ORDER BY customer\"" \
	"pt \"ATTACH 's3://bucket/cpp.pintaildb' AS c; SELECT * FROM c.totals ORDER BY customer\""
check "shell: the attached database is read-only" refused "read-only" \
	$pintail -c "$secret_sql ATTACH 's3://bucket/cpp.pintaildb' AS c; INSERT INTO c.orders SELECT * FROM c.orders LIMIT 1"
copy_out() { # COPY TO s3:// of more than 5 MiB, fetched, as C++ reads the Parquet file it came from
	pt "COPY (SELECT * FROM 's3://bucket/orders.parquet') TO 's3://bucket/out/orders.csv'" > /dev/null
	s3 GET bucket/out/orders.csv -o $work/orders.csv
	(($(stat -f %z $work/orders.csv) > 5242880)) || { echo "only $(stat -f %z $work/orders.csv) bytes"; return 1; }
	same "cpp \"SELECT count(*), sum(id), sum(amount) FROM '$work/local/orders.parquet'\"" \
		"cpp \"SELECT count(*), sum(id), sum(amount::DECIMAL(9, 1)) FROM '$work/orders.csv'\""
}
check "shell: COPY TO s3:// of more than 5 MiB (multipart), read back by C++" copy_out

# the server: the database of the bucket, with the keys of a file of its own
print -r -- "access_key_id = \"$key\"
secret_access_key = \"$secret\"" > $work/s3-credentials.toml
chmod 600 $work/s3-credentials.toml
salted=$(echo "pw" | $target/release/pintaildb-server hash-password alice --database sales)
cat > $work/server.toml <<TOML
listen = "127.0.0.1:$pg_port"
plaintext = true
[http]
listen = "127.0.0.1:$http_port"
[[databases]]
name = "sales"
path = "s3://bucket/cpp.pintaildb"
read_only = true
[s3]
region = "us-east-1"
endpoint = "127.0.0.1:$s3_port"
url_style = "path"
use_ssl = false
credentials_file = "$work/s3-credentials.toml"
$salted
TOML
$target/release/pintaildb-server serve -c $work/server.toml 2> $work/server.log &
server=$!
for _ in {1..100}; do nc -z 127.0.0.1 $pg_port 2>/dev/null && break; sleep 0.1; done
psql_sales() { PGPASSWORD=pw psql "host=127.0.0.1 port=$pg_port user=alice dbname=sales sslmode=disable" -X -At -F , -c "$1"; }
check "server: the remote database over Postgres, as C++ reads it" same \
	"cpp \"ATTACH '$work/local/cpp.pintaildb' AS c (READ_ONLY); SELECT * FROM c.totals ORDER BY customer\"" \
	"psql_sales \"SELECT * FROM totals ORDER BY customer\""
check "server: the remote database takes no writes" refused "read-only" psql_sales "INSERT INTO orders SELECT * FROM orders LIMIT 1"
metrics_counted() {
	curl -sf http://127.0.0.1:$http_port/metrics > $work/metrics
	grep -E '^pintaildb_remote_bytes_total\{database="sales",direction="read"\} [1-9]' $work/metrics
	grep -E '^pintaildb_remote_requests_total\{database="sales",outcome="ok"\} [1-9]' $work/metrics
}
check "server: /metrics counts the remote bytes and requests" metrics_counted

if [[ $(cpp "SELECT installed FROM pintaildb_extensions() WHERE extension_name = 'httpfs'") == true ]]; then
	check "C++ (httpfs) reads what PintailDB wrote to the bucket" same \
		"cpp \"SELECT count(*), sum(id) FROM '$work/orders.csv'\"" \
		"cpp \"LOAD httpfs; $secret_sql SELECT count(*), sum(id) FROM 's3://bucket/out/orders.csv'\""
else
	print "skip C++ reading the bucket: its httpfs is not installed"
fi

if ((failures)); then
	print "$failures failed; the server's log:"
	tail -20 $work/server.log
	exit 1
fi
print "all passed"
