#!/usr/bin/env bash
# e2e entrypoint: wait for the WebDAV server, mount it with the ncrs CLI daemon,
# run the data-loss scenarios, and exit with their status. Tears the mount down
# on the way out.
set -uo pipefail

WEBDAV_HOST="${WEBDAV_HOST:-webdav}"
USER="${WEBDAV_USER:-testuser}"
PASS="${WEBDAV_PASS:-testpass}"
URL="http://${WEBDAV_HOST}/remote.php/dav/files/${USER}/"
MOUNT=/mnt/ncrs
LOG=/tmp/ncrs.log

echo "[e2e] waiting for WebDAV at ${URL}"
code=""
for _ in $(seq 1 60); do
    code="$(curl -s -o /dev/null -w '%{http_code}' -u "$USER:$PASS" \
        -X PROPFIND -H 'Depth: 0' "$URL" || true)"
    [ "$code" = "207" ] && { echo "[e2e] WebDAV ready"; break; }
    sleep 1
done
if [ "$code" != "207" ]; then
    echo "[e2e] FAIL: WebDAV never became ready (last HTTP $code)"
    exit 1
fi

# The second account's server (scenarios 38-42). Only waited for, never mounted here.
if [ -n "${SECOND_HOST:-}" ]; then
    code2=""
    for _ in $(seq 1 60); do
        code2="$(curl -s -o /dev/null -w '%{http_code}' -u "${SECOND_USER}:${SECOND_PASS}" \
            -X PROPFIND -H 'Depth: 0' "http://${SECOND_HOST}/remote.php/dav/files/${SECOND_USER}/" || true)"
        [ "$code2" = "207" ] && break
        sleep 1
    done
    if [ "$code2" != "207" ]; then
        echo "[e2e] FAIL: second WebDAV (${SECOND_HOST}) never became ready (last HTTP $code2)"
        exit 1
    fi
fi

mkdir -p "$MOUNT" "$HOME/.config/ncrs"
cat > "$HOME/.config/ncrs/config.yaml" <<EOF
# ncRS e2e config — plain WebDAV backend (not Nextcloud)
url: "${URL}"
username: "${USER}"
password: "${PASS}"
user: "${USER}"
mount_point: "${MOUNT}"
# The e2e WebDAV server is a container on the compose network, not loopback,
# so it needs the explicit opt-in for its deliberately plain-http setup.
allow_insecure_http: true
http3: false
optimistic_listing: false
auto_keep_cached_files: false
# Scenario 19 ages cached listings past this window; 1 minute keeps that wait
# short enough for CI while still exercising the real code path.
dir_cache_max_stale_mins: 1
EOF

# This slim image has no GLib, so the GIO toolkit profile would resolve to
# "off" (profiles default to on only for installed software). The scenarios
# exercise its behaviour (O_NOATIME sniff intercept, .trackerignore), so enable
# it explicitly, exactly as `ncrs-ctl integration-set gio on` stores a choice.
cat > "$HOME/.config/ncrs/desktop-profiles.json" <<EOF
{ "modes": { "gio": "on" } }
EOF

# Register a stand-in freedesktop thumbnailer (a copy of head(1)) the way a
# real one is installed, so the GIO profile's thumbnailer guard knows it.
# Scenario 11b checks that it is refused on uncached files. Registered before
# the daemon starts, since that is when the profile policy is built.
cp "$(command -v head)" /usr/local/bin/ncrs-fake-thumbnailer
mkdir -p /usr/share/thumbnailers
cat > /usr/share/thumbnailers/ncrs-fake.thumbnailer <<EOF
[Thumbnailer Entry]
Exec=/usr/local/bin/ncrs-fake-thumbnailer -s %s %u %o
MimeType=image/jpeg;
EOF

echo "[e2e] mounting ncrs daemon"
RUST_LOG="${RUST_LOG:-info}" ncrs --config "$HOME/.config/ncrs/config.yaml" >"$LOG" 2>&1 &
DAEMON=$!

cleanup() {
    fusermount3 -u "$MOUNT" 2>/dev/null || umount "$MOUNT" 2>/dev/null || true
    kill "$DAEMON" 2>/dev/null || true
}
trap cleanup EXIT

for _ in $(seq 1 60); do
    mountpoint -q "$MOUNT" && break
    kill -0 "$DAEMON" 2>/dev/null || { echo "[e2e] FAIL: daemon exited early"; tail -60 "$LOG"; exit 1; }
    sleep 1
done
if ! mountpoint -q "$MOUNT"; then
    echo "[e2e] FAIL: mount did not appear"
    tail -60 "$LOG"
    exit 1
fi
echo "[e2e] mounted at ${MOUNT}"

# Scenario 19 asserts on the daemon's own log lines (DIR_HARD_EXPIRED /
# LIST_ETAG_CONFIRMED), so it needs to know where the log is.
export NCRS_LOG="$LOG"
/e2e/scenarios.sh "$MOUNT" "$URL" "$USER" "$PASS"
rc=$?

if [ "$rc" -ne 0 ]; then
    echo "[e2e] ===== ncrs daemon log (tail) ====="
    tail -100 "$LOG"
fi
exit "$rc"
