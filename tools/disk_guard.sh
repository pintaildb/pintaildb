#!/usr/bin/env bash
# Keeps a disk of the build machine from filling up: while its free space is under a limit (30 GB), it stops each command
# that is still writing to it. tools/remote.sh refuses to start a command there in that state too.
#
# Usage: tools/disk_guard.sh --install    from a checkout here: copy this script to the build machine and run it there
#                                         as a systemd user service (pintaildb-disk-guard), started at boot
#        tools/disk_guard.sh --status     from a checkout here: whether it runs there, the free space and its last lines
#        tools/disk_guard.sh run DIR [UNDER]  on the build machine (what the service runs): guard the disk that holds
#                                         DIR; with UNDER (to test it), look only at processes working under UNDER
#
# Settings, from the environment or from ~/.config/pintaildb/remote, as for tools/remote.sh:
#   PINTAILDB_REMOTE              the build machine
#   PINTAILDB_REMOTE_DIR          the folder of the copies there; the guard watches its disk, and lives next to it, in
#                                 disk-guard/ (on the box: /mnt/data/Projects/disk-guard, with its log guard.log)
#   PINTAILDB_REMOTE_MIN_FREE_GB  the free space to keep there, in GB (default 30)
#
# What it stops: every 5 s it reads the disk's free space. While that is under the limit, it looks at this user's
# processes whose working folder is on that disk, and for each one that wrote during one second, it stops its whole
# session (the ssh command that started it: cargo, rustc, the linker and the test programs together), with SIGTERM and,
# 10 s later, SIGKILL. A process that only reads is left alone. Nothing is deleted: space comes back when someone
# deletes copies (tools/remote.sh --clean-all, or --clean in a copy no longer needed).
set -u

say() { echo "disk_guard.sh: $*" >&2; }

settings() {
    local config="${XDG_CONFIG_HOME:-$HOME/.config}/pintaildb/remote" name value
    if [ -f "$config" ]; then
        while IFS='=' read -r name value; do
            case "$name" in
                PINTAILDB_REMOTE | PINTAILDB_REMOTE_DIR | PINTAILDB_REMOTE_MIN_FREE_GB)
                    [ -z "${!name+set}" ] && export "$name=$value" ;;
            esac
        done < <(grep -E '^[A-Z_]+=' "$config")
    fi
    host="${PINTAILDB_REMOTE:-}"
    base="${PINTAILDB_REMOTE_DIR:-}"
    min_gb="${PINTAILDB_REMOTE_MIN_FREE_GB:-30}"
    [ -n "$host" ] || { say "no build machine set (PINTAILDB_REMOTE, or $config)"; exit 1; }
    case "$base" in /?*) ;; *) say "PINTAILDB_REMOTE_DIR is not an absolute path (${base:-not set})"; exit 1 ;; esac
    home_dir="$(dirname "$base")/disk-guard"
    ssh_options=(-o BatchMode=yes -o ConnectTimeout=10)
}

unit=pintaildb-disk-guard.service

case "${1:-}" in
    --install)
        settings
        q="$(printf %q "$home_dir")"
        ssh "${ssh_options[@]}" "$host" "mkdir -p $q" &&
            scp -q "${ssh_options[@]}" "$0" "$host:$home_dir/disk_guard.sh" &&
            ssh "${ssh_options[@]}" "$host" "bash -s" <<EOF || { say "installing on $host failed"; exit 1; }
set -e
chmod +x $q/disk_guard.sh
mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/$unit <<UNIT
[Unit]
Description=Stop commands that write to the disk of $base while it has less than $min_gb GB free

[Service]
Environment=PINTAILDB_REMOTE_MIN_FREE_GB=$min_gb
ExecStart=$home_dir/disk_guard.sh run $base
Restart=always
RestartSec=10

[Install]
WantedBy=default.target
UNIT
# without lingering, the user's services stop when their last login ends
loginctl enable-linger "\$USER" || true
systemctl --user daemon-reload
systemctl --user enable --quiet $unit
systemctl --user restart $unit
EOF
        say "installed on $host: $unit, keeping $min_gb GB free on the disk of $base"
        exec "$0" --status ;;
    --status)
        settings
        ssh "${ssh_options[@]}" "$host" "systemctl --user is-active $unit; df -h $(printf %q "$base") | tail -1;
            tail -n 5 $(printf %q "$home_dir/guard.log") 2>/dev/null"
        exit $? ;;
    run) [ $# -ge 2 ] || { say "usage: $0 run DIR [UNDER]"; exit 2; } ;;
    *) sed -n '2,/^set -u/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2; exit 2 ;;
esac

# --- on the build machine ---
dir="$2"
limit_kb=$(( ${PINTAILDB_REMOTE_MIN_FREE_GB:-30} * 1024 * 1024 ))
mount="$(df -P "$dir" | awk 'NR == 2 { print $6 }')" || exit 1
under="${3:-$mount}"
log="${DISK_GUARD_LOG:-$(dirname "$0")/guard.log}"
me=$$
my_session="$(awk '{ sub(/.*\) /, ""); print $4 }' /proc/$me/stat)"

note() { echo "$(date '+%F %T') $*" >>"$log"; }
free_kb() { df -Pk "$dir" | awk 'NR == 2 { print $4 }'; }

# Fills `written` (pid -> bytes written so far) and `session` (pid -> session id) for this user's processes whose
# working folder is on the guarded disk.
declare -A written session
sample() {
    written=() session=()
    local p pid cwd stat bytes
    for p in /proc/[0-9]*; do
        pid="${p#/proc/}"
        [ -O "$p" ] || continue
        cwd="$(readlink "$p/cwd" 2>/dev/null)" || continue
        case "$cwd" in "$under" | "$under"/*) ;; *) continue ;; esac
        [ "$mount" = / ] && continue
        stat="$(cat "$p/stat" 2>/dev/null)" || continue
        stat="${stat##*) }"
        bytes="$(awk '$1 == "write_bytes:" { print $2 }' "$p/io" 2>/dev/null)" || continue
        written[$pid]="${bytes:-0}"
        session[$pid]="$(echo "$stat" | cut -d' ' -f4)"
    done
}

note "started: keeping $(( limit_kb / 1024 / 1024 )) GB free on $mount"
was_low=0
while :; do
    free="$(free_kb)"
    if [ -n "$free" ] && [ "$free" -lt "$limit_kb" ]; then
        [ "$was_low" = 1 ] || note "free space $(( free / 1024 / 1024 )) GB, under the limit"
        was_low=1
        sample
        declare -A before=()
        for pid in "${!written[@]}"; do before[$pid]="${written[$pid]}"; done
        sleep 1
        sample
        declare -A stop=()
        for pid in "${!written[@]}"; do
            [ -n "${before[$pid]:-}" ] || continue
            [ "${written[$pid]}" -gt "${before[$pid]}" ] || continue
            sid="${session[$pid]}"
            [ "$sid" -gt 1 ] && [ "$sid" != "$my_session" ] && stop[$sid]=1
        done
        for sid in "${!stop[@]}"; do
            note "free $(( $(free_kb) / 1024 / 1024 )) GB: stopping session $sid:" \
                "$(ps -o args= -s "$sid" 2>/dev/null | head -n 3 | cut -c1-200 | tr '\n' ';')"
            pkill -TERM -s "$sid"
            (sleep 10; pkill -KILL -s "$sid") &
        done
    elif [ "$was_low" = 1 ]; then
        note "free space $(( ${free:-0} / 1024 / 1024 )) GB, back over the limit"
        was_low=0
    fi
    sleep 5
done
