#!/bin/sh
# /usr/local/bin/pintaildb in the pintaildb-cli image: runs the shell's build for x86-64-v3 processors (AVX2, BMI2, FMA)
# where the image has one (linux/amd64) and the processor has all of v3, as /proc/cpuinfo lists it; else the build that
# runs on any processor of the platform. PINTAILDB_X86_64_V3=0 picks that one always.
set -eu
dir=/usr/local/lib/pintaildb
if [ -x "$dir/pintaildb-x86-64-v3" ] && [ "${PINTAILDB_X86_64_V3:-1}" != 0 ]; then
    flags=$(grep -m 1 '^flags' /proc/cpuinfo 2>/dev/null || true)
    v3=1
    # LZCNT is `abm` there; the kernel lists avx only when it saves the AVX registers
    for flag in avx avx2 bmi1 bmi2 fma f16c movbe abm; do
        case " ${flags#*:} " in *" $flag "*) ;; *) v3=0 ;; esac
    done
    [ "$v3" = 1 ] && exec "$dir/pintaildb-x86-64-v3" "$@"
fi
exec "$dir/pintaildb" "$@"
