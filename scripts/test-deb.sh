#!/usr/bin/env bash
# Verifies a built ncrs .deb: control metadata, package contents, desktop
# entries, and (optionally) a clean-install smoke test in a container.
#
# Usage: ./scripts/test-deb.sh [OPTIONS]
#   --deb PATH        .deb to test (default: newest dist/ncrs_*.deb)
#   --container       Also run the clean-install test (needs docker or podman)
#   --image IMAGE     Container image for the install test (default: ubuntu:24.04)
#   --skip-gui        The .deb was built with --skip-gui; skip GUI assertions
#   --skip-dolphin    The .deb was built without a staged Dolphin plugin
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

DEB=""
CONTAINER=false
IMAGE="ubuntu:24.04"
SKIP_GUI=false
SKIP_DOLPHIN=false

while [[ $# -gt 0 ]]; do
    case "$1" in
        --deb)       DEB="$2"; shift 2 ;;
        --container) CONTAINER=true; shift ;;
        --image)     IMAGE="$2"; shift 2 ;;
        --skip-gui)  SKIP_GUI=true; shift ;;
        --skip-dolphin) SKIP_DOLPHIN=true; shift ;;
        -h|--help)   awk 'NR>1 && !/^#/{exit} NR>1{sub(/^# ?/,""); print}' "$0"; exit 0 ;;
        *) echo "Unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done

if [[ -z "$DEB" ]]; then
    DEB="$(ls -t dist/ncrs_*.deb 2>/dev/null | head -1 || true)"
fi
[[ -n "$DEB" && -f "$DEB" ]] || { echo "No .deb found (build one with scripts/build-deb.sh, or pass --deb)" >&2; exit 1; }

FAILURES=0
pass() { echo "  ✓ $1"; }
fail() { echo "  ✗ $1" >&2; FAILURES=$((FAILURES + 1)); }
check() { local msg="$1"; shift; if "$@" >/dev/null 2>&1; then pass "$msg"; else fail "$msg"; fi; }

echo "Testing $DEB"

# ── Control metadata ──────────────────────────────────────────────────────────
echo "→ Control metadata"
CONTROL="$(dpkg-deb -f "$DEB")"
check "Package is ncrs"            grep -q '^Package: ncrs$' <<<"$CONTROL"
check "Depends on fuse3"           grep -q '^Depends: .*fuse3' <<<"$CONTROL"
check "Suggests python3-nautilus"  grep -q '^Suggests: .*python3-nautilus' <<<"$CONTROL"
check "Enhances nautilus, dolphin" grep -q '^Enhances: nautilus, dolphin' <<<"$CONTROL"
# Desktop-specific packages must stay soft: a hard Depends on python3-nautilus
# drags Nautilus upgrades onto every install, and KDE bindings onto GNOME.
if grep -qE '^Depends: .*(nautilus|exiftool|lib(kf[56]|qt[56]))' <<<"$CONTROL"; then
    fail "Depends has no desktop-specific packages"
else
    pass "Depends has no desktop-specific packages"
fi
if ! $SKIP_GUI; then
    check "Depends on webkit2gtk"  grep -q 'libwebkit2gtk' <<<"$CONTROL"
fi

echo "→ Maintainer scripts"
CTRL_FILES="$(dpkg-deb --ctrl-tarfile "$DEB" | tar -t)"
for s in postinst prerm postrm triggers; do
    check "$s present" grep -qx "\./$s" <<<"$CTRL_FILES"
done
check "triggers on the nautilus-python loader dir" \
    sh -c "dpkg-deb --ctrl-tarfile '$DEB' | tar -xO ./triggers | grep -q '^interest-noawait /usr/lib/.*/nautilus/extensions-4$'"
# The GUI autostarts via /etc/xdg/autostart; the headless service must stay opt-in.
if dpkg-deb --ctrl-tarfile "$DEB" | tar -xO ./postinst 2>/dev/null | grep -q 'systemctl --global enable'; then
    fail "postinst must not globally enable ncrs.service"
else
    pass "postinst does not globally enable ncrs.service"
fi

# Only the passthrough helper may get a capability; the daemon gets none, and
# an upgrade strips one an older package (or an admin) left on it.
POSTINST="$(dpkg-deb --ctrl-tarfile "$DEB" | tar -xO ./postinst 2>/dev/null || true)"
check "postinst grants cap_sys_admin=ep to the passthrough helper" \
    grep -q 'setcap cap_sys_admin=ep "\$helper"' <<<"$POSTINST"
check "postinst strips any capability from /usr/bin/ncrs" \
    grep -q 'setcap -r /usr/bin/ncrs' <<<"$POSTINST"
