#!/usr/bin/env bash
# Two accounts under the REAL systemd (PID 1 of this container, user manager
# user@1000.service): the primary ncrs.service and the secondary
# ncrs@second.service (the packaged template, packaging/ncrs@.service, unchanged),
# side by side against two different backends — user testuser behind
# 127.0.0.1:8090 mounted on ~/Nextcloud, user seconduser behind 127.0.0.1:8091
# mounted on ~/Nextcloud-second. Each instance has its own fd store, watchdog,
# restart counter, socket and cache; restarting, killing, freezing or stopping one
# must leave the other's mount, open files and unit state exactly as they were.
#
# Runs as the test user inside the container (scripts/e2e-systemd.sh starts it,
# after test.sh); the shell running this script is outside both units and holds the
# open descriptors, like a program (LibreOffice) would: fd 7 writes and fd 8 reads on
# the primary, fd 3 writes and fd 4 reads on the secondary. Every access to a mount
# is bounded, so a hung mount fails the step instead of hanging the test.
set -uo pipefail

ACC=second
UP=ncrs.service
US="ncrs@${ACC}.service"
MP="$HOME/Nextcloud"
MS="$HOME/Nextcloud-second"
CFG_S="$HOME/.config/ncrs/accounts/${ACC}.yaml"
DROPIN_S="$HOME/.config/systemd/user/${US}.d"
URL_P="http://127.0.0.1:8090/remote.php/dav/files/testuser/"
URL_S="http://127.0.0.1:8091/remote.php/dav/files/seconduser/"
AUTH_P="testuser:testpass"
AUTH_S="seconduser:secondpass"
T=/tmp/sd-e2e-accounts; mkdir -p "$T"
PASS=0; FAIL=0
ok() { echo "  ✓ $1"; PASS=$((PASS + 1)); }
no() { echo "  ✗ $1"; FAIL=$((FAIL + 1)); }

