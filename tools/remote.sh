#!/usr/bin/env bash
# Runs a command for this checkout on the build machine, so that builds, tests and their target/ folders stay off this
# laptop. The checkout is copied there first (what git would track: tracked and untracked files, not ignored ones), into
# a folder of the same name, and the command runs in it. When the build machine does not answer, the command runs here.
#
# Usage: tools/remote.sh [--with DIR]... [--fetch PATH]... [--local] [--] COMMAND [ARG]...
#        tools/remote.sh --status | --clean | --clean-all
#   --with DIR    also copy DIR, a folder next to this checkout, such as ../cpp-baseline for the corpus
#   --fetch PATH  after the command, copy PATH (relative to the checkout, such as target/ci-local) back here
#   --local       run here, whatever the build machine
#   --status      say which machine a command would run on, and what is kept there
#   --clean       delete this checkout's copy (and its target/) on the build machine
#   --clean-all   delete the copies of checkouts whose folder is gone here
#
# Examples:
#   tools/remote.sh cargo test -p pintaildb-core
#   tools/remote.sh cargo clippy --workspace --all-targets -- -D warnings
#   tools/remote.sh --with ../cpp-baseline --fetch target/ci-local tools/ci_local.sh --no-notebook
#
# Settings, from the environment or from ~/.config/pintaildb/remote (lines of NAME=value):
#   PINTAILDB_REMOTE      the build machine, as ssh takes it (user@host or a Host of ~/.ssh/config); empty: run here
#   PINTAILDB_REMOTE_FALLBACK other addresses of the same machine, separated by spaces (its Wi-Fi address, say): when
#                         PINTAILDB_REMOTE does not answer, they are tried in order and the first that answers is used
#   PINTAILDB_REMOTE_JOBS how many compile jobs cargo runs at once there (default 10)
#   PINTAILDB_REMOTE_PRUNE 0 keeps old copies of test programs there (see below); default 1 deletes them
#   PINTAILDB_REMOTE_MIN_FREE_GB the free space kept on the disk of the copies there, in GB (default 30; 0: no check). With
#                         less, a command is not started there (nor here: the laptop's disk is smaller), and
#                         tools/disk_guard.sh, running there, stops commands that go on writing to that disk.
#   PINTAILDB_REMOTE_MIN_FREE_MEM_GB the free memory a command waits for there before it starts, in GB (default 8; 0: no
#                         wait). Commands that start together are let in one after another, see below.
#   PINTAILDB_REMOTE_MEM_WAIT how many minutes it waits for that memory (default 30); after them the command is not run,
#                         and the exit status is 75
#   PINTAILDB_REMOTE_SLOTS how many commands run there at once (default 2; 0: no limit); others wait for one to end
#   PINTAILDB_REMOTE_SLOT_WAIT how many minutes a command waits for that (default 120); after them it is not run, and the
#                         exit status is 75
#   PINTAILDB_REMOTE_DIR  the folder there that holds the copies, as an absolute path, such as
#                         /mnt/data/Projects/pintaildb-builds. It has no default, so that nothing lands in the home
#                         folder there by mistake; it is made if its parent folder exists. When it is not set, or its
#                         parent is missing (a disk not mounted), commands run here.
#
# The exit status is the command's. Lines this script prints itself start with "remote.sh:" and go to stderr.
set -u

config="${XDG_CONFIG_HOME:-$HOME/.config}/pintaildb/remote"
if [ -f "$config" ]; then
    while IFS='=' read -r name value; do
        case "$name" in
            PINTAILDB_REMOTE | PINTAILDB_REMOTE_FALLBACK | PINTAILDB_REMOTE_DIR | PINTAILDB_REMOTE_JOBS \
                | PINTAILDB_REMOTE_PRUNE | PINTAILDB_REMOTE_MIN_FREE_GB | PINTAILDB_REMOTE_MIN_FREE_MEM_GB \
                | PINTAILDB_REMOTE_MEM_WAIT | PINTAILDB_REMOTE_SLOTS | PINTAILDB_REMOTE_SLOT_WAIT)
                # the environment wins over the file
                [ -z "${!name+set}" ] && export "$name=$value" ;;
        esac
    done < <(grep -E '^[A-Z_]+=' "$config")