if grep -Eq 'setcap cap_[a-z_]+[=+][a-z]+ /usr/bin/ncrs' <<<"$POSTINST"; then
    fail "postinst must not grant a capability to /usr/bin/ncrs"
else
    pass "postinst grants no capability to /usr/bin/ncrs"
fi
check "postinst moves running daemons to the new binary" \
    grep -q '/usr/libexec/ncrs/ncrs-restart-daemons || true' <<<"$POSTINST"
check "prerm reports daemons still running on removal" \
    sh -c "dpkg-deb --ctrl-tarfile '$DEB' | tar -xO ./prerm | grep -q 'ncrs-restart-daemons removed'"
check "triggers on setcap arriving later (libcap2-bin)" \
    sh -c "dpkg-deb --ctrl-tarfile '$DEB' | tar -xO ./triggers | grep -q '^interest-noawait /usr/sbin/setcap$'"

# ── Package contents ──────────────────────────────────────────────────────────
echo "→ Package contents"
CONTENTS="$(dpkg-deb -c "$DEB" | awk '{print $NF}')"
REQUIRED=(
    ./usr/bin/ncrs
    ./usr/bin/ncrs-open
    ./usr/bin/ncrs-ctl
    ./usr/libexec/ncrs/ncrs-passthrough
    ./usr/libexec/ncrs/ncrs-restart-daemons
    ./usr/bin/ncrs-search-provider
    ./usr/lib/systemd/user/ncrs.service
    ./usr/lib/systemd/user/ncrs@.service
    ./usr/lib/sysctl.d/05-ncrs-quic.conf
    ./usr/share/applications/es.rgon.ncrs.Open.desktop
    ./usr/share/applications/es.rgon.ncrs.SearchProvider.desktop
    ./usr/share/metainfo/es.rgon.ncrs.metainfo.xml
    ./usr/share/dbus-1/services/es.rgon.ncrs.SearchProvider.service
    ./usr/share/gnome-shell/search-providers/es.rgon.ncrs.SearchProvider.ini
    ./usr/share/nautilus-python/extensions/ncrs-syncstate.py
    ./usr/share/doc/ncrs/config.yaml.example
)
if ! $SKIP_GUI; then
    REQUIRED+=(
        ./usr/bin/ncrs-gui
        ./usr/share/applications/es.rgon.ncrs.desktop
        ./etc/xdg/autostart/es.rgon.ncrs.desktop
        ./usr/share/icons/hicolor/32x32/apps/ncrs.png
        ./usr/share/icons/hicolor/64x64/apps/ncrs.png
        ./usr/share/icons/hicolor/128x128/apps/ncrs.png
        ./usr/share/icons/hicolor/256x256/apps/ncrs.png
        ./usr/share/icons/hicolor/512x512/apps/ncrs.png
    )
fi
if ! $SKIP_DOLPHIN; then
    REQUIRED+=(./usr/share/kio/servicemenus/ncrs.desktop)
fi
for f in "${REQUIRED[@]}"; do
    check "$f" grep -qx "$f" <<<"$CONTENTS"
done

# One package carries the Dolphin plugin for both Plasma 5 and Plasma 6.
if ! $SKIP_DOLPHIN; then
    check "Dolphin plugin (KF6)" grep -q '/qt6/plugins/kf6/overlayicon/ncrsoverlayplugin\.so$' <<<"$CONTENTS"
    check "Dolphin plugin (KF5)" grep -q '/qt5/plugins/kf5/overlayicon/ncrsoverlayplugin\.so$' <<<"$CONTENTS"
    # Dolphin only reads plugins at startup, so postinst must quit any
    # running instance the same way it reloads Nautilus.
    check "postinst reloads Dolphin" \
        sh -c "dpkg-deb --ctrl-tarfile '$DEB' | tar -xO ./postinst | grep -q 'reload_dolphin$'"
fi

# GNOME Software (Ubuntu Software) derives a local .deb's app id from the
# shortest /usr/share/applications basename and only shows the metainfo
# (screenshots etc.) when that equals the metainfo <id>.
if ! $SKIP_GUI; then
    SHORTEST_DESKTOP="$(grep -E '^\./usr/share/applications/[^/]+\.desktop$' <<<"$CONTENTS" \
        | xargs -n1 basename | awk '{ print length, $0 }' | sort -n | head -1 | cut -d' ' -f2)"
    check "shortest desktop file ($SHORTEST_DESKTOP) matches the metainfo id" \
        test "$SHORTEST_DESKTOP" = "es.rgon.ncrs.desktop"
fi