bounded() { timeout -s KILL "$@"; }   # exit 137 = the call was still blocked in the kernel
sha() { sha256sum | awk '{print $1}'; }
dav_get() { curl -s -u "$1" "$2$3"; }   # <auth> <url> <path>
dav_code() { curl -s -o /dev/null -w '%{http_code}' -u "$1" "$2$3"; }
prop() { systemctl --user show -p "$2" --value "$1"; }   # <unit> <property>
state() { echo "MainPID=$(prop "$1" MainPID) NRestarts=$(prop "$1" NRestarts) ActiveState=$(prop "$1" ActiveState) Result=$(prop "$1" Result) NFileDescriptorStore=$(prop "$1" NFileDescriptorStore)"; }
jlog() { journalctl --user -u "$1" -o cat --no-pager 2>/dev/null; }
declare -A JM
mark() { JM[$1]=$(($(jlog "$1" | wc -l) + 1)); }
since() { jlog "$1" | tail -n +"${JM[$1]}"; }
wait_log() {   # <unit> <regex> <seconds>: the unit logged it since its mark
    for _ in $(seq 1 "$3"); do since "$1" | grep -qE "$2" && return 0; sleep 1; done; return 1
}
quote() { since "$1" | grep -E "$2" | tail -1 | sed 's/^/      journal: /'; }
show() {
    echo "      systemd: $1: $(state "$1")"
    since "$1" | grep -iE "handoff|SIGTERM|watchdog|restored|error|\.service|Detaching" | tail -10 | sed 's/^/      journal: /'
}
wait_new_pid() {  # <unit> <old pid> <seconds>: a different main process is running
    local p
    for _ in $(seq 1 "$3"); do
        p="$(prop "$1" MainPID)"
        [ "$p" != 0 ] && [ "$p" != "$2" ] && [ "$(prop "$1" ActiveState)" = active ] && return 0
        sleep 1
    done
    return 1
}
mounted() { bounded 5 mountpoint -q "$1"; }
wait_up() {  # <unit> <mount>: mounted and the connection parked in systemd's fd store
    for _ in $(seq 1 30); do mounted "$2" && [ "$(prop "$1" NFileDescriptorStore)" = 1 ] && return 0; sleep 1; done
    return 1
}
# bash, not sh: dash's printf reports every write error as "I/O error".
fd_write() { bounded 10 bash -c 'printf %s "$1" >&"$2"' _ "$1" "$2" 2>&1; }   # <chunk> <fd>
fd_read() { bounded 10 python3 -c 'import os,sys; print(os.pread(int(sys.argv[1]), 64, 0).decode(), end="")' "$1" 2>/dev/null; }
held() {  # <step> <name> <unit> <mount> <wfd> <rfd> <reader content> <chunk>: what was opened in step 1 still works
    local err
    err="$(fd_write "$8" "$5")" && ok "$1: $2: the writer opened in step 1 still writes" \
        || no "$1: $2: the writer opened in step 1 can no longer write (${err:-rc $?})"
    [ "$(fd_read "$6")" = "$7" ] && ok "$1: $2: the reader opened in step 1 still reads" \
        || no "$1: $2: the reader opened in step 1 can no longer read"
    bounded 10 ls "$4/hold" >/dev/null 2>&1 && ok "$1: $2: the mount answers" || no "$1: $2: the mount does not answer"
    [ "$(prop "$3" NFileDescriptorStore)" = 1 ] && ok "$1: $2: systemd's fd store holds exactly one entry" \
        || no "$1: $2: NFileDescriptorStore=$(prop "$3" NFileDescriptorStore), want 1"
}
held_p() { held "$1" primary "$UP" "$MP" 7 8 primary-content "$2"; }
held_s() { held "$1" "$ACC" "$US" "$MS" 3 4 second-content "$2"; }
# Snapshot of what must not change in the OTHER unit while one is poked.
snap() { echo "$(prop "$1" MainPID) $(prop "$1" NRestarts) $(prop "$1" ActiveState) $(prop "$1" NFileDescriptorStore)"; }
untouched() {  # <step> <unit> <snapshot> <journal mark taken at the start of the step>
    [ "$(snap "$2")" = "$3" ] && ok "$1: $2 was not touched (MainPID NRestarts ActiveState NFDStore: $3)" \
        || no "$1: $2 changed: was '$3', now '$(snap "$2")'"
    if since "$2" | grep -qiE "SIGTERM|watchdog|handoff|took over|Stopping|Stopped|Started"; then
        no "$1: $2 logged lifecycle lines meanwhile"; since "$2" | tail -5 | sed 's/^/      journal: /'
    else
        ok "$1: $2's journal shows no lifecycle activity"
    fi
}
enotconn() {  # <what> <command...>: the command fails ENOTCONN, promptly
    local err rc
    err="$(bounded 10 "${@:2}" 2>&1 >/dev/null)"; rc=$?
    case "$err" in
        *"not connected"*) ok "$1 fails ENOTCONN" ;;
        *) [ "$rc" = 137 ] && no "$1 hangs (killed after 10 s)" || no "$1 did not fail ENOTCONN (rc $rc: ${err:-it succeeded})" ;;
    esac
}
hello_field() {  # <socket> <n>: field n of the HELLO reply
    printf 'HELLO e2e-accounts 3\n' | timeout 10 nc -U -N "$1" 2>/dev/null | head -1 | awk -F'\t' -v n="$2" '{print $n}'
}

echo "→ systemd $(systemctl --version | head -1 | awk '{print $2}'), kernel $(uname -r), user manager $(systemctl --user is-system-running 2>&1)"

# ── setup: a backend per account, a clean slate, a log level that shows hand-offs
for u in "$AUTH_P $URL_P" "$AUTH_S $URL_S"; do
    set -- $u
    for _ in $(seq 1 30); do
        [ "$(curl -s -o /dev/null -w '%{http_code}' -u "$1" -X PROPFIND -H 'Depth: 0' "$2")" = 207 ] && break
        sleep 1
    done
done
for pair in "$AUTH_P|$URL_P|primary-content|only-primary.txt" "$AUTH_S|$URL_S|second-content|only-second.txt"; do
    IFS='|' read -r a u c f <<<"$pair"
    curl -s -u "$a" -X MKCOL "${u}hold/" -o /dev/null
    printf '%s' "$c" | curl -s -u "$a" -T - "${u}hold/r.txt" -o /dev/null
    printf '%s' "$c" | curl -s -u "$a" -T - "${u}${f}" -o /dev/null