fi
host="${PINTAILDB_REMOTE:-}"
base="${PINTAILDB_REMOTE_DIR:-}"

root="$(git rev-parse --show-toplevel 2>/dev/null)" || { echo "remote.sh: not in a git checkout" >&2; exit 2; }
name="$(basename "$root")"
parent="$(dirname "$root")"
ssh_options=(-o BatchMode=yes -o ConnectTimeout=3 -o ServerAliveInterval=30)

say() { echo "remote.sh: $*" >&2; }
# Sets `host` to the first address of the build machine that answers: PINTAILDB_REMOTE, then those of
# PINTAILDB_REMOTE_FALLBACK. Everything after it, rsync too, uses that address.
find_host() {
    local address
    # unquoted: a list separated by spaces
    for address in "$host" ${PINTAILDB_REMOTE_FALLBACK:-}; do
        if ssh "${ssh_options[@]}" "$address" true 2>/dev/null; then
            [ "$address" = "$host" ] || say "$host does not answer, using $address"
            host="$address"
            return 0
        fi
    done
    return 1
}
# Whether commands go to the build machine: it is set and answers, and the copies' folder can be there. When not, `why`
# says why.
why=
reachable() {
    if [ -z "$host" ]; then why="no build machine set (PINTAILDB_REMOTE, or $config)"; return 1; fi
    case "$base" in
        /?*) ;;
        *) why="PINTAILDB_REMOTE_DIR is not an absolute path (${base:-not set})"; return 1 ;;
    esac
    local parent_dir
    parent_dir="$(dirname "$base")"
    if ! find_host; then
        why="$host does not answer${PINTAILDB_REMOTE_FALLBACK:+, nor does $PINTAILDB_REMOTE_FALLBACK}"
        return 1
    fi
    if ! ssh "${ssh_options[@]}" "$host" "test -d $(printf %q "$parent_dir") && mkdir -p $(printf %q "$base")"; then
        why="$parent_dir is missing on $host, or $base cannot be made there"
        return 1
    fi
}

# The list of the files of the copies, kept in each copy: a file there that is not on it is deleted.
listed=.remote-sh-files

# Copies folder $1 to $base/$2 on the build machine. In a git checkout that is exactly the files git would track (git's
# own list, as macOS's rsync does not read .gitignore's `!` lines), and a file of the copy that is gone here is deleted
# there, so that a deleted test does not still build; target/ there is kept. Any other folder is copied whole.
sync() {
    local from="$1" to="$2" list status
    local dest="$base/$(printf %q "$to")"
    if ! git -C "$from" rev-parse --git-dir >/dev/null 2>&1; then
        rsync -a --delete -e "ssh ${ssh_options[*]}" "$from/" "$host:$base/$to/"
        return
    fi
    list="$(mktemp)"
    # what is not there (a deleted file not yet staged, a link to nothing) is left out: macOS's rsync stops on it
    (cd "$from" && git ls-files -z -co --exclude-standard |
        while IFS= read -r -d '' f; do [ -e "$f" ] && printf '%s\0' "$f"; done) >"$list"
    # plain find, sort and comm, as on any Unix (the repository has no file name with a line break in it)
    local prune="cd $dest && LC_ALL=C comm -23 \
        <(find . \\( -path ./target -o -path ./$listed \\) -prune -o \\( -type f -o -type l \\) -print | sed 's|^\\./||' | LC_ALL=C sort) \
        <(tr '\\0' '\\n' <$listed | LC_ALL=C sort) | while IFS= read -r f; do rm -f -- \"\$f\"; done"
    ssh "${ssh_options[@]}" "$host" "mkdir -p $dest" &&
        rsync -a --from0 --files-from="$list" -e "ssh ${ssh_options[*]}" "$from/" "$host:$base/$to/" &&
        rsync -a -e "ssh ${ssh_options[*]}" "$list" "$host:$base/$to/$listed" &&
        ssh "${ssh_options[@]}" "$host" "bash -c $(printf %q "$prune")"
    status=$?
    rm -f "$list"
    return $status
}

