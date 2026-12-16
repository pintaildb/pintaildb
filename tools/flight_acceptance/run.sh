#!/bin/zsh
# The phase 2 acceptance check of pintaildb-server (docs/PINTAILDB_SERVER_DESIGN.md §11), with real Flight SQL clients:
# the ADBC Flight SQL driver (arrow-go) and pyarrow.flight (Arrow C++), over TLS, against a server that compresses
# its results with Zstd. check.py says what it checks.
#
#   tools/flight_acceptance/run.sh <python with pyarrow and adbc-driver-flightsql> [TPC-H scale factor, default 0.1]
#
# Needs release builds of pintaildb and pintaildb-server (cargo build --release -p pintaildb-cli -p pintaildb-server) in
# $CARGO_TARGET_DIR or target/, and nc. It works in a temporary directory, with the test certificates of
# crates/pintaildb-server/tests/tls; nothing outside that directory is written.
set -eu
here=${0:a:h}
root=${here:h:h}
python=$1
sf=${2:-0.1}
bin=${CARGO_TARGET_DIR:-$root/target}/release
port=54419
tls=$root/crates/pintaildb-server/tests/tls
password=accept-pw
work=$(mktemp -d)
mkdir -p $work/data $work/answers

# the database, and the CLI's answers to Q1-Q22 on its own copy, as Parquet
$bin/pintaildb $work/data/tpch.db -c "CALL dbgen(sf = $sf)"
cp $work/data/tpch.db $work/cli.db
for i in {1..22}; do
	query=$($bin/pintaildb -list -noheader $work/cli.db -c "SELECT query FROM tpch_queries() WHERE query_nr = $i")
	query=${query%;*}
	$bin/pintaildb $work/cli.db -c "COPY ($query) TO '$work/answers/q$(printf %02d $i).parquet' (FORMAT parquet)"
done

{
	cat <<TOML
listen = "127.0.0.1:$((port + 1))"
data_dir = "$work/data"
plaintext = false
[tls]
cert = "$tls/server.crt"
key = "$tls/server.key"
[flight]
listen = "127.0.0.1:$port"
compression = "zstd"
TOML
	echo $password | $bin/pintaildb-server hash-password alice --database tpch
} > $work/server.toml
$bin/pintaildb-server serve -c $work/server.toml 2> $work/server.log &
server=$!
trap 'kill $server 2>/dev/null; wait $server 2>/dev/null; rm -rf $work' EXIT
for _ in {1..100}; do nc -z 127.0.0.1 $port 2>/dev/null && break; sleep 0.1; done

$python $here/check.py localhost:$port alice $password $tls/ca.crt $work/answers $work/server.log