# A GUI binary built without tauri's custom-protocol feature embeds no
# frontend and tries to load the vite dev server (devUrl) at runtime —
# "connection refused" on any machine not running `pnpm dev`. Embedded
# asset paths are stored uncompressed, so grep -a finds them.
if ! $SKIP_GUI; then
    # Extract to a file first: grep -q on the pipe would exit early and
    # SIGPIPE tar, which pipefail turns into a spurious failure.
    GUI_BIN="$(mktemp)"
    dpkg-deb --fsys-tarfile "$DEB" | tar -xO ./usr/bin/ncrs-gui > "$GUI_BIN" 2>/dev/null || true
    if grep -aq '_app/immutable' "$GUI_BIN"; then
        pass "ncrs-gui embeds the production frontend"
    else
        fail "ncrs-gui embeds the production frontend (built without --features custom-protocol?)"
    fi
    rm -f "$GUI_BIN"
fi

# ── Desktop entry validation ──────────────────────────────────────────────────
# Validate the .desktop files actually inside the .deb under test, not the
# repo checkout's copies (which may differ from the packaged artifact).
echo "→ Desktop entries"
if command -v desktop-file-validate >/dev/null 2>&1; then
    EXTRACT_DIR="$(mktemp -d)"
    trap 'rm -rf "$EXTRACT_DIR"' EXIT
    dpkg-deb --fsys-tarfile "$DEB" | tar -x -C "$EXTRACT_DIR" --wildcards '*.desktop'
    found_desktop=false
    # KIO ServiceMenus are KDE Type=Service files, not freedesktop entries.
    while IFS= read -r d; do
        found_desktop=true
        check "desktop-file-validate ${d#"$EXTRACT_DIR"}" desktop-file-validate "$d"
    done < <(find "$EXTRACT_DIR" -name '*.desktop' -not -path '*/kio/servicemenus/*' | sort)
    $found_desktop || fail "no .desktop files found in the package"
else
    echo "  (desktop-file-validate not installed; skipping)"
fi

# ── Lintian (informational — pre-existing warnings are tolerated) ────────────
if command -v lintian >/dev/null 2>&1; then
    echo "→ Lintian (informational)"
    lintian "$DEB" || true
fi

