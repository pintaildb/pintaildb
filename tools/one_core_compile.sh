#!/usr/bin/env bash
# The rustc wrapper (RUSTC_WRAPPER) of builds that tools/remote.sh starts on the build machine. A compile of pintaildb-core
# takes about 5 GB, and two at once reach the memory cap of all builds there: the kernel then ends one of them. So only
# one runs at a time on that machine, whatever checkout and command it belongs to. All other crates compile as before.
#
# The lock is a file, PINTAILDB_CORE_LOCK. It ends with the process that holds it. A compile that has waited for an hour
# goes on without it.
set -u
compile=("$@")
command -v sccache >/dev/null && compile=(sccache "$@")
crate=
previous=
for argument in "$@"; do
    [ "$previous" = --crate-name ] && { crate="$argument"; break; }
    previous="$argument"
done
if [ "$crate" = pintaildb_core ] && [ -n "${PINTAILDB_CORE_LOCK:-}" ] && command -v flock >/dev/null; then
    # -o: what the compile leaves running, such as sccache's server, does not keep the lock
    flock -o -w 3600 -E 250 "$PINTAILDB_CORE_LOCK" "${compile[@]}"
    status=$?
    [ $status = 250 ] || exit $status
fi
exec "${compile[@]}"