done
systemctl --user set-environment RUST_LOG=info
systemctl --user reset-failed "$UP" "$US" 2>/dev/null
systemctl --user stop "$UP" "$US" 2>/dev/null
# test.sh may have left the primary's config different from the one it shipped with.
grep -q '^password:' "$HOME/.config/ncrs/config.yaml" || { echo 'FAIL: the primary config has no password'; exit 1; }
[ -f "$CFG_S" ] || { echo "FAIL: $CFG_S missing"; exit 1; }
[ -f /usr/lib/systemd/user/ncrs@.service ] || { echo 'FAIL: the ncrs@.service template is not installed'; exit 1; }

echo "→ 0. the template unit"
[ "$(systemctl --user show -p ExecStart --value "$US" | grep -o 'argv\[\]=[^;]*' | sed 's/ *$//')" = 'argv[]=/usr/bin/ncrs --account second' ] \
    && ok "ncrs@second.service runs 'ncrs --account second'" \
    || no "ExecStart of $US is '$(systemctl --user show -p ExecStart --value "$US")'"
for p in NotifyAccess FileDescriptorStoreMax FileDescriptorStorePreserve Restart WatchdogUSec StartLimitBurst; do
    [ "$(prop "$UP" "$p")" = "$(prop "$US" "$p")" ] && ok "template: $p matches ncrs.service ($(prop "$US" "$p"))" \
        || no "template: $p is '$(prop "$US" "$p")', ncrs.service has '$(prop "$UP" "$p")'"
done
systemctl --user is-enabled "$US" >/dev/null 2>&1 && no "$US is enabled by default" || ok "no instance is enabled by default"

echo "→ 1. both instances start: two mounts, two fd stores, two sockets"
mark "$UP"; mark "$US"
systemctl --user start "$UP"
systemctl --user start "$US"
if ! wait_up "$UP" "$MP" || ! wait_up "$US" "$MS"; then
    no "start: a mount never appeared, or an fd store never got its connection"
    show "$UP"; show "$US"
    echo; echo "systemd two-instance e2e: ${PASS} passed, ${FAIL} failed"; exit 1
fi
pp="$(prop "$UP" MainPID)"; ps="$(prop "$US" MainPID)"
ok "start: ncrs.service pid ${pp} on ${MP}, ${US} pid ${ps} on ${MS}; one fd store entry each"
[ "$pp" != "$ps" ] && [ "$(prop "$UP" InvocationID)" != "$(prop "$US" InvocationID)" ] \
    && ok "start: two different processes and invocations" || no "start: the two units share a process"
wait_log "$UP" "kept in the systemd fd store" 5 && quote "$UP" "kept in the systemd fd store"
wait_log "$US" "kept in the systemd fd store" 5 && quote "$US" "kept in the systemd fd store"
SOCK_P="$XDG_RUNTIME_DIR/ncrs.sock"; SOCK_S="$XDG_RUNTIME_DIR/ncrs-${ACC}.sock"
[ -S "$SOCK_P" ] && [ -S "$SOCK_S" ] && ok "start: sockets ncrs.sock and ncrs-${ACC}.sock both exist" \
    || no "start: sockets missing: $(ls "$XDG_RUNTIME_DIR" | grep ncrs | tr '\n' ' ')"
[ "$(hello_field "$SOCK_P" 6)" = default ] && ok "start: the primary's HELLO names account 'default'" \
    || no "start: the primary's HELLO says account '$(hello_field "$SOCK_P" 6)'"
[ "$(hello_field "$SOCK_S" 6)" = "$ACC" ] && ok "start: the secondary's HELLO names account '$ACC'" \
    || no "start: the secondary's HELLO says account '$(hello_field "$SOCK_S" 6)'"
[ "$(hello_field "$SOCK_P" 4)" = "$MP" ] && [ "$(hello_field "$SOCK_S" 4)" = "$MS" ] \
    && ok "start: each HELLO names its own mount point" || no "start: HELLO mount points differ from the configs"
[ "$(bounded 10 ls "$MP" | sort | tr '\n' ' ')" = "hold only-primary.txt " ] \
    && ok "start: ${MP} lists only the primary's files" || no "start: ${MP} lists '$(bounded 10 ls "$MP" | tr '\n' ' ')'"
[ "$(bounded 10 ls "$MS" | sort | tr '\n' ' ')" = "hold only-second.txt " ] \
    && ok "start: ${MS} lists only the secondary's files" || no "start: ${MS} lists '$(bounded 10 ls "$MS" | tr '\n' ' ')'"
