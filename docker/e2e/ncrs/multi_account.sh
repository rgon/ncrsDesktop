#!/usr/bin/env bash
# Scenarios 38-42: two accounts side by side. Sourced by scenarios.sh (after scenario 37, or
# alone with E2E_ONLY=multi_account), so it shares ok/no, PASS/FAIL, sha, $MOUNT, $URL, $U, $P
# with it. Not runnable on its own.
#
# The primary account is the daemon the entrypoint mounted at $MOUNT (config
# ~/.config/ncrs/config.yaml, socket ncrs.sock). The secondary is `ncrs --account second`:
# its config is ~/.config/ncrs/accounts/second.yaml, in the same config directory (so the
# daemons see one another's configuration, as they do on a desktop), its socket is
# ncrs-second.sock next to the primary's, and it mounts a second WebDAV server (the
# `webdav2` service: another host, another user, its own files) at /mnt/ncrs-second.
#
# The secondary reaches that server through chunkdav.py on loopback. The proxy is the fault
# point for that account alone: iptables on its port cuts the secondary and nothing else
# (scenario 40), it answers 5xx to chosen writes, and it plays the server that revokes the
# account and asks for a remote wipe (scenario 42). The scenarios read the second server
# directly, not through the proxy, so a fault there cannot hide a result.

MA_HOST2="${SECOND_HOST:-}"
MA_U2="${SECOND_USER:-seconduser}"
MA_P2="${SECOND_PASS:-secondpass}"
MA_PORT=8098
MA_MOUNT=/mnt/ncrs-second
MA_CFG_DIR="$HOME/.config/ncrs/accounts"
MA_CFG="$MA_CFG_DIR/second.yaml"
MA_NLOG=/tmp/ncrs-second.log
MA_PLOG=/tmp/chunkdav-second.log
MA_WIPE_FLAG=/tmp/second.wipe
MA_URL2="http://127.0.0.1:${MA_PORT}/remote.php/dav/files/${MA_U2}/"
MA_DIRECT="http://${MA_HOST2}/remote.php/dav/files/${MA_U2}/"
MA_DAEMON=""
MA_PROXY=""
# What the daemons name their cache dir after their URL (url_to_dir_name in ncrs_core).
ma_cache_dir() { printf '%s/ncrs/%s' "${XDG_CACHE_HOME:-$HOME/.cache}" "$(printf '%s' "$1" | sed 's/[^A-Za-z0-9.-]/_/g')"; }
MA_CACHE1="$(ma_cache_dir "$URL")"
MA_CACHE2="$(ma_cache_dir "$MA_URL2")"

ma_logs1() { cat "${NCRS_LOG:-/tmp/ncrs.log}" /tmp/ncrs_restart19.log 2>/dev/null; }
ma_hello() { printf 'HELLO e2e 3\n' | timeout 10 nc -U -N "$1" 2>/dev/null | head -1; }
ma_sock1() { ls "${XDG_RUNTIME_DIR:-/nonexistent}/ncrs.sock" /tmp/ncrs-"$(id -u)"/ncrs.sock 2>/dev/null | head -1; }

# <mount> <path>: the sha of a file on a mount, MISSING when it is not there (never blocks long).
ma_mount_sha() { [ -f "$1/$2" ] && timeout -s KILL 30 sha256sum "$1/$2" 2>/dev/null | awk '{print $1}' || echo MISSING; }
ma_wait_mount() {   # <mount> <path> <sha> [seconds]
    for _ in $(seq 1 "${4:-45}"); do
        [ "$(ma_mount_sha "$1" "$2")" = "$3" ] && return 0
        timeout -s KILL 10 ls "$1/$(dirname "$2")" >/dev/null 2>&1
        sleep 1
    done
    return 1
}
ma_dav_sha() { curl -s -u "$2:$3" "$1$4" | sha; }                                      # <base> <user> <pass> <path>
ma_dav_code() { curl -s -o /dev/null -w '%{http_code}' -u "$2:$3" "$1$4"; }
ma_wait_dav() {   # <base> <user> <pass> <path> <sha> [seconds]
    for _ in $(seq 1 "${6:-45}"); do
        [ "$(ma_dav_sha "$1" "$2" "$3" "$4")" = "$5" ] && return 0
        sleep 1
    done
    return 1
}
# One backend each: B1 = the primary's server, B2 = the secondary's.
b1_sha() { ma_dav_sha "$URL" "$U" "$P" "$1"; }
b2_sha() { ma_dav_sha "$MA_DIRECT" "$MA_U2" "$MA_P2" "$1"; }
b1_code() { ma_dav_code "$URL" "$U" "$P" "$1"; }
b2_code() { ma_dav_code "$MA_DIRECT" "$MA_U2" "$MA_P2" "$1"; }
b1_wait() { ma_wait_dav "$URL" "$U" "$P" "$1" "$2" "${3:-45}"; }
b2_wait() { ma_wait_dav "$MA_DIRECT" "$MA_U2" "$MA_P2" "$1" "$2" "${3:-45}"; }
m1_wait() { ma_wait_mount "$MOUNT" "$1" "$2" "${3:-45}"; }
m2_wait() { ma_wait_mount "$MA_MOUNT" "$1" "$2" "${3:-45}"; }