withs=()
fetches=()
local_only=0
while [ $# -gt 0 ]; do
    case "$1" in
        --with) withs+=("$2"); shift 2 ;;
        --fetch) fetches+=("$2"); shift 2 ;;
        --local) local_only=1; shift ;;
        --status)
            if reachable; then
                say "commands run on $host, in $base/$name"
                # in bash: the box's login shell may be zsh, which stops on a pattern that matches nothing
                ssh "${ssh_options[@]}" "$host" "bash -c 'cd $base 2>/dev/null && du -sh -- */ 2>/dev/null; df -h . | tail -1'"
            else say "$why: commands run here"; fi
            exit 0 ;;
        --clean)
            reachable || { say "$why"; exit 1; }
            ssh "${ssh_options[@]}" "$host" "rm -rf -- $base/$(printf %q "$name")" && say "deleted $base/$name on $host"
            exit $? ;;
        --clean-all)
            reachable || { say "$why"; exit 1; }
            # only checkouts of this repository (duckrs and duckrs-*) whose folder is gone here
            for copy in $(ssh "${ssh_options[@]}" "$host" "ls -1 $base 2>/dev/null"); do
                case "$copy" in duckrs | duckrs-*) ;; *) continue ;; esac
                if [ ! -d "$parent/$copy" ]; then
                    ssh "${ssh_options[@]}" "$host" "rm -rf -- $base/$(printf %q "$copy")" && say "deleted $base/$copy"
                fi
            done
            exit 0 ;;
        --) shift; break ;;
        -*) say "unknown option: $1"; exit 2 ;;
        *) break ;;
    esac