exec 7>"$MP/hold/w.txt"; exec 8<"$MP/hold/r.txt"
exec 3>"$MS/hold/w.txt"; exec 4<"$MS/hold/r.txt"
err="$(fd_write p0- 7)" && err2="$(fd_write s0- 3)" \
    && ok "start: a writer and a reader are open on each mount; part 0 written" || no "start: cannot write part 0 (${err:-}${err2:-})"
# Each mount's writes reach its own server and no other.
printf 'only-here' > "$MP/hold/mine.txt"; printf 'only-here-too' > "$MS/hold/mine.txt"
for _ in $(seq 1 30); do
    [ "$(dav_get "$AUTH_P" "$URL_P" hold/mine.txt)" = only-here ] && [ "$(dav_get "$AUTH_S" "$URL_S" hold/mine.txt)" = only-here-too ] && break
    sleep 1
done
[ "$(dav_get "$AUTH_P" "$URL_P" hold/mine.txt)" = only-here ] && [ "$(dav_get "$AUTH_S" "$URL_S" hold/mine.txt)" = only-here-too ] \
    && ok "isolation: a file written on each mount reached its own server, with its own content" \
    || no "isolation: the backends hold '$(dav_get "$AUTH_P" "$URL_P" hold/mine.txt)' / '$(dav_get "$AUTH_S" "$URL_S" hold/mine.txt)'"
caches="$(ls -d "$HOME"/.cache/ncrs/*/ 2>/dev/null | wc -l)"
[ "$caches" -ge 2 ] && ok "isolation: $caches separate cache directories under ~/.cache/ncrs" \
    || no "isolation: $caches cache directories under ~/.cache/ncrs, want at least 2"

echo "→ 2. systemctl --user restart ncrs@second: the primary does not notice"
mark "$UP"; mark "$US"; sp="$(snap "$UP")"; s1="$(prop "$US" MainPID)"
systemctl --user restart "$US"
if wait_new_pid "$US" "$s1" 30 && wait_log "$US" "took over FUSE connection .* from the systemd fd store" 30 \
    && since "$US" | grep -q "SIGTERM: drained; exact handle snapshot written" \
    && wait_log "$US" "handoff: restored .* \([1-9][0-9]* exact" 10; then
    ok "restart: ${US} MainPID ${s1} → $(prop "$US" MainPID); drained, took its connection from its fd store, restored its write handle"
    quote "$US" "SIGTERM: drained"; quote "$US" "handoff: restored"
else
    no "restart: the secondary's connection or handle state did not reach its next daemon"; show "$US"
fi
held_s "restart" "s1-"
untouched "restart" "$UP" "$sp"
held_p "restart" "p1-"

echo "→ 3. kill -9 the primary: only the primary restarts"
mark "$UP"; mark "$US"; ss="$(snap "$US")"; p1="$(prop "$UP" MainPID)"; n1="$(prop "$UP" NRestarts)"
kill -9 "$p1"
if wait_new_pid "$UP" "$p1" 30 && wait_log "$UP" "took over FUSE connection .* from the systemd fd store" 30 \
    && wait_log "$UP" "handoff: restored .* \(0 exact, 0 failed, 0 lost\)" 10 \
    && [ "$(prop "$UP" NRestarts)" = $((n1 + 1)) ]; then
    ok "crash: ${UP} NRestarts ${n1} → $(prop "$UP" NRestarts), MainPID ${p1} → $(prop "$UP" MainPID), connection back via LISTEN_FDS"
else
    no "crash: no restarted primary took its connection over"; show "$UP"
fi
held_p "crash" "p2-"
untouched "crash" "$US" "$ss"
held_s "crash" "s2-"

echo "→ 4. kill -9 the secondary: only the secondary restarts"
mark "$UP"; mark "$US"; sp="$(snap "$UP")"; s2="$(prop "$US" MainPID)"; m2="$(prop "$US" NRestarts)"
kill -9 "$s2"
if wait_new_pid "$US" "$s2" 30 && wait_log "$US" "took over FUSE connection .* from the systemd fd store" 30 \
    && wait_log "$US" "handoff: restored .* \(0 exact, 0 failed, 0 lost\)" 10 \
    && [ "$(prop "$US" NRestarts)" = $((m2 + 1)) ]; then
    ok "crash: ${US} NRestarts ${m2} → $(prop "$US" NRestarts), MainPID ${s2} → $(prop "$US" MainPID), connection back via LISTEN_FDS"
