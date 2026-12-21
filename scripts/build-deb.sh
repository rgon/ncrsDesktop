#!/usr/bin/env bash
# Builds release binaries and assembles the ncrs .deb: the service, CLI tools,
# the GUI (unless --skip-gui) and the file-browser adapters (Nautilus
# extension, Dolphin plugin).
#
# The Dolphin plugin is C++ built against Qt/KF, so it is staged beforehand by
# scripts/build-dolphin-plugin.sh (once per KF major) and copied in from
# dist/dolphin/* or --dolphin-stage.
#
# Usage: ./scripts/build-deb.sh [OPTIONS]
#   --version VERSION   Package version (default: workspace version in Cargo.toml)
#   --arch ARCH         Debian architecture (default: dpkg --print-architecture)
#   --out-dir DIR       Output directory for the .deb (default: dist)
#   --skip-gui          Do not build/package the GUI tray app
#   --skip-build        Assemble only; expect binaries already in target/release
#   --dolphin-stage DIR Staged Dolphin plugin tree to include (repeatable;
#                       default: every dist/dolphin/*/ that exists)
#   --require-dolphin   Fail instead of warning when no Dolphin plugin is staged
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

# ── Parse arguments ───────────────────────────────────────────────────────────
VERSION=""
ARCH=""
OUT_DIR="dist"
SKIP_GUI=false
SKIP_BUILD=false
DOLPHIN_STAGES=()
REQUIRE_DOLPHIN=false

while [[ $# -gt 0 ]]; do
    case "$1" in
        --version)    VERSION="$2"; shift 2 ;;
        --arch)       ARCH="$2"; shift 2 ;;
        --out-dir)    OUT_DIR="$2"; shift 2 ;;
        --skip-gui)   SKIP_GUI=true; shift ;;
        --skip-build) SKIP_BUILD=true; shift ;;
        --dolphin-stage)   DOLPHIN_STAGES+=("$2"); shift 2 ;;
        --require-dolphin) REQUIRE_DOLPHIN=true; shift ;;
        -h|--help)    awk 'NR>1 && !/^#/{exit} NR>1{sub(/^# ?/,""); print}' "$0"; exit 0 ;;
        *) echo "Unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done

[[ -n "$VERSION" ]] || VERSION="$(grep -m1 '^version' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')"
[[ -n "$ARCH" ]] || ARCH="$(dpkg --print-architecture 2>/dev/null || uname -m | sed 's/x86_64/amd64/')"
PKG_DIR="$OUT_DIR/ncrs_${VERSION}_${ARCH}"

echo "Building ncrs ${VERSION} (${ARCH}) → ${OUT_DIR}"

# ── Build GUI frontend (must precede cargo so Tauri can embed it) ─────────────
if ! $SKIP_GUI && ! $SKIP_BUILD; then
    echo "→ Building GUI frontend..."
    if ! command -v pnpm >/dev/null 2>&1; then
        echo "  pnpm not found; install it with: npm i -g pnpm"
        echo "  Skipping GUI build."
        SKIP_GUI=true
    else
        cd ncrs-gui
        pnpm install --frozen-lockfile
        pnpm build
        cd ..
    fi
fi

# ── Build Rust binaries (single invocation so shared deps compile once) ────────
if ! $SKIP_BUILD; then
    if $SKIP_GUI; then
        echo "→ Building core binaries..."
        cargo build --release -p ncrs_core -p ncrs_passthrough
    else
        echo "→ Building core and GUI binaries..."
        # custom-protocol embeds the frontend; without it ncrs-gui expects
        # the vite dev server at devUrl (works on dev machines only).
        cargo build --release -p ncrs_core -p ncrs_passthrough -p ncrs-gui --features ncrs-gui/custom-protocol
    fi
fi

# With --skip-build the staged binaries must already exist; fail fast instead
# of dying mid-assembly (or silently shipping a GUI-less package).
if $SKIP_BUILD; then
    for bin in ncrs ncrs-open ncrs-ctl ncrs-passthrough; do
        [[ -x "target/release/$bin" ]] || { echo "error: --skip-build set but target/release/$bin is missing" >&2; exit 1; }
    done
    if ! $SKIP_GUI && [[ ! -x target/release/ncrs-gui ]]; then
        echo "error: --skip-build set but target/release/ncrs-gui is missing (pass --skip-gui to package without the GUI)" >&2
        exit 1
    fi
fi