ma_start() {   # starts the secondary, waits for its mount
    : >> "$MA_NLOG"
    RUST_LOG="${RUST_LOG:-info}" ncrs --account second >>"$MA_NLOG" 2>&1 &
    MA_DAEMON=$!
    for _ in $(seq 1 60); do
        mountpoint -q "$MA_MOUNT" && return 0
        kill -0 "$MA_DAEMON" 2>/dev/null || return 1
        sleep 1
    done
    return 1
}
ma_write_config() {   # <file> <url> <user> <pass> <mount>
    mkdir -p "$(dirname "$1")"
    cat > "$1" <<CFG
url: "$2"
username: "$3"
password: "$4"
user: "$3"
mount_point: "$5"
allow_insecure_http: true
http3: false
optimistic_listing: false
auto_keep_cached_files: false
CFG
}
ma_primary_pid() { pgrep -f -- "ncrs --config $HOME/.config/ncrs/config.yaml" | head -1; }
ma_teardown() {
    iptables -D OUTPUT -p tcp -d 127.0.0.1 --dport "$MA_PORT" -j REJECT --reject-with tcp-reset 2>/dev/null || true
    [ -n "$MA_DAEMON" ] && kill "$MA_DAEMON" 2>/dev/null
    fusermount3 -u "$MA_MOUNT" 2>/dev/null || umount "$MA_MOUNT" 2>/dev/null
    [ -n "$MA_PROXY" ] && kill "$MA_PROXY" 2>/dev/null
    [ -n "$MA_DAEMON" ] && wait "$MA_DAEMON" 2>/dev/null
    [ -n "$MA_PROXY" ] && wait "$MA_PROXY" 2>/dev/null
    # The primary's config directory must not keep accounts the later scenarios would then see.
    rm -f "$MA_CFG" "$MA_CFG_DIR/third.yaml"
    rmdir "$MA_CFG_DIR" 2>/dev/null
    rm -rf "$MA_CACHE2" "$MA_WIPE_FLAG" /tmp/ma.* "$MA_MOUNT" /mnt/ncrs-third
}

echo "→ 38. TWO ACCOUNTS side by side — independent mounts, caches and sockets, each answering as itself"
MA_READY=0
if [ -z "$MA_HOST2" ]; then
    no "setup: no second WebDAV server (SECOND_HOST unset; the compose file defines webdav2)"
else
    : > "$MA_PLOG"; rm -f "$MA_WIPE_FLAG"
    python3 /e2e/chunkdav.py "$MA_PORT" "$MA_HOST2" "$MA_PLOG" \
        --wipe-file "$MA_WIPE_FLAG" --fail-write "five-xx:503:2" 2>/tmp/chunkdav-second.err &
    MA_PROXY=$!
    for _ in $(seq 1 20); do
        curl -s -o /dev/null -u "$MA_U2:$MA_P2" -X PROPFIND -H 'Depth: 0' "$MA_URL2" && break
        sleep 0.5
    done
    mkdir -p "$MA_MOUNT"
    MA_PRIMARY_PID="$(ma_primary_pid)"
    MA_SOCK1="$(ma_sock1)"
    MA_SOCK2="$(dirname "${MA_SOCK1:-/nonexistent/x}")/ncrs-second.sock"
    MA_CFG1_SUM="$(cksum < "$HOME/.config/ncrs/config.yaml")"
    ma_write_config "$MA_CFG" "$MA_URL2" "$MA_U2" "$MA_P2" "$MA_MOUNT"
    if ma_start; then
        MA_READY=1
    else
        no "setup: the second account's daemon did not mount $MA_MOUNT"
        tail -20 "$MA_NLOG" | sed 's/^/    /'
    fi
fi