else
    no "crash: no restarted secondary took its connection over"; show "$US"
fi
held_s "crash" "s3-"
untouched "crash" "$UP" "$sp"
held_p "crash" "p3-"

echo "→ 5. watchdog: a frozen secondary is killed by systemd; the primary keeps serving meanwhile"
# A drop-in on the instance alone shortens its 90 s WatchdogSec; LimitCORE=0 keeps
# the SIGABRT from writing a core of a 100 MB daemon through the host's core_pattern.
mkdir -p "$DROPIN_S"
printf '[Service]\nWatchdogSec=10\nLimitCORE=0\n' > "$DROPIN_S/watchdog.conf"
systemctl --user daemon-reload
systemctl --user reset-failed "$US"
mark "$UP"; mark "$US"; s3="$(prop "$US" MainPID)"
systemctl --user restart "$US"
if wait_new_pid "$US" "$s3" 30 && wait_log "$US" "took over FUSE connection .* from the systemd fd store" 30 \
    && [ "$(prop "$US" WatchdogUSec)" = 10s ] && [ "$(prop "$UP" WatchdogUSec)" = 1min\ 30s ]; then
    ok "watchdog: ${US} restarted with WatchdogUSec=$(prop "$US" WatchdogUSec), ncrs.service still has $(prop "$UP" WatchdogUSec)"
else
    no "watchdog: the per-instance watchdog drop-in did not apply as expected (secondary $(prop "$US" WatchdogUSec), primary $(prop "$UP" WatchdogUSec))"; show "$US"
fi
mark "$UP"; mark "$US"; sp="$(snap "$UP")"; s4="$(prop "$US" MainPID)"; m4="$(prop "$US" NRestarts)"
kill -STOP "$s4"
stopped_at=$(date +%s)
# While the secondary is frozen the primary answers at once, and so does a write on it.
t0=$(date +%s)
bounded 10 ls "$MP/hold" >/dev/null 2>&1 && printf 'x' > "$MP/hold/during-freeze.txt" 2>/dev/null \
    && ok "watchdog: during the freeze the primary mount lists and writes ($(($(date +%s) - t0)) s)" \
    || no "watchdog: the primary mount did not answer while the secondary was frozen"
( bounded 90 mkdir "$MS/hold/frozen-dir" 2>"$T/mkdir.err"; echo $? > "$T/mkdir.rc" ) &
md=$!
wait "$md"
if wait_new_pid "$US" "$s4" 30 && wait_log "$US" "Failed with result 'watchdog'" 5 \
    && since "$US" | grep -q "asked the kernel to resend requests the previous daemon left unanswered" \
    && [ "$(prop "$US" NRestarts)" = $((m4 + 1)) ]; then
    ok "watchdog: ${US} pid ${s4} frozen, killed by systemd and restarted (NRestarts ${m4} → $(prop "$US" NRestarts)) $(($(date +%s) - stopped_at)) s after the freeze; pid $(prop "$US" MainPID) had the kernel resend"
    quote "$US" "Failed with result 'watchdog'"; quote "$US" "asked the kernel to resend"
else
    no "watchdog: the frozen secondary was not replaced by one that resent its requests"; show "$US"
fi
[ "$(cat "$T/mkdir.rc")" = 0 ] && bounded 10 test -d "$MS/hold/frozen-dir" \
    && ok "watchdog: a mkdir issued on the secondary during the freeze ran exactly once" \
    || no "watchdog: the mkdir issued during the freeze failed (rc $(cat "$T/mkdir.rc"): $(cat "$T/mkdir.err"))"
held_s "watchdog" "s4-"
untouched "watchdog" "$UP" "$sp"
held_p "watchdog" "p4-"
rm -f "$DROPIN_S/watchdog.conf"; rmdir "$DROPIN_S" 2>/dev/null; systemctl --user daemon-reload

# Everything written through the secondary's descriptors since step 1 reached ITS
# backend in order, across its restart, crash and freeze; closing them commits the
# upload, so they go before the stop below.
exec 3>&-; exec 4<&-
want_s="$(printf 's0-s1-s2-s3-s4-' | sha)"
for _ in $(seq 1 90); do [ "$(dav_get "$AUTH_S" "$URL_S" hold/w.txt | sha)" = "$want_s" ] && break; sleep 1; done
[ "$(dav_get "$AUTH_S" "$URL_S" hold/w.txt | sha)" = "$want_s" ] \
    && ok "everything written on the secondary across its restart, crash and freeze reached its backend in order" \
    || no "the secondary's file is wrong on its backend: '$(dav_get "$AUTH_S" "$URL_S" hold/w.txt | head -c 80)'"