# ── Assemble staging tree ─────────────────────────────────────────────────────
# The payload (service, CLI tools, adapters, GUI, Dolphin plugin) is staged by
# packaging/install-tree.sh, shared with the .rpm build. Resolve the default
# Dolphin stage set here and pass it explicitly; install-tree.sh also
# auto-detects when called directly, but this script must not rely on that.
if [[ ${#DOLPHIN_STAGES[@]} -eq 0 ]]; then
    for d in dist/dolphin/*/; do [[ -d "$d" ]] && DOLPHIN_STAGES+=("$d"); done
fi
ARGS=(--dest "$PKG_DIR" --bin-dir target/release)
$SKIP_GUI && ARGS+=(--skip-gui)
for stage in ${DOLPHIN_STAGES[@]+"${DOLPHIN_STAGES[@]}"}; do
    ARGS+=(--dolphin-stage "$stage")
done
$REQUIRE_DOLPHIN && ARGS+=(--require-dolphin)
bash "$REPO_ROOT/packaging/install-tree.sh" "${ARGS[@]}"

# ── Write DEBIAN/control ──────────────────────────────────────────────────────
# ncrs links libssl at build time; ncrs-gui dlopens libayatana-appindicator3
# for the tray icon (invisible to ldd/shlibdeps) and panics without it.
#
# Everything desktop-specific is a soft relationship, so one package suits
# every desktop without pulling another's stack (or upgrading its browser):
#   Recommends  the GNOME search provider / CR3 thumbnailer helpers, which
#               degrade gracefully without them
#   Suggests    python3-nautilus (the extension's loader). The service detects
#               Nautilus and the GUI offers the install; a dpkg trigger then
#               reloads Nautilus.
#   (nothing)   the Dolphin plugin's Qt/KF libraries: only Dolphin loads it,
#               and Dolphin brings them.
DEPENDS="fuse3, libssl3t64 | libssl3"
if ! $SKIP_GUI; then
    DEPENDS="$DEPENDS, libwebkit2gtk-4.1-0 | libwebkit2gtk-4.0-37, libayatana-appindicator3-1 | libappindicator3-1"
fi

mkdir -p "$PKG_DIR/DEBIAN"
cat > "$PKG_DIR/DEBIAN/control" <<EOF
Package: ncrs
Version: ${VERSION}
Architecture: ${ARCH}
Maintainer: Gonzalo Ruiz <gonza@logo.cl>
Depends: ${DEPENDS}
Recommends: libcap2-bin, python3-gi, gir1.2-gdkpixbuf-2.0, libimage-exiftool-perl
Suggests: python3-nautilus | gir1.2-nautilus-3.0
Enhances: nautilus, dolphin
Section: net
Priority: optional
Description: Nextcloud FUSE virtual filesystem client
 ncrs mounts your Nextcloud as a local FUSE filesystem with offline
 caching, real-time sync, conflict detection and a GNOME Shell search
 provider. File-browser integration (indexer exclusion, thumbnails,
 type detection) is applied per installed browser by the service, with
 sync emblems and menus in Nautilus and Dolphin.
 .
 libcap2-bin (setcap) is used at install time to grant CAP_SYS_ADMIN to
 the small /usr/libexec/ncrs/ncrs-passthrough helper (never to the ncrs
 service itself), which enables zero-copy kernel read passthrough for
 fully-cached files on Linux 6.9+. Without it, ncrs runs identically but
 always falls back to normal buffered reads.
EOF

# ── dpkg triggers ─────────────────────────────────────────────────────────────
# Fire when python3-nautilus installs its loader later, so postinst can reload
# Nautilus. dpkg trigger paths are literal, hence the multiarch lookup.
# Also when libcap2-bin (a Recommends) arrives after ncrs: postinst then grants
# the passthrough helper its capability, which it could not do without setcap.
# Both spellings, since dpkg matches the path the package ships (/sbin on
# Debian, /usr/sbin on merged-/usr Ubuntu).
MULTIARCH="$(dpkg-architecture -a"$ARCH" -qDEB_HOST_MULTIARCH 2>/dev/null || true)"
if [[ -z "$MULTIARCH" ]]; then
    case "$ARCH" in
        amd64) MULTIARCH=x86_64-linux-gnu ;;
        arm64) MULTIARCH=aarch64-linux-gnu ;;
        *) echo "error: cannot map $ARCH to a multiarch triplet (install dpkg-dev)" >&2; exit 1 ;;
    esac
fi
printf 'interest-noawait /usr/lib/%s/nautilus/extensions-4\ninterest-noawait /usr/lib/%s/nautilus/extensions-3.0\n' \
    "$MULTIARCH" "$MULTIARCH" > "$PKG_DIR/DEBIAN/triggers"
printf 'interest-noawait /usr/sbin/setcap\ninterest-noawait /sbin/setcap\n' >> "$PKG_DIR/DEBIAN/triggers"

# ── Copy maintainer scripts ───────────────────────────────────────────────────
for script in postinst prerm postrm; do
    src="packaging/maintainer-scripts/$script"
    if [[ -f "$src" ]]; then
        install -Dm755 "$src" "$PKG_DIR/DEBIAN/$script"
    fi
done

# ── Build the .deb ────────────────────────────────────────────────────────────
mkdir -p "$OUT_DIR"
DEB_PATH="$OUT_DIR/ncrs_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group "$PKG_DIR" "$DEB_PATH"
echo ""
echo "✓ Built: $DEB_PATH"
echo "  Install with: sudo apt install ./$DEB_PATH"
echo "  The GUI tray app autostarts at login (/etc/xdg/autostart/es.rgon.ncrs.desktop)."
echo "  Headless (no-GUI) alternative: systemctl --user enable --now ncrs.service"
echo "  A secondary account <id> (config ~/.config/ncrs/accounts/<id>.yaml): systemctl --user enable --now ncrs@<id>.service"