if [ "$MA_READY" = 1 ]; then
    mountpoint -q "$MOUNT" && mountpoint -q "$MA_MOUNT" && ok "both accounts are mounted at once ($MOUNT and $MA_MOUNT)" \
        || no "not both mounted (primary: $(mountpoint -q "$MOUNT" && echo yes || echo no), second: $(mountpoint -q "$MA_MOUNT" && echo yes || echo no))"

    # Each account writes, and the bytes arrive on its own server and nowhere else. The same
    # file name on both with different content is the sharpest test of two accounts mixed up.
    MA_A="primary-only $(date +%s%N)"; MA_B="second-only $(date +%s%N)"
    MA_S1="same name, primary $(date +%s%N)"; MA_S2="same name, second $(date +%s%N)"
    printf '%s' "$MA_A" > "$MOUNT/ma-primary.txt";  printf '%s' "$MA_B" > "$MA_MOUNT/ma-second.txt"
    printf '%s' "$MA_S1" > "$MOUNT/ma-same.txt";    printf '%s' "$MA_S2" > "$MA_MOUNT/ma-same.txt"
    mkdir -p "$MOUNT/ma-dir" "$MA_MOUNT/ma-dir"
    printf 'nested primary' > "$MOUNT/ma-dir/n.txt"; printf 'nested second' > "$MA_MOUNT/ma-dir/n.txt"
    WA="$(printf '%s' "$MA_A" | sha)"; WB="$(printf '%s' "$MA_B" | sha)"
    WS1="$(printf '%s' "$MA_S1" | sha)"; WS2="$(printf '%s' "$MA_S2" | sha)"
    m1_wait ma-primary.txt "$WA" && b1_wait ma-primary.txt "$WA" \
        && ok "the primary's file is on its mount and its server" || no "the primary's file was lost (mount: $(ma_mount_sha "$MOUNT" ma-primary.txt))"
    m2_wait ma-second.txt "$WB" && b2_wait ma-second.txt "$WB" \
        && ok "the second account's file is on its mount and its server" || no "the second account's file was lost (mount: $(ma_mount_sha "$MA_MOUNT" ma-second.txt))"
    [ "$(b1_code ma-second.txt)" = 404 ] && [ "$(b2_code ma-primary.txt)" = 404 ] \
        && ok "neither file reached the other account's server" \
        || no "a file crossed to the other account's server (primary server has second's: HTTP $(b1_code ma-second.txt); second server has primary's: HTTP $(b2_code ma-primary.txt))"
    [ ! -e "$MOUNT/ma-second.txt" ] && [ ! -e "$MA_MOUNT/ma-primary.txt" ] \
        && ok "neither file shows on the other account's mount" || no "a file shows on the other account's mount"
    m1_wait ma-same.txt "$WS1" && m2_wait ma-same.txt "$WS2" && b1_wait ma-same.txt "$WS1" && b2_wait ma-same.txt "$WS2" \
        && ok "one file name on both accounts keeps each account's own content, on the mounts and the servers" \
        || no "the file named the same on both accounts got mixed up (mounts: $(ma_mount_sha "$MOUNT" ma-same.txt | cut -c1-8) / $(ma_mount_sha "$MA_MOUNT" ma-same.txt | cut -c1-8), servers: $(b1_sha ma-same.txt | cut -c1-8) / $(b2_sha ma-same.txt | cut -c1-8), want $(echo "$WS1" | cut -c1-8) / $(echo "$WS2" | cut -c1-8))"
    WN1="$(printf 'nested primary' | sha)"; WN2="$(printf 'nested second' | sha)"
    b1_wait ma-dir/n.txt "$WN1" && b2_wait ma-dir/n.txt "$WN2" \
        && ok "directories of the same name are separate too (a nested file reached its own server)" || no "the nested files were lost or crossed"

    # Sockets and the answer to HELLO
    if [ -S "$MA_SOCK1" ] && [ -S "$MA_SOCK2" ] && [ "$MA_SOCK1" != "$MA_SOCK2" ]; then
        ok "two IPC sockets: $(basename "$MA_SOCK1") and $(basename "$MA_SOCK2")"
    else
        no "expected two distinct sockets, got '${MA_SOCK1:-none}' and '$MA_SOCK2' ($(ls "$(dirname "${MA_SOCK1:-/nonexistent/x}")" 2>/dev/null | tr '\n' ' '))"
    fi
    H1="$(ma_hello "$MA_SOCK1")"; H2="$(ma_hello "$MA_SOCK2")"
    # OK <proto> <version> <mount> <capabilities> <account-id>
    [ "$(printf '%s' "$H1" | cut -f1)" = OK ] && [ "$(printf '%s' "$H1" | cut -f4)" = "$MOUNT" ] && [ "$(printf '%s' "$H1" | cut -f6)" = default ] \
        && ok "the primary's socket answers HELLO with its own mount point and account 'default'" \
        || no "primary HELLO: '$H1'"
    [ "$(printf '%s' "$H2" | cut -f1)" = OK ] && [ "$(printf '%s' "$H2" | cut -f4)" = "$MA_MOUNT" ] && [ "$(printf '%s' "$H2" | cut -f6)" = second ] \
        && ok "the second account's socket answers HELLO with its own mount point and account 'second'" \
        || no "second HELLO: '$H2'"
    printf '%s' "$H1" | cut -f5 | grep -q 'accounts' && printf '%s' "$H2" | cut -f5 | grep -q 'accounts' \
        && ok "both advertise the 'accounts' capability" || no "the accounts capability is missing from a HELLO reply"
    # A path under each mount is the account's own to the IPC that every client asks.
    [ "$(printf 'STATUS %s\n' "$MA_MOUNT/ma-second.txt" | timeout 10 nc -U -N "$MA_SOCK2" 2>/dev/null | head -1)" != "" ] \
        && ok "the second account's daemon answers STATUS for a file on its own mount" || no "no STATUS answer from the second account's daemon"

    # Separate caches and configs
    if [ -d "$MA_CACHE1" ] && [ -d "$MA_CACHE2" ] && [ "$MA_CACHE1" != "$MA_CACHE2" ]; then
        ok "separate cache directories ($(basename "$MA_CACHE1") and $(basename "$MA_CACHE2"))"
    else
        no "cache directories: primary $MA_CACHE1 ($([ -d "$MA_CACHE1" ] && echo exists || echo missing)), second $MA_CACHE2 ($([ -d "$MA_CACHE2" ] && echo exists || echo missing)); have: $(ls "$HOME/.cache/ncrs" 2>/dev/null | tr '\n' ' ')"
    fi
    [ "$(cksum < "$HOME/.config/ncrs/config.yaml")" = "$MA_CFG1_SUM" ] && grep -q "^username: \"$MA_U2\"" "$MA_CFG" && ! grep -q "$MA_U2" "$HOME/.config/ncrs/config.yaml" \
        && ok "the second account lives in accounts/second.yaml; the primary's config is untouched" \
        || no "the configs mixed: primary config changed or holds the second account"
