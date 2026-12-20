#!/usr/bin/env bash
# Tests on the build machine that tools/remote.sh does not change the files of a copy while a command runs in it, and
# that commands which need no change still run side by side; also that a command arrives there as it was given. It uses
# two small checkouts and a folder of copies of its own there, next to the real one, so it takes no build slot from other
# commands. Its seven parts run at the same time, each with its own checkouts and copies. It takes about 30 seconds.
#
# Usage: tools/remote_lock_test.sh [REMOTE_SH]    REMOTE_SH: the script to test (default: the remote.sh next to this one)
set -u

here="$(cd "$(dirname "$0")" && pwd)"
remote="${1:-$here/remote.sh}"
case "$remote" in /*) ;; *) remote="$PWD/$remote" ;; esac
config="${XDG_CONFIG_HOME:-$HOME/.config}/pintaildb/remote"
setting() { eval "echo \"\${$1:-\$(sed -n 's/^$1=//p' '$config' 2>/dev/null | tail -1)}\""; }
real_base="$(setting PINTAILDB_REMOTE_DIR)"
for host in $(setting PINTAILDB_REMOTE) $(setting PINTAILDB_REMOTE_FALLBACK) ""; do
    [ -n "$host" ] || { echo "no build machine answers"; exit 1; }
    ssh -o BatchMode=yes -o ConnectTimeout=3 "$host" true 2>/dev/null && break
done
there() { ssh -o BatchMode=yes "$host" "$@"; }

all="$(there "mktemp -d $(dirname "$real_base")/remote-lock-test.XXXXXX")" || exit 1
all_work="$(mktemp -d)"
trap 'rm -rf "$all_work"; there "rm -rf -- $all"' EXIT
export PINTAILDB_REMOTE="$host" PINTAILDB_REMOTE_MIN_FREE_MEM_GB=0 PINTAILDB_REMOTE_SLOTS=2

# setup PART: its folder of copies there, and its three checkouts here
setup() {
    base="$all/$1" work="$all_work/$1"
    export PINTAILDB_REMOTE_DIR="$base"
    for checkout in one two shared; do
        git init -q "$work/$checkout"
        echo old >"$work/$checkout/file"
        echo old >"$work/$checkout/deleted"
        ln -s file "$work/$checkout/link"
    done
}

# run CHECKOUT NAME SECONDS [OPTION]...: a command that notes what it sees of the files when it starts and when it ends
run() {
    local checkout="$1" name="$2" seconds="$3"
    shift 3
    (cd "$work/$checkout" && exec "$remote" "$@" bash -c "
        look() { echo \"\$(date +%s%N) $name \$1 \$(cat file link ../shared/file 2>/dev/null | paste -sd, -) \$(ls | paste -sd, -)\" >>$base/log; }
        look start; sleep $seconds; look end") >>"$work/output" 2>&1
}
# started NAME: waits until that command has started
started() {
    # one connection that looks, not one for each look: sshd refuses connections when many are made at once
    there "for i in \$(seq 100); do grep -qs ' $1 start' $base/log && exit 0; sleep 0.3; done; exit 1" && return
    echo "$1 did not start"; cat "$work/output"; exit 1
}
at() { awk -v n="$1" -v e="$2" '$2 == n && $3 == e { print $1 }' "$work/log"; }
seen() { awk -v n="$1" -v e="$2" '$2 == n && $3 == e { print $4, $5 }' "$work/log"; }
failed=0
check() { # check WHAT COMMAND...
    local what="$1"
    shift
    if "$@"; then echo "ok      $what"; else echo "FAILED  $what"; failed=1; fi
}
after() { [ -n "$1" ] && [ -n "$2" ] && [ "$1" -gt "$2" ]; }
finish() { # reads the log of a test, and starts a new one
    there "cat $base/log; rm -f $base/log" >"$work/log"
    [ "${VERBOSE:-0}" = 0 ] || { cat "$work/log"; cat "$work/output"; }
    : >"$work/output"
}

# 1. A copy whose files change here waits for the command in it, without a build slot.
part1() {
    run one a 12 & pids=$!
    started a
    echo new >"$work/one/file"
    rm "$work/one/deleted"
    run one b 0 & pids+=" $!"
    sleep 4
    run two c 0 & pids+=" $!"
    wait $pids
    finish
    check "files stay the same while a command runs" [ "$(seen a start)" = "$(seen a end)" ]
    check "changed files wait for the command to end" after "$(at b start)" "$(at a end)"
    check "the next command sees the changed files" [ "$(seen b start)" = "new,new file,link" ]
    check "another copy runs at once, with 2 slots" after "$(at a end)" "$(at c end)"
}

# 2. Commands that change nothing run side by side: in one copy, and in two that share a folder.
part2() {
    run one a 8 --with ../shared & pids=$!
    started a
    run one b 0 --with ../shared & pids+=" $!"
    wait $!
    run two c 0 --with ../shared & pids+=" $!"
    wait $pids
    finish
    check "the same copy, unchanged, runs at once" after "$(at a end)" "$(at b end)"
    check "a shared folder, unchanged, blocks nobody" after "$(at a end)" "$(at c end)"
}

# 3. A changed folder of --with waits for the commands that use it.
part3() {
    run one a 8 --with ../shared & pids=$!
    started a
    echo new >"$work/shared/file"
    run two b 0 --with ../shared & pids+=" $!"
    wait $pids
    finish
    check "the shared folder stays the same too" [ "$(seen a start)" = "$(seen a end)" ]
    check "the changed shared folder waits" after "$(at b start)" "$(at a end)"
}

# 4. The connection of a command is lost: its copy stays locked until it ends, and not longer. One that was waiting for
#    the copy is killed as well, and must not keep its place.
part4() {
    run one a 12 & a=$!
    started a
    echo newer >"$work/one/file"
    run one killed 0 & killed=$!
    sleep 4
    kill -9 $a $(pgrep -P $a) 2>/dev/null
    kill $killed $(pgrep -P $killed) 2>/dev/null
    wait $a $killed 2>/dev/null
    run one b 0
    finish
    check "a command without its connection keeps the lock" after "$(at b start)" "$(at a end)"
    check "it lets go when it ends" after "$(( $(at a end) + 20000000000 ))" "$(at b start)"
    check "a killed command does not run" [ -z "$(at killed start)" ]
    check "the next one sees the files of now" [ "$(seen b start)" = "newer,newer deleted,file,link" ]
}

# 5. --clean and --clean-all keep a copy that a command uses, and delete it afterwards.
part5() {
    git init -q "$work/duckrs-gone"
    echo old >"$work/duckrs-gone/file"
    run one a 12 & pids=$!
    run duckrs-gone b 12 & pids+=" $!"
    started a
    started b
    mv "$work/duckrs-gone" "$work/moved" # --clean-all deletes the copies of checkouts that are gone
    (cd "$work/one" && "$remote" --clean; echo $? >"$work/clean"; "$remote" --clean-all; echo $? >"$work/clean-all") \
        >>"$work/output" 2>&1
    local during="$(there "cd $base && ls -d one/file duckrs-gone/file | paste -sd, -")"
    wait $pids
    (cd "$work/one" && "$remote" --clean && "$remote" --clean-all) >>"$work/output" 2>&1
    local status=$? left="$(there "ls $base | grep -v log")"
    finish
    check "--clean and --clean-all keep copies in use" [ "$during" = "duckrs-gone/file,one/file" ]
    check "and exit with status 75" [ "$(cat "$work/clean" "$work/clean-all" | paste -sd, -)" = 75,75 ]
    check "the commands in them run to their end" [ -n "$(at a end)" -a -n "$(at b end)" ]
    check "unused copies are deleted" [ "$status$left" = 0 ]
}

# 6. A command that waits for a slot names who holds one, and nobody whose name was left in a slot that is free.
part6() {
    export PINTAILDB_REMOTE_SLOTS=1
    run one a 8 & pids=$!
    started a
    there "echo 'gone since 00:00' >$base/.build-slot-3.who; : >$base/.build-slot-3"
    run two b 0 & pids+=" $!"
    wait $pids
    local told="$(grep -o 'waiting for one of 1 commands there to end: .*' "$work/output" | head -1)"
    finish
    check "with one slot, the second command waits" after "$(at b start)" "$(at a end)"
    check "it names who holds the slot, and nobody else" [ "${told% since *}" = "waiting for one of 1 commands there to end: one" ]
}

# 7. A command reaches its shell as it was given: nothing on the way replaces the variables in it. One of several lines is
#    quoted in another way than one of a single line.
part7() {
    local got line='n=a-b; list=(x y); echo "${n//-/_} ${list[@]} $1 $2"'
    got="$(cd "$work/one" && "$remote" bash -c "$line" _ '$HOME' '${HOME}' 2>>"$work/output")"
    check "variables in a command are left to its shell" [ "$got" = 'a_b x y $HOME ${HOME}' ]
    got="$(cd "$work/one" && "$remote" bash -c "true
        $line" _ '$HOME' '${HOME}' 2>>"$work/output")"
    check "and in a command of several lines" [ "$got" = 'a_b x y $HOME ${HOME}' ]
}

for part in 1 2 3 4 5 6 7; do
    (setup $part; part$part; exit $failed) >"$all_work/result$part" 2>&1 &
    parts[$part]=$!
    sleep 3 # so that they do not all connect at once
done
for part in 1 2 3 4 5 6 7; do
    wait "${parts[$part]}" || failed=1
    cat "$all_work/result$part"
done
[ $failed = 0 ] && echo "all passed"
exit $failed
