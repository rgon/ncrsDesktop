#!/usr/bin/env bash
# Builds the Dolphin overlay plugin + ServiceMenu and installs them into a
# staging tree that scripts/build-deb.sh folds into the single ncrs .deb.
#
# Usage: ./scripts/build-dolphin-plugin.sh [OPTIONS]
#   --kf5               Build against Qt5 / KF5 (default: Qt6 / KF6)
#   --dest DIR          Staging root to install into (default: dist/dolphin/kf6 or kf5)
#   --build-dir DIR     CMake build directory to use and keep (default: a temp dir)
#   --test              Also build and run the unit tests before installing
#   --install-deps      apt-get install the build dependencies first (needs root;
#                       meant for a throwaway Debian/Ubuntu container)
#   --remote            Do not build here: sync the tree to the build host and build
#                       (and with --test, test) inside a throwaway debian container
#                       there, via scripts/remote-build.sh. Installs nothing locally.
#                       --kf5 uses debian:bookworm, otherwise debian:trixie.
#
# Needs cmake, a C++ compiler, extra-cmake-modules and the Qt/KF development
# packages (qt6-base-dev libkf6kio-dev libkf6coreaddons-dev, or qtbase5-dev
# libkf5kio-dev libkf5coreaddons-dev). The KF5 and KF6 plugins install to
# different Qt plugin dirs, so both can be staged and shipped side by side.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
SRC_DIR="$REPO_ROOT/shell_integration/file-managers/dolphin"

# ── Parse arguments ───────────────────────────────────────────────────────────
QT_MAJOR=6
DEST=""
BUILD_DIR=""
RUN_TESTS=false
INSTALL_DEPS=false
REMOTE=false

while [[ $# -gt 0 ]]; do
    case "$1" in
        --kf5)        QT_MAJOR=5; shift ;;
        --dest)       DEST="$2"; shift 2 ;;
        --build-dir)  BUILD_DIR="$2"; shift 2 ;;
        --test)       RUN_TESTS=true; shift ;;
        --install-deps) INSTALL_DEPS=true; shift ;;
        --remote)     REMOTE=true; shift ;;
        -h|--help)    awk 'NR>1 && !/^#/{exit} NR>1{sub(/^# ?/,""); print}' "$0"; exit 0 ;;
        *) echo "Unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done

# ── Remote: a throwaway container on the build host ──────────────────────────
# The host's root disk is nearly full: the container is --rm, and the base image
# is removed again afterwards unless it was already there. Holds the host-wide
# build lock like remote-build.sh's own modes.
if $REMOTE; then
    IMAGE=debian:trixie
    [[ "$QT_MAJOR" == 5 ]] && IMAGE=debian:bookworm
    ARGS=(--install-deps --dest /tmp/dest --build-dir /tmp/build)
    $RUN_TESTS && ARGS+=(--test)
    [[ "$QT_MAJOR" == 5 ]] && ARGS+=(--kf5)
    exec "$REPO_ROOT/scripts/remote-build.sh" host "
        root=\${NCRS_BUILD_ROOT:-ncrs-build}
        had=\$(docker images -q $IMAGE)
        flock \$HOME/\$root/lock docker run --rm -v \"\$PWD\":/src:ro -w /src $IMAGE \\
            bash scripts/build-dolphin-plugin.sh ${ARGS[*]}
        rc=\$?
        [ -n \"\$had\" ] || docker rmi $IMAGE >/dev/null 2>&1
        exit \$rc"
fi

[[ -n "$DEST" ]] || DEST="dist/dolphin/kf${QT_MAJOR}"
rm -rf "$DEST"
mkdir -p "$DEST"
DEST="$(cd "$DEST" && pwd)"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT
[[ -n "$BUILD_DIR" ]] || BUILD_DIR="$WORK_DIR/build"

if $INSTALL_DEPS; then
    echo "→ Installing build dependencies..."
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    if [[ "$QT_MAJOR" == 6 ]]; then
        PKGS=(qt6-base-dev libkf6kio-dev libkf6coreaddons-dev)
    else
        PKGS=(qtbase5-dev libkf5kio-dev libkf5coreaddons-dev)
    fi
    # breeze-icon-theme: the emblem test checks every emblem exists in Breeze.
    apt-get install -y -qq --no-install-recommends cmake g++ make extra-cmake-modules breeze-icon-theme "${PKGS[@]}" >/dev/null
fi

echo "Building the Dolphin plugin (Qt${QT_MAJOR}/KF${QT_MAJOR}) → ${DEST}"

echo "→ Configuring..."
cmake -S "$SRC_DIR" -B "$BUILD_DIR" \
    -DQT_MAJOR_VERSION="$QT_MAJOR" \
    -DCMAKE_INSTALL_PREFIX=/usr \
    -DCMAKE_BUILD_TYPE=Release \
    -DBUILD_TESTING="$($RUN_TESTS && echo ON || echo OFF)" >/dev/null

echo "→ Building..."
cmake --build "$BUILD_DIR" -j"$(nproc)"

if $RUN_TESTS; then
    echo "→ Running tests..."
    (cd "$BUILD_DIR" && QT_QPA_PLATFORM=offscreen ctest --output-on-failure)
fi

DESTDIR="$DEST" cmake --install "$BUILD_DIR" --strip >/dev/null
PLUGIN="$(find "$DEST" -path "*/kf${QT_MAJOR}/overlayicon/ncrsoverlayplugin.so" -print -quit)"
[[ -n "$PLUGIN" ]] || { echo "error: plugin not found under $DEST" >&2; exit 1; }
echo "✓ ${PLUGIN#"$DEST"}"