fi

echo "→ 39. KILL -9 of one account's daemon while the other keeps writing — nothing lost on either"
if [ "$MA_READY" = 1 ]; then
    MA_K="kill-seed $(date +%s%N)"; printf '%s' "$MA_K" > "$MA_MOUNT/ma-seed.txt"; WK="$(printf '%s' "$MA_K" | sha)"
    b2_wait ma-seed.txt "$WK" || no "setup: the second account's seed file never reached its server"
    # Wait for the daemon's own bookkeeping too: the server has the bytes a moment before the
    # daemon has handled its PUT response.
    sleep 3
    MA_PRIMARY_PID="$(ma_primary_pid)"
    rm -f /tmp/ma.writer.rc; : > /tmp/ma.writer.rc
    # The primary writes one file a second for 15 s: from before the kill until after the
    # second account is back. Every write's exit status is kept.
    (
        for i in $(seq 1 15); do
            printf 'kill-run %s %s' "$i" "$(date +%s%N)" > "$MOUNT/ma-run-$i.txt"; echo "$i $?" >> /tmp/ma.writer.rc
            sleep 1
        done
    ) &
    MA_WRITER=$!
    sleep 3
    kill -9 "$MA_DAEMON" 2>/dev/null; wait "$MA_DAEMON" 2>/dev/null
    echo "    (second account's daemon killed with SIGKILL)"
    # Its mount is now a dead one; the primary's must not notice.
    timeout -s KILL 20 ls "$MA_MOUNT" >/dev/null 2>&1 && dead="answers" || dead="is dead"
    mountpoint -q "$MOUNT" && [ -n "$(ma_primary_pid)" ] && [ "$(ma_primary_pid)" = "$MA_PRIMARY_PID" ] \
        && ok "the primary's daemon and mount are untouched by the kill (the second mount $dead)" \
        || no "the primary was disturbed by the other account's kill"
    sleep 4
    fusermount3 -uz "$MA_MOUNT" 2>/dev/null || umount -l "$MA_MOUNT" 2>/dev/null
    if ma_start; then
        ok "the second account's daemon starts again over the dead mount"
    else
        no "the second account's daemon did not come back after SIGKILL"
        tail -20 "$MA_NLOG" | sed 's/^/    /'
    fi
    wait "$MA_WRITER" 2>/dev/null
    bad="$(awk '$2 != 0 {print $1}' /tmp/ma.writer.rc | tr '\n' ' ')"
    [ "$(wc -l < /tmp/ma.writer.rc)" = 15 ] && [ -z "$bad" ] \
        && ok "all 15 writes on the primary succeeded while the other daemon was dying and restarting" \
        || no "primary writes failed during the other account's crash: ${bad:-count $(wc -l < /tmp/ma.writer.rc)}"
    lost=0
    for i in $(seq 1 15); do
        want="$(ma_mount_sha "$MOUNT" "ma-run-$i.txt")"
        [ "$want" != MISSING ] && b1_wait "ma-run-$i.txt" "$want" 60 || lost=$((lost + 1))
    done
    [ "$lost" = 0 ] && ok "all 15 files written on the primary meanwhile are on its mount and its server" \
        || no "$lost/15 primary files were lost or differ on the server (data loss)"
    m2_wait ma-seed.txt "$WK" 60 && b2_wait ma-seed.txt "$WK" \
        && ok "the second account's file from before the kill is intact on its mount and server after the restart" \
        || no "the second account lost its seed file across SIGKILL (mount: $(ma_mount_sha "$MA_MOUNT" ma-seed.txt | cut -c1-8))"
    MA_N="after-restart $(date +%s%N)"; printf '%s' "$MA_N" > "$MA_MOUNT/ma-after.txt"; WNN="$(printf '%s' "$MA_N" | sha)"
    m2_wait ma-after.txt "$WNN" && b2_wait ma-after.txt "$WNN" 60 \
        && ok "the restarted second account writes and uploads again" || no "the restarted second account cannot write"
    leak=0
    for i in $(seq 1 15); do [ "$(b2_code "ma-run-$i.txt")" = 404 ] || leak=$((leak + 1)); done
    [ "$(b1_code ma-seed.txt)" = 404 ] && [ "$(b1_code ma-after.txt)" = 404 ] && [ "$leak" = 0 ] \
        && ok "no file crossed between the two servers during the crash and the restart" \
        || no "files crossed between the servers ($leak of the primary's runs on the second server)"
    H2="$(ma_hello "$MA_SOCK2")"
    [ "$(printf '%s' "$H2" | cut -f6)" = second ] && [ "$(printf '%s' "$(ma_hello "$MA_SOCK1")" | cut -f6)" = default ] \
        && ok "both sockets still answer as their own account after the restart" || no "HELLO after the restart: '$H2'"
