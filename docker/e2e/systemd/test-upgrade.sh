#!/usr/bin/env bash
# A package upgrade under running daemons, on the real systemd: /usr/bin/ncrs is
# replaced and packaging/ncrs-restart-daemons run as root, as the maintainer
# scripts do. Covers the packaged unit (ncrs.service) and a bare process (the
# GUI's fallback spawn, here the account "second"): both must run the new binary
# under the same PID, with the files held open still working.
#
# Runs as root inside the container (scripts/e2e-systemd.sh).
set -uo pipefail

PASS=0; FAIL=0
ok() { echo "  ✓ $1"; PASS=$((PASS + 1)); }
no() { echo "  ✗ $1"; FAIL=$((FAIL + 1)); }
asuser() {
    runuser -u tester -- env HOME=/home/tester XDG_RUNTIME_DIR=/run/user/1000 \
        DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus "$@"
}
prop() { asuser systemctl --user show -p "$1" --value ncrs.service; }
mounted() { timeout -s KILL 5 runuser -u tester -- mountpoint -q "$1"; }
wait_mounted() { for _ in $(seq 1 30); do mounted "$1" && return 0; sleep 1; done; return 1; }

asuser systemctl --user stop ncrs.service 'ncrs@second.service' >/dev/null 2>&1
asuser systemctl --user reset-failed >/dev/null 2>&1
asuser systemctl --user start ncrs.service
asuser sh -c 'nohup ncrs --account second >/tmp/bare.log 2>&1 &'
wait_mounted /home/tester/Nextcloud && wait_mounted /home/tester/Nextcloud-second \
    || { no "setup: a mount never appeared"; exit 1; }
unit_pid="$(prop MainPID)"
bare_pid="$(pgrep -u tester -f '^ncrs --account second$')"
[ -n "$bare_pid" ] || { no "setup: no bare daemon"; exit 1; }

# A writer on each mount that stays open across the upgrade.
rm -f /tmp/go /tmp/unit.done /tmp/bare.done
for pair in "Nextcloud:unit" "Nextcloud-second:bare"; do
    asuser bash -c 'exec 7>"$HOME/$1/upgrade.txt" || exit 1
        printf before- >&7
        until [ -e /tmp/go ]; do sleep 0.2; done
        printf after >&7 && exec 7>&- && touch "/tmp/$2.done"' _ "${pair%:*}" "${pair#*:}" &
done
sleep 1

cp /usr/bin/ncrs /usr/bin/ncrs.new && mv /usr/bin/ncrs.new /usr/bin/ncrs
out="$(/usr/libexec/ncrs/ncrs-restart-daemons 2>&1)"; rc=$?
echo "$out" | sed 's/^/      /'
[ "$rc" = 0 ] && ok "the script exits 0" || no "the script exits $rc"

for pair in "unit:$unit_pid" "bare:$bare_pid"; do
    name="${pair%:*}"; pid="${pair#*:}"
    if kill -0 "$pid" 2>/dev/null && [ /proc/"$pid"/exe -ef /usr/bin/ncrs ]; then
        ok "$name: PID $pid now runs the installed binary"
    else
        no "$name: PID $pid does not run the installed binary ($(readlink /proc/"$pid"/exe 2>&1))"
    fi
done
[ "$(prop MainPID)" = "$unit_pid" ] && [ "$(prop ActiveState)" = active ] \
    && ok "systemd saw no restart" || no "the unit changed: MainPID=$(prop MainPID) $(prop ActiveState)"

sleep 2
touch /tmp/go
for name in unit bare; do
    for _ in $(seq 1 30); do [ -e /tmp/$name.done ] && break; sleep 1; done
    [ -e /tmp/$name.done ] && ok "$name: the file held open across the upgrade still writes and closes" \
        || no "$name: the file held open across the upgrade failed"
done

# Stopped units stay stopped.
asuser systemctl --user stop ncrs.service
kill "$bare_pid" 2>/dev/null
sleep 2
cp /usr/bin/ncrs /usr/bin/ncrs.new && mv /usr/bin/ncrs.new /usr/bin/ncrs
/usr/libexec/ncrs/ncrs-restart-daemons
[ "$(prop ActiveState)" = inactive ] && ok "a stopped unit is not started" || no "the stopped unit is $(prop ActiveState)"

echo "systemd upgrade e2e: ${PASS} passed, ${FAIL} failed"
[ "$FAIL" = 0 ]
