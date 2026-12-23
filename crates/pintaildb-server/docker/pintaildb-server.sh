#!/bin/sh
# /usr/local/bin/pintaildb-server in the image: runs the server's build for x86-64-v3 processors (AVX2, BMI2, FMA) where
# the image has one (linux/amd64) and the processor has all of v3, as /proc/cpuinfo lists it; else the build that runs
# on any processor of the platform. PINTAILDB_X86_64_V3=0 picks that one always. exec keeps the server's process id,
# so `docker stop` signals the server itself.
#
# Without a configuration at /etc/pintaildb/pintaildb-server.toml, as in a plain `docker run`, the server gets the default
# one (docker/default.toml) with the user `pintaildb`. The password is PINTAILDB_PASSWORD, or a random one that the log
# shows when it is made. The user's entry stays in the data volume, so the password outlives the container.
set -eu
config=/etc/pintaildb/pintaildb-server.toml
default=/var/lib/pintaildb/.default
if [ "$*" = "serve --config $config" ] && [ ! -f "$config" ]; then
    if [ -d "$config" ]; then
        echo "pintaildb-server: $config is a folder, not a file." >&2
        echo "Docker makes one when the file given to -v does not exist: remove that folder on your machine." >&2
        exit 1
    fi
    umask 077
    mkdir -p "$default"
    echo "No configuration at $config: starting with the default one, without TLS."
    if [ -n "${PINTAILDB_PASSWORD:-}" ]; then
        printf '%s\n' "$PINTAILDB_PASSWORD" | "$0" hash-password pintaildb > "$default/user.new"
        mv "$default/user.new" "$default/user.toml"
        echo "Log in as pintaildb, with the password from PINTAILDB_PASSWORD."
    elif [ -f "$default/user.toml" ]; then
        echo "Log in as pintaildb, with the password this volume already has. PINTAILDB_PASSWORD sets a new one."
    else
        password=$(od -An -N 16 -tx1 /dev/urandom | tr -d ' \n')
        printf '%s\n' "$password" | "$0" hash-password pintaildb > "$default/user.new"
        mv "$default/user.new" "$default/user.toml"
        echo "Log in as pintaildb, with the password $password (shown only this once)."
    fi
    # made anew at each start, so that a newer image brings its own defaults
    { cat /usr/local/lib/pintaildb/default.toml; echo; cat "$default/user.toml"; } > "$default/pintaildb-server.toml"
    umask 022
    set -- serve --config "$default/pintaildb-server.toml"
elif [ "$*" = "healthcheck --config $config" ] && [ ! -e "$config" ]; then
    set -- healthcheck --config "$default/pintaildb-server.toml"
fi
# the server has no use for it
unset PINTAILDB_PASSWORD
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