else
    no "setup: the two accounts did not come up (scenario 38)"
fi

echo "→ 40. ONE ACCOUNT'S SERVER DOWN, or answering 5xx — the other account is unaffected"
if [ "$MA_READY" = 1 ]; then
    # 5xx first: the proxy answers 503 to the first two writes of a file named five-xx*.
    MA_X="five-xx $(date +%s%N)"; WX="$(printf '%s' "$MA_X" | sha)"
    printf '%s' "$MA_X" > "$MA_MOUNT/five-xx.txt"
    MA_Y="primary beside 5xx $(date +%s%N)"; WY="$(printf '%s' "$MA_Y" | sha)"
    printf '%s' "$MA_Y" > "$MOUNT/ma-beside-5xx.txt"
    m1_wait ma-beside-5xx.txt "$WY" && b1_wait ma-beside-5xx.txt "$WY" 20 \
        && ok "while the second account's uploads get 503, the primary's file is on its server within 20 s" \
        || no "the primary's upload was held up by the other account's 5xx"
    m2_wait five-xx.txt "$WX" 20 && ok "the file refused with 503 stays readable on its mount" || no "the file refused with 503 is not readable from its mount (data loss)"
    b2_wait five-xx.txt "$WX" 150 && ok "the second account's upload gets through once the 503s stop" \
        || no "the file refused with 503 never reached its server (data loss; FAILW lines: $(grep -c FAILW "$MA_PLOG"))"
    [ "$(grep -c '^FAILW' "$MA_PLOG")" -ge 1 ] && ok "the proxy did answer 5xx to the second account ($(grep -c '^FAILW' "$MA_PLOG") refused writes)" \
        || no "no 5xx was ever served, so the retry above proved nothing"
    [ "$(b1_code five-xx.txt)" = 404 ] && ok "the 5xx file is on no other server" || no "the 5xx file reached the primary's server"

    # Server down: only the second account's port is rejected.
    # A failed write flips the daemon offline before the monitor looks, so the monitor's own
    # "CONNECTIVITY lost" line is not always logged; the write's "deferred — network" is.
    DOWN_RE='CONNECTIVITY lost|deferred — network'
    LOST1="$(ma_logs1 | grep -cE "$DOWN_RE")"; LOST2="$(grep -cE "$DOWN_RE" "$MA_NLOG")"
    BACK2="$(grep -c 'CONNECTIVITY restored' "$MA_NLOG")"
    iptables -I OUTPUT -p tcp -d 127.0.0.1 --dport "$MA_PORT" -j REJECT --reject-with tcp-reset
    echo "    (second account's server unreachable: OUTPUT→127.0.0.1:${MA_PORT} rejected)"
    MA_O="written while down $(date +%s%N)"; WO="$(printf '%s' "$MA_O" | sha)"
    printf '%s' "$MA_O" > "$MA_MOUNT/ma-offline.txt"
    MA_Q="primary while the other is down $(date +%s%N)"; WQ="$(printf '%s' "$MA_Q" | sha)"
    printf '%s' "$MA_Q" > "$MOUNT/ma-while-down.txt"
    m1_wait ma-while-down.txt "$WQ" 20 && b1_wait ma-while-down.txt "$WQ" 20 \
        && ok "the primary reads and uploads as usual while the other account's server is down" \
        || no "the primary was affected by the other account's outage"
    m2_wait ma-offline.txt "$WO" 20 && ok "the second account's offline write is readable from its mount" || no "the offline write is not readable on the second account's mount (data loss)"
    for _ in $(seq 1 60); do
        [ "$(grep -cE "$DOWN_RE" "$MA_NLOG")" -gt "$LOST2" ] && break
        sleep 1
    done
    [ "$(grep -cE "$DOWN_RE" "$MA_NLOG")" -gt "$LOST2" ] && ok "the second account noticed the outage and queued the write" || no "the second account never noticed its server was down"
    sleep 5
    [ "$(ma_logs1 | grep -cE "$DOWN_RE")" = "$LOST1" ] && ok "the primary never went offline or deferred a write" \
        || no "the primary logged an outage during the other account's outage"
    [ "$(b2_code ma-offline.txt)" = 404 ] && ok "the offline write waits locally: it is not on the server that is cut off" || no "the offline write reached the server that is cut off?"
    iptables -D OUTPUT -p tcp -d 127.0.0.1 --dport "$MA_PORT" -j REJECT --reject-with tcp-reset 2>/dev/null || true
    echo "    (second account's server reachable again)"
    b2_wait ma-offline.txt "$WO" 120 && ok "the second account's offline write syncs to its server when it returns" \
        || no "the offline write never reached the second account's server (data loss)"
    [ "$(grep -c 'CONNECTIVITY restored' "$MA_NLOG")" -gt "$BACK2" ] && ok "the second account logged that connectivity was restored" || no "no 'CONNECTIVITY restored' in the second account's log"
    [ "$(b1_code ma-offline.txt)" = 404 ] && [ "$(b2_code ma-while-down.txt)" = 404 ] \
        && ok "neither outage-time file reached the wrong server" || no "an outage-time file reached the wrong server"
