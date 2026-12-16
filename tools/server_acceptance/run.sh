#!/bin/zsh
# The phase 1 acceptance check of pintaildb-server (docs/PINTAILDB_SERVER_DESIGN.md §11), on this machine:
#   1. psql over TLS (sslmode=verify-full) runs TPC-H Q1–Q22 and gets what the CLI gets, byte for byte;
#   2. Ctrl-C (SIGINT to psql) cancels a long query, and the session goes on;
#   3. 50 clients at once get the right results; their peak resident memory is reported next to memory_limit.
#
#   tools/server_acceptance/run.sh <TPC-H database file> <the C++ baseline checkout> [memory_limit, default 500MB]
#
# Needs release builds of pintaildb and pintaildb-server (cargo build --release -p pintaildb-cli -p pintaildb-server),
# psql, nc and python3. It works on copies of the database file in a temporary directory, with the test
# certificates of crates/pintaildb-server/tests/tls; nothing outside that directory is written.
set -eu
here=${0:a:h}
root=${here:h:h}
database=${1:a}
queries=${2:a}/extension/tpch/dbgen/queries
limit=${3:-500MB}
port=54399
http=59399
tls=$root/crates/pintaildb-server/tests/tls
work=$(mktemp -d)
export PGPASSWORD=accept-pw
connection="host=localhost port=$port user=alice dbname=tpch sslmode=verify-full sslrootcert=$tls/ca.crt"
mkdir -p $work/data $work/cli $work/psql
cp $database $work/data/tpch.db
cp $database $work/cli.db

# the CLI's answers, from its own copy of the file
for i in $(seq -w 1 22); do
	$root/target/release/pintaildb -list -noheader -separator '|' $work/cli.db < $queries/q$i.sql > $work/cli/q$i.txt
done

{
	cat <<EOF
listen = "127.0.0.1:$port"
data_dir = "$work/data"
plaintext = false
[tls]
cert = "$tls/server.crt"
key = "$tls/server.key"
[limits]
memory_limit = "$limit"
[http]
listen = "127.0.0.1:$http"
EOF
	echo $PGPASSWORD | $root/target/release/pintaildb-server hash-password alice --database tpch
} > $work/server.toml
$root/target/release/pintaildb-server serve -c $work/server.toml 2> $work/server.log &
server=$!
trap 'kill $server 2>/dev/null; wait $server 2>/dev/null; rm -rf $work' EXIT
for _ in {1..100}; do nc -z 127.0.0.1 $port 2>/dev/null && break; sleep 0.1; done

echo "1. TPC-H Q1–Q22 over TLS, against the CLI"
psql "$connection" -c '\conninfo' | grep -E "SSL (Connection|Protocol)"
same=0
for i in $(seq -w 1 22); do
	psql "$connection" -A -t -F'|' -f $queries/q$i.sql > $work/psql/q$i.txt 2>&1
	if cmp -s $work/cli/q$i.txt $work/psql/q$i.txt; then same=$((same + 1)); else echo "   q$i differs"; fi
done
echo "   $same of 22 identical"

echo "2. Ctrl-C"
python3 - "$connection" <<'EOF'
import signal, subprocess, sys, time
p = subprocess.Popen(["psql", sys.argv[1], "-c", "SELECT count(*) FROM range(1000000000000) t(i) WHERE i % 7 = 3"],
                     stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
time.sleep(2)
start = time.time()
p.send_signal(signal.SIGINT)
text, _ = p.communicate(timeout=60)
print(f"   psql ended {time.time() - start:.2f} s after SIGINT: {' / '.join(text.split(chr(10))[:2])}")
EOF
psql "$connection" -Atc "SELECT '   the session goes on: ' || count(*) || ' lineitem rows' FROM lineitem"

echo "3. 50 clients at once, memory_limit $limit"
python3 $here/clients.py $work $server 50 $queries $port $tls/ca.crt
curl -s http://127.0.0.1:$http/metrics | grep -E '^pintaildb_queries_total' | sed 's/^/   /'
psql "$connection" -Atc "SELECT '   engine reports: limit ' || memory_limit || ', in use ' || memory_usage FROM pragma_database_size()"
