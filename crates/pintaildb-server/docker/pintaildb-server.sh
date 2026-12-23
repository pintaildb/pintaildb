#!/bin/sh
# /usr/local/bin/pintaildb-server in the image: runs the server's build for x86-64-v3 processors (AVX2, BMI2, FMA) where
# the image has one (linux/amd64) and the processor has all of v3, as /proc/cpuinfo lists it; else the build that runs
# on any processor of the platform. PINTAILDB_X86_64_V3=0 picks that one always. exec keeps the server's process id,
# so `docker stop` signals the server itself.
#
# Started without a configuration, as by a plain `docker run`, it says how to make one.
set -eu
config=/etc/pintaildb/pintaildb-server.toml
if [ "$*" = "serve --config $config" ] && [ ! -f "$config" ]; then
    {
        if [ -d "$config" ]; then
            echo "pintaildb-server: $config is a folder, not a file."
            echo "Docker makes one when the file given to -v does not exist: remove that folder on your machine."
        else
            echo "pintaildb-server: there is no configuration at $config."
        fi
        cat <<'HELP'

The server needs a configuration file with at least one user. To start one that only your machine can reach:

1. Write pintaildb-server.toml, with a password of your own in the last line:

cat > pintaildb-server.toml <<'TOML'
listen = "0.0.0.0:5432"
data_dir = "/var/lib/pintaildb"
plaintext = true

[http]
listen = "0.0.0.0:9187"

[notebook]
listen = "0.0.0.0:8766"
dir = "/var/lib/pintaildb/notebooks"

TOML
echo 'choose-a-password' | docker run --rm -i pintaildb/pintaildb-server hash-password alice >> pintaildb-server.toml

2. Start the server with it:

docker run -d --name pintaildb \
  -p 127.0.0.1:5432:5432 -p 127.0.0.1:8766:8766 \
  -v "$PWD/pintaildb-server.toml:/etc/pintaildb/pintaildb-server.toml:ro" \
  -v pintaildb-data:/var/lib/pintaildb \
  pintaildb/pintaildb-server

3. Open http://localhost:8766 and log in as alice.

More, with TLS and Docker Compose: https://hub.docker.com/r/pintaildb/pintaildb-server
HELP
    } >&2
    exit 1
fi
dir=/usr/local/lib/pintaildb
if [ -x "$dir/pintaildb-server-x86-64-v3" ] && [ "${PINTAILDB_X86_64_V3:-1}" != 0 ]; then
    flags=$(grep -m 1 '^flags' /proc/cpuinfo 2>/dev/null || true)
    v3=1
    # LZCNT is `abm` there; the kernel lists avx only when it saves the AVX registers
    for flag in avx avx2 bmi1 bmi2 fma f16c movbe abm; do
        case " ${flags#*:} " in *" $flag "*) ;; *) v3=0 ;; esac
    done
    [ "$v3" = 1 ] && exec "$dir/pintaildb-server-x86-64-v3" "$@"
fi
exec "$dir/pintaildb-server" "$@"