else
    no "setup: the two accounts did not come up (scenario 38)"
fi

echo "→ 41. A CLASHING configuration is refused — and the running accounts are not disturbed"
if [ "$MA_READY" = 1 ]; then
    MA_THIRD="$MA_CFG_DIR/third.yaml"
    MA_CFG2_SUM="$(cksum < "$MA_CFG")"
    MA_PIDS_BEFORE="$(pgrep -x ncrs | sort | tr '\n' ' ')"
    ma_refused() {   # <label> <must-contain> <must-contain>: runs `ncrs --account third`
        local out rc
        out="$(RUST_LOG="${RUST_LOG:-info}" timeout 60 ncrs --account third 2>&1)"; rc=$?
        if [ "$rc" != 0 ] && [ "$rc" != 124 ] && printf '%s' "$out" | grep -q -- "$2" && printf '%s' "$out" | grep -q -- "$3"; then
            ok "$1: refused (exit $rc) — $(printf '%s' "$out" | grep -m1 "$2" | sed 's/^ncrs: //' | cut -c1-150)"
        else
            no "$1: exit $rc, output: $(printf '%s' "$out" | tail -3 | tr '\n' '|')"
        fi
    }
    # Same mount point as the primary (a different server, so only the mount clashes).
    ma_write_config "$MA_THIRD" "http://third.invalid/remote.php/dav/files/third/" third thirdpass "$MOUNT"
    ma_refused "a third account on the primary's mount point" "cannot use mount point $MOUNT" "account 'default'"
    # A mount point inside the second account's mount.
    ma_write_config "$MA_THIRD" "http://third.invalid/remote.php/dav/files/third/" third thirdpass "$MA_MOUNT/inner"
    ma_refused "a third account mounted inside the second account's mount" "cannot use mount point $MA_MOUNT/inner" "account 'second'"
    [ ! -e "$MA_MOUNT/inner" ] && ok "nothing was created inside the second account's mount" || no "the refused account created $MA_MOUNT/inner"
    # The primary's URL (so its cache directory), on a mount point of its own.
    ma_write_config "$MA_THIRD" "$URL" "$U" "$P" /mnt/ncrs-third
    ma_refused "a third account for the primary's server URL" "same URL" "account 'default'"
    [ ! -e /mnt/ncrs-third ] && ok "the refused account created no mount point" || no "the refused account created /mnt/ncrs-third"
    # The second account's URL
    ma_write_config "$MA_THIRD" "$MA_URL2" "$MA_U2" "$MA_P2" /mnt/ncrs-third
    ma_refused "a third account for the second account's server URL" "same URL" "account 'second'"
    rm -f "$MA_THIRD"
    [ ! -S "$(dirname "$MA_SOCK1")/ncrs-third.sock" ] && ok "a refused account left no socket" || no "a refused account created ncrs-third.sock"
    [ "$(pgrep -x ncrs | sort | tr '\n' ' ')" = "$MA_PIDS_BEFORE" ] && kill -0 "$MA_DAEMON" 2>/dev/null \
        && ok "the two running daemons are the same processes as before" || no "a daemon died or was replaced (before: $MA_PIDS_BEFORE, now: $(pgrep -x ncrs | sort | tr '\n' ' '))"
    MA_R1="after clash $(date +%s%N)"; MA_R2="after clash 2 $(date +%s%N)"
    printf '%s' "$MA_R1" > "$MOUNT/ma-clash.txt"; printf '%s' "$MA_R2" > "$MA_MOUNT/ma-clash.txt"
    W1c="$(printf '%s' "$MA_R1" | sha)"; W2c="$(printf '%s' "$MA_R2" | sha)"
    m1_wait ma-clash.txt "$W1c" && b1_wait ma-clash.txt "$W1c" && m2_wait ma-clash.txt "$W2c" && b2_wait ma-clash.txt "$W2c" \
        && ok "both accounts still write and upload after the refusals" || no "an account stopped working after a refused start"
    [ "$(cksum < "$MA_CFG")" = "$MA_CFG2_SUM" ] && [ "$(cksum < "$HOME/.config/ncrs/config.yaml")" = "$MA_CFG1_SUM" ] \
        && ok "neither running account's config was touched" || no "a refused start changed a running account's config"