# ── Clean-install container test ──────────────────────────────────────────────
if $CONTAINER; then
    echo "→ Clean-install test in $IMAGE"
    RUNTIME="$(command -v podman || command -v docker || true)"
    if [[ -z "$RUNTIME" ]]; then
        fail "container test requested but neither podman nor docker found"
    else
        DEB_ABS="$(readlink -f "$DEB")"
        GUI_CHECKS=""
        if ! $SKIP_GUI; then
            GUI_CHECKS='
            test -f /etc/xdg/autostart/es.rgon.ncrs.desktop || { echo "FAIL: autostart entry missing"; exit 1; }
            test -x /usr/bin/ncrs-gui || { echo "FAIL: ncrs-gui missing"; exit 1; }
            test -f /usr/share/icons/hicolor/128x128/apps/ncrs.png || { echo "FAIL: icon missing"; exit 1; }
            '
        fi
        # --privileged: postinst setcaps /usr/libexec/ncrs/ncrs-passthrough
        # (cap_sys_admin, for FUSE passthrough). Podman's rootless container
        # sandboxing refuses to exec a file-capability-bearing binary, which
        # isn't representative of a real (unsandboxed) user login session —
        # --privileged removes that confinement for this throwaway
        # container so the smoke test can actually run the installed binaries.
        "$RUNTIME" run --rm --privileged -v "$DEB_ABS:/pkg.deb:ro" "$IMAGE" bash -ec "
            # Minimized cloud images exclude /usr/share/doc — undo so we can
            # assert the provisioning example config actually installs.
            rm -f /etc/dpkg/dpkg.cfg.d/excludes
            apt-get update -qq >/dev/null
            DEBIAN_FRONTEND=noninteractive apt-get install -y -qq /pkg.deb >/dev/null
            echo 'installed OK'
            test -x /usr/bin/ncrs-ctl || { echo 'FAIL: ncrs-ctl missing'; exit 1; }
            test -f /usr/share/nautilus-python/extensions/ncrs-syncstate.py || { echo 'FAIL: nautilus extension missing'; exit 1; }
            ! dpkg -l 'libkf5*' 'libkf6*' 2>/dev/null | grep -q '^ii' || { echo 'FAIL: installing ncrs pulled in KDE Frameworks'; exit 1; }
            ! dpkg -l python3-nautilus nautilus 2>/dev/null | grep -q '^ii' || { echo 'FAIL: installing ncrs pulled in Nautilus'; exit 1; }
            # Installing the Suggested loader afterwards fires ncrs's trigger.
            DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends python3-nautilus > /tmp/naut.log 2>&1 || { cat /tmp/naut.log; echo 'FAIL: python3-nautilus install'; exit 1; }
            grep -q 'Processing triggers for ncrs' /tmp/naut.log || { cat /tmp/naut.log; echo 'FAIL: ncrs trigger did not fire'; exit 1; }
            test -f /usr/share/doc/ncrs/config.yaml.example || { echo 'FAIL: example config missing'; exit 1; }
            ! ls /etc/systemd/user/default.target.wants/ncrs.service >/dev/null 2>&1 || { echo 'FAIL: ncrs.service globally enabled'; exit 1; }
            test -f /usr/lib/systemd/user/ncrs@.service || { echo 'FAIL: ncrs@.service template missing'; exit 1; }
            grep -q '^ExecStart=/usr/bin/ncrs --account %i\$' /usr/lib/systemd/user/ncrs@.service || { echo 'FAIL: ncrs@.service does not run ncrs --account %i'; exit 1; }
            ! ls /etc/systemd/user/*.wants/ncrs@*.service >/dev/null 2>&1 || { echo 'FAIL: an ncrs@ instance is globally enabled'; exit 1; }
            /usr/bin/ncrs --print-default-config | grep -q 'ncRS Desktop configuration' || { echo 'FAIL: ncrs --print-default-config'; exit 1; }
            # libcap2-bin is a Recommends, so apt installed it: the helper is capped,
            # the daemon is not.
            getcap /usr/libexec/ncrs/ncrs-passthrough | grep -Eq 'cap_sys_admin[=+]ep' || { getcap -v /usr/libexec/ncrs/ncrs-passthrough; echo 'FAIL: ncrs-passthrough lacks cap_sys_admin=ep'; exit 1; }
            [ -z \"\$(getcap /usr/bin/ncrs)\" ] || { getcap /usr/bin/ncrs; echo 'FAIL: /usr/bin/ncrs carries a capability'; exit 1; }
            # An upgrade from a package that capped the daemon itself: postinst strips it.
            setcap cap_sys_admin+ep /usr/bin/ncrs
            /var/lib/dpkg/info/ncrs.postinst configure 0.1.88 >/dev/null 2>&1 || { echo 'FAIL: postinst configure (upgrade) failed'; exit 1; }
            [ -z \"\$(getcap /usr/bin/ncrs)\" ] || { getcap /usr/bin/ncrs; echo 'FAIL: upgrade postinst left a capability on /usr/bin/ncrs'; exit 1; }
            getcap /usr/libexec/ncrs/ncrs-passthrough | grep -Eq 'cap_sys_admin[=+]ep' || { echo 'FAIL: upgrade postinst dropped the helper capability'; exit 1; }
            # The helper only runs when ncrs hands it its socket on fd 3.
            ! /usr/libexec/ncrs/ncrs-passthrough \$\$ 2>/dev/null || { echo 'FAIL: ncrs-passthrough ran without its socket'; exit 1; }
            $GUI_CHECKS
            # An upgrade with a daemon running: one that cannot hand over (a
            # stand-in binary here) is reported, never fatal, and left running;
            # removal leaves it too. No user session exists in this container.
            cp /usr/bin/sleep /usr/bin/ncrs
            /usr/bin/ncrs 300 >/dev/null 2>&1 &
            daemon=\$!
            DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --reinstall /pkg.deb > /tmp/up.log 2>&1 || { cat /tmp/up.log; echo 'FAIL: upgrade with a running daemon failed'; exit 1; }
            grep -q 'ncrs: could not restart the running service (PID '\$daemon /tmp/up.log || { cat /tmp/up.log; echo 'FAIL: the upgrade did not report the daemon it could not restart'; exit 1; }
            kill -0 \$daemon || { echo 'FAIL: the upgrade killed a running daemon'; exit 1; }
            DEBIAN_FRONTEND=noninteractive apt-get remove -y -qq ncrs > /tmp/rm.log 2>&1 || { cat /tmp/rm.log; echo 'FAIL: removal with a running daemon failed'; exit 1; }
            kill -0 \$daemon || { echo 'FAIL: removal killed a running daemon'; exit 1; }
            kill \$daemon
            echo 'container checks OK'
        " && pass "clean install + smoke test in $IMAGE" || fail "clean install + smoke test in $IMAGE"
    fi
fi

echo ""
if [[ $FAILURES -gt 0 ]]; then
    echo "✗ $FAILURES check(s) failed"
    exit 1
fi
echo "✓ All checks passed"