done
[ $# -gt 0 ] || { sed -n '2,/^set -u/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }

if [ "$local_only" = 1 ] || ! reachable; then
    [ "$local_only" = 1 ] || [ -z "$host" ] || say "$why: running here"
    cd "$root" && exec "$@"
fi

# Free space on the disk of the copies there, in GB, and whether it is under the limit.
min_free="${PINTAILDB_REMOTE_MIN_FREE_GB:-30}"
free_gb() { ssh "${ssh_options[@]}" "$host" "df -Pk $(printf %q "$base")" | awk 'NR == 2 { print int($4 / 1048576) }'; }
low_space() { [ "$min_free" -gt 0 ] && free="$(free_gb)" && [ -n "$free" ] && [ "$free" -lt "$min_free" ]; }
if low_space; then
    say "$base on $host has $free GB free, under the $min_free GB kept free there: not running the command."
    say "Free space first: tools/remote.sh --clean-all, or --clean in a checkout whose copy is no longer needed."
    exit 1
fi

sync "$root" "$name" || { say "copying $name to $host failed: running here"; cd "$root" && exec "$@"; }
for dir in "${withs[@]+"${withs[@]}"}"; do
    # under the name it has here (../cpp-baseline stays cpp-baseline, even as a link), so relative paths still work
    abs="$(cd "$root" && cd "$dir" && pwd -P)" || { say "no folder $dir"; exit 2; }
    sync "$abs" "$(basename "$dir")" || { say "copying $dir to $host failed"; exit 1; }
done

quoted="$(printf '%q ' "$@")"
say "running on $host in $base/$name: $*"
# A login shell, so that rustup's ~/.cargo/env and the PATH of the build machine are set. When the build machine compiles
# through sccache (rustc-wrapper in its ~/.cargo/config.toml), a crate is cached only when built without incremental
# compilation, and the copy's own path is taken out of the cache key, so that a new worktree takes the crates other
# copies compiled from the cache: a cold build of pintaildb-core there took 3 s instead of 2 minutes.
# On Linux every test binary carries a copy of the debug info of all it links, so a workspace test build there grew to
# 95 GB: with split debug info each crate's stays in its own files (as on macOS), and the binaries hold only links to it.
# Cargo's 16 jobs at once pushed the box's load to 46 and filled its 14 GB of memory: PINTAILDB_REMOTE_JOBS (default
# 10) caps them.
copy="$base/$(printf %q "$name")"
jobs="${PINTAILDB_REMOTE_JOBS:-10}"
env_vars="CARGO_INCREMENTAL=0 SCCACHE_BASEDIRS=$copy CARGO_BUILD_JOBS=$jobs"
env_vars+=" CARGO_PROFILE_DEV_SPLIT_DEBUGINFO=unpacked CARGO_PROFILE_TEST_SPLIT_DEBUGINFO=unpacked"
# Each time cargo rebuilds a test or example program it writes it under a new name (name-<hash>) and keeps the old one,
# so a copy's target/ grew to 143 GB, 98 GB of it old copies that nothing runs. After the command, every such program
# but the newest of its name is deleted. A program still running keeps its file until it ends, so this is safe while
# another command runs in the same copy.
prune='find target/*/deps target/*/examples -maxdepth 1 -type f -regextype posix-extended'
prune+=" -regex '.*/[A-Za-z0-9_]+-[0-9a-f]{16}' -printf '%T@ %p\n' 2>/dev/null | sort -rn"
prune+=" | awk '{ n = \$2; sub(/-[0-9a-f]+\$/, \"\", n); if (seen[n]++) print \$2 }' | xargs -r rm -f --"
[ "${PINTAILDB_REMOTE_PRUNE:-1}" = 0 ] && prune=true
# Several sessions building at once filled the box's memory, and it restarted twice (2026-12-19). So a command waits there
# until enough memory is free. A build takes a while to reach its full size, so a command that gets in keeps the lock for
# 20 s more (or until it ends): the next one then sees the memory it uses. The wait ends when the ssh connection does.
min_mem="${PINTAILDB_REMOTE_MIN_FREE_MEM_GB:-8}"
mem_wait="${PINTAILDB_REMOTE_MEM_WAIT:-30}"
slots="${PINTAILDB_REMOTE_SLOTS:-2}"
slot_wait="${PINTAILDB_REMOTE_SLOT_WAIT:-120}"
case "$min_mem$mem_wait$slots$slot_wait" in
    *[!0-9]*) say "PINTAILDB_REMOTE_MIN_FREE_MEM_GB, _MEM_WAIT, _SLOTS and _SLOT_WAIT take whole numbers"; exit 2 ;;
esac
gate=
# Waiting for free memory was not enough: builds that had started together went on growing, and the kernel ended the
# desktop there (2026-12-19). So only PINTAILDB_REMOTE_SLOTS commands run at once. Each holds a lock (descriptor 8) on
# its slot's file until it ends; what it starts does not inherit the lock, so a server left behind cannot keep it.
[ "$slots" -gt 0 ] && gate='
parent=$PPID; told=-60; slot=
while :; do
    for i in $(seq '"$slots"'); do
        exec 8>>'"$base"'/.build-slot-$i || exit 1
        flock -n 8 && { slot=$i; break 2; }
    done
    [ "$(ps -o ppid= -p $$ | tr -d " ")" = "$parent" ] || exit 1
    if [ $SECONDS -ge '"$((slot_wait * 60))"' ]; then
        echo "remote.sh: gave up after '"$slot_wait"' minutes: '"$slots"' other commands still run there" >&2
        exit 75
    fi
    if [ $((SECONDS - told)) -ge 60 ]; then
        told=$SECONDS
        echo "remote.sh: waiting for one of '"$slots"' commands there to end: $(cat '"$base"'/.build-slot-*.who 2>/dev/null | paste -sd, -)" >&2
    fi
    sleep 3