else
    no "setup: the two accounts did not come up (scenario 38)"
fi

echo "→ 42. REMOTE WIPE of one account — only that account's credentials and cache are cleared"
if [ "$MA_READY" = 1 ]; then
    MA_CFG1_SUM="$(cksum < "$HOME/.config/ncrs/config.yaml")"
    MA_CACHE1_FILES="$(find "$MA_CACHE1" -type f 2>/dev/null | wc -l)"
    MA_CACHE2_FILES="$(find "$MA_CACHE2" -type f 2>/dev/null | wc -l)"
    [ "$MA_CACHE1_FILES" -gt 0 ] && [ "$MA_CACHE2_FILES" -gt 0 ] \
        && ok "before the wipe both accounts have cached state (primary $MA_CACHE1_FILES files, second $MA_CACHE2_FILES)" \
        || no "setup: a cache dir is empty (primary $MA_CACHE1_FILES, second $MA_CACHE2_FILES)"
    grep -q '^password: "secondpass"' "$MA_CFG" && grep -q "^password: \"$P\"" "$HOME/.config/ncrs/config.yaml" \
        && ok "both configs hold their account's password" || no "setup: a password is missing from a config before the wipe"
    # The second account's server revokes it and asks for a wipe: 401 on everything, and
    # core/wipe/check says wipe. The daemon's next connectivity probe (<= 30 s) finds out.
    touch "$MA_WIPE_FLAG"
    echo "    (the second account's server revoked it and requested a remote wipe)"
    for _ in $(seq 1 120); do
        grep -q 'REMOTE_WIPE: cleared credentials' "$MA_NLOG" && break
        kill -0 "$MA_DAEMON" 2>/dev/null || break
        sleep 1
    done
    grep -q 'REMOTE WIPE requested by server' "$MA_NLOG" && ok "the second account's daemon executed the wipe the server asked for" \
        || { no "the second account never executed the wipe: $(tail -3 "$MA_NLOG" | tr '\n' '|')"; }
    sleep 3
    grep -q '^WIPE_CHECK' "$MA_PLOG" && grep -q '^WIPE_SUCCESS' "$MA_PLOG" \
        && ok "it asked the server whether to wipe and confirmed it did" || no "the server saw no wipe check/confirmation ($(grep -c '^WIPE' "$MA_PLOG") wipe requests)"
    grep -q '^password: ""' "$MA_CFG" && grep -q "^username: \"$MA_U2\"" "$MA_CFG" && grep -q "^url: " "$MA_CFG" \
        && ok "the wiped account's password is cleared from accounts/second.yaml; its URL and user stay" \
        || no "the wiped account's config after the wipe: $(grep -E '^(password|username|url):' "$MA_CFG" | tr '\n' '|')"
    grep -q "REMOTE_WIPE: cleared credentials in $MA_CFG" "$MA_NLOG" \
        && ok "the daemon says it cleared accounts/second.yaml (its own file)" || no "no 'cleared credentials in $MA_CFG' line in the second account's log"
    if [ ! -d "$MA_CACHE2" ] || [ -z "$(find "$MA_CACHE2" -type f 2>/dev/null | head -1)" ]; then
        ok "the wiped account's cache is deleted"
    else
        no "the wiped account's cache is still there ($(find "$MA_CACHE2" -type f | wc -l) files)"
    fi

    # A wiped account's daemon must stop and let go of its mount: nothing is left to serve.
    for _ in $(seq 1 30); do
        kill -0 "$MA_DAEMON" 2>/dev/null || break
        sleep 1
    done
    if kill -0 "$MA_DAEMON" 2>/dev/null; then
        no "the wiped account's daemon is still running and mounted 30 s after the wipe ($(mountpoint -q "$MA_MOUNT" && echo mounted || echo unmounted)): it only sets its shutdown flag and then waits for the FUSE session to end"
        kill -9 "$MA_DAEMON" 2>/dev/null; wait "$MA_DAEMON" 2>/dev/null
        fusermount3 -uz "$MA_MOUNT" 2>/dev/null || umount -l "$MA_MOUNT" 2>/dev/null
    else
        wait "$MA_DAEMON" 2>/dev/null; ok "the wiped account's daemon exited (status $?) and its mount is $(mountpoint -q "$MA_MOUNT" && echo STILL MOUNTED || echo gone)"
    fi

    # The other account: nothing changed
    [ "$(cksum < "$HOME/.config/ncrs/config.yaml")" = "$MA_CFG1_SUM" ] && grep -q "^password: \"$P\"" "$HOME/.config/ncrs/config.yaml" \
        && ok "the primary's config and password are untouched" || no "the primary's config changed during the other account's wipe"
    [ "$(find "$MA_CACHE1" -type f 2>/dev/null | wc -l)" -gt 0 ] && ok "the primary's cache is intact ($(find "$MA_CACHE1" -type f | wc -l) files)" \
        || no "the primary's cache was emptied by the other account's wipe"
    ma_logs1 | grep -q 'REMOTE.WIPE' && no "the primary's daemon logged a remote wipe" || ok "the primary's daemon saw no wipe"
    MA_Z="after the other account was wiped $(date +%s%N)"; WZ="$(printf '%s' "$MA_Z" | sha)"
    printf '%s' "$MA_Z" > "$MOUNT/ma-after-wipe.txt"
    [ "$(ma_primary_pid)" = "$MA_PRIMARY_PID" ] && m1_wait ma-after-wipe.txt "$WZ" && b1_wait ma-after-wipe.txt "$WZ" \
        && ok "the primary is still the same daemon, mounted, and writing" || no "the primary stopped working after the other account's wipe"
    [ "$(printf '%s' "$(ma_hello "$MA_SOCK1")" | cut -f6)" = default ] && ok "the primary's socket still answers" || no "the primary's socket stopped answering"
    for f in ma-primary.txt ma-same.txt ma-clash.txt; do
        [ "$(b1_code "$f")" = 200 ] || { no "primary server lost $f"; break; }
    done
    [ "$(b2_code ma-second.txt)" = 200 ] && ok "a wipe clears the local copy only: the second account's files are still on its server" \
        || no "the second account's server lost its files"
else
    no "setup: the two accounts did not come up (scenario 38)"
fi

ma_teardown