[ "$(dav_code "$AUTH_S" "$URL_S" hold/during-freeze.txt)" = 404 ] \
    && ok "the file written on the primary during the secondary's freeze is not on the secondary's backend" \
    || no "during-freeze.txt leaked onto the secondary's backend"

echo "→ 6. systemctl --user stop ncrs@second: the primary keeps its mount and files"
exec 5>"$MS/hold/after-stop.txt"
mark "$UP"; mark "$US"; sp="$(snap "$UP")"
systemctl --user stop "$US"
[ "$(prop "$US" ActiveState)" = inactive ] && [ "$(prop "$US" NFileDescriptorStore)" = 0 ] \
    && ok "stop: ${US} ActiveState=inactive, its fd store dropped" || no "stop: $(state "$US")"
enotconn "stop: a stat of the secondary's mount" stat "$MS/hold"
enotconn "stop: a held descriptor's write on the secondary" bash -c 'printf x >&5'
[ -z "$(hello_field "$SOCK_S" 6)" ] && ok "stop: nothing answers on the secondary's socket any more" || no "stop: ${SOCK_S} still answers"
untouched "stop" "$UP" "$sp"
held_p "stop" "p5-"
[ -S "$SOCK_P" ] && ok "stop: the primary's socket is still there" || no "stop: the primary's socket vanished"
exec 5>&-

echo "→ 7. the secondary comes back by itself, then the primary is stopped"
systemctl --user reset-failed "$US" 2>/dev/null
mark "$UP"; mark "$US"
systemctl --user start "$US"
for _ in $(seq 1 30); do [ "$(bounded 5 cat "$MS/hold/r.txt" 2>/dev/null)" = second-content ] && break; sleep 1; done
[ "$(bounded 5 cat "$MS/hold/r.txt" 2>/dev/null)" = second-content ] && [ "$(prop "$US" ActiveState)" = active ] \
    && ok "restart after stop: ${US} runs again (pid $(prop "$US" MainPID)) and its mount serves files" \
    || { no "restart after stop: the secondary's mount did not come back"; show "$US"; }
# The primary's descriptors go first: closing them commits their upload, as in test.sh.
exec 7>&-; exec 8<&-
mark "$UP"; mark "$US"; ss="$(snap "$US")"
systemctl --user stop "$UP"
[ "$(prop "$UP" ActiveState)" = inactive ] && [ "$(prop "$UP" NFileDescriptorStore)" = 0 ] \
    && ok "stop: ${UP} ActiveState=inactive, its fd store dropped" || no "stop: $(state "$UP")"
enotconn "stop: a stat of the primary's mount" stat "$MP/hold"
untouched "stop" "$US" "$ss"
[ "$(bounded 5 cat "$MS/hold/r.txt" 2>/dev/null)" = second-content ] \
    && ok "stop: the secondary's mount still serves files with the primary stopped" \
    || no "stop: the secondary's mount does not answer"

# The primary's writes across the secondary's restart, crash, freeze and stop
# reached the primary's backend in order, and nothing of them is on the other one.
want_p="$(printf 'p0-p1-p2-p3-p4-p5-' | sha)"
for _ in $(seq 1 90); do [ "$(dav_get "$AUTH_P" "$URL_P" hold/w.txt | sha)" = "$want_p" ] && break; sleep 1; done
[ "$(dav_get "$AUTH_P" "$URL_P" hold/w.txt | sha)" = "$want_p" ] \
    && ok "everything written on the primary across the secondary's restart, crash, freeze and stop reached its backend in order" \
    || no "the primary's file is wrong on its backend: '$(dav_get "$AUTH_P" "$URL_P" hold/w.txt | head -c 80)'"
[ "$(dav_get "$AUTH_P" "$URL_P" hold/during-freeze.txt)" = x ] \
    && ok "the file written on the primary during the secondary's freeze is on the primary's backend" \
    || no "during-freeze.txt is missing from the primary's backend"

systemctl --user stop "$US" 2>/dev/null
echo
echo "systemd two-instance e2e: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" -eq 0 ]