done
echo '"$(printf %q "$name")"' since $(date +%H:%M) >'"$base"'/.build-slot-$slot.who
SECONDS=0
'
[ "$min_mem" -gt 0 ] && gate+='
exec 9>>'"$base"'/.memory-lock || exit 1
parent=$PPID; told=-60
while :; do
    free=$(awk "/^MemAvailable:/ { print int(\$2 / 1048576) }" /proc/meminfo)
    flock -n 9 && { [ "$free" -ge '"$min_mem"' ] && break; flock -u 9; }
    [ "$(ps -o ppid= -p $$ | tr -d " ")" = "$parent" ] || exit 1
    if [ $SECONDS -ge '"$((mem_wait * 60))"' ]; then
        echo "remote.sh: gave up after '"$mem_wait"' minutes with $free GB of memory free there: the command did not run" >&2
        exit 75
    fi
    if [ $((SECONDS - told)) -ge 60 ]; then
        told=$SECONDS
        echo "remote.sh: waiting for '"$min_mem"' GB of free memory there, and for commands just started ($free GB free)" >&2
    fi
    sleep 3
done
sleep 20 </dev/null >/dev/null 2>&1 8>&- & holder=$!
exec 9>&-
trap "kill $holder 2>/dev/null" EXIT
'
# The command runs in a systemd scope of builds.slice (tools/builds.slice), which caps the memory of all these commands
# together. At the cap the kernel ends a process of one of them, and OOMPolicy=stop then ends that whole command. sccache's
# server runs the compilers, so each command has its own, started in its scope: with one server for all, the memory of
# every build would count for the command that happened to start it. Its own server also takes this copy's path out of the
# cache key; the server reads that path only when it starts.
run='
run=(); events=/dev/null
if command -v systemd-run >/dev/null && systemctl --user cat builds.slice >/dev/null 2>&1; then
    run=(systemd-run --user --scope --quiet --collect --slice=builds.slice -p OOMPolicy=stop)
    events=/sys/fs/cgroup$(systemctl --user show -P ControlGroup builds.slice)/memory.events
else
    echo "remote.sh: no builds.slice there (see tools/builds.slice): the memory of builds is not capped" >&2
fi
ooms() { awk "/^oom_kill / { n = \$2 } END { print n + 0 }" "$events" 2>/dev/null || echo 0; }
before=$(ooms)
export SCCACHE_SERVER_UDS="${XDG_RUNTIME_DIR:-/tmp}/sccache-remote-$$.sock"
"${run[@]}" bash -c '"$(printf %q "$quoted")"' 8>&-
status=$?
[ -S "$SCCACHE_SERVER_UDS" ] && { sccache --stop-server >/dev/null 2>&1; rm -f "$SCCACHE_SERVER_UDS" "$SCCACHE_SERVER_UDS.lock"; }
if [ $status != 0 ] && [ "$(ooms)" -gt "$before" ]; then
    echo "remote.sh: builds there reached their memory cap (builds.slice): this command may have been ended by it" >&2
fi
'
ssh "${ssh_options[@]}" "$host" \
    "bash -lc $(printf %q "cd $copy || exit 1; $gate
export $env_vars; $run
$prune; exit \$status")"
status=$?
if [ "$status" != 0 ] && low_space; then
    say "$base on $host has $free GB free, under $min_free GB: tools/disk_guard.sh there may have stopped the command"
fi

for path in "${fetches[@]+"${fetches[@]}"}"; do
    mkdir -p "$root/$(dirname "$path")"
    rsync -a -e "ssh ${ssh_options[*]}" "$host:$base/$name/$path" "$root/$(dirname "$path")/" \
        || say "could not copy $path back"
done
exit $status
