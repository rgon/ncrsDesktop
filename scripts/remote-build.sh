#!/usr/bin/env bash
# Build and test on a remote Docker host instead of this machine.
#
#   scripts/remote-build.sh cargo test -p ncrs_core remote_wipe
#   scripts/remote-build.sh cargo check -p ncrs-gui
#   scripts/remote-build.sh pnpm -C ncrs-gui exec svelte-check
#   scripts/remote-build.sh sh 'cargo build --release -p ncrs_core --bin ncrs'
#   scripts/remote-build.sh fetch release/ncrs ./out/ncrs          # copy a file out of the target dir
#   scripts/remote-build.sh e2e                                    # release build + Docker e2e suite on the host
#   scripts/remote-build.sh host 'scripts/e2e-systemd.sh'          # sync, then run a shell command on the host itself,
#                                                                  # in the synced checkout; $NCRS_TARGET is the cargo target dir
#   scripts/remote-build.sh clean                                  # free the host's disk
#
# The tree this script lives in is rsynced to $NCRS_BUILD_ROOT/src/<slot> on the
# host (slot = name of the checkout, so parallel git worktrees do not overwrite one
# another), and the command runs in a container as the remote user. Builds hold a
# host-wide lock: the host's cores are shared and cargo's target dir is too.
#
# One shared target dir keeps the host's disk use bounded (the root disk there is
# nearly full); the price is that the workspace crates are rebuilt when a different
# slot built last, while the dependencies stay cached. Run `clean` when finished.
#
# Env: NCRS_BUILD_HOST (default logoadmin@192.168.10.49), NCRS_BUILD_ROOT (default
# ncrs-build, relative to the remote home), NCRS_BUILD_IMAGE (default ncrs-build:bookworm).
set -euo pipefail

HOST="${NCRS_BUILD_HOST:-logoadmin@192.168.10.49}"
ROOT="${NCRS_BUILD_ROOT:-ncrs-build}"
IMAGE="${NCRS_BUILD_IMAGE:-ncrs-build:bookworm}"
SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SLOT="$(basename "$SRC")"
SSH=(ssh -o BatchMode=yes -o ServerAliveInterval=30 "$HOST")

die() { echo "remote-build: $*" >&2; exit 1; }
[ $# -ge 1 ] || die "usage: remote-build.sh {cargo|pnpm|sh|fetch|clean|image} ..."
mode="$1"; shift

# Single-quote an argument list for the remote shell.
quote() { local o="" a; for a in "$@"; do o+=" $(printf '%q' "$a")"; done; printf '%s' "$o"; }

sync_src() {
    "${SSH[@]}" "mkdir -p $ROOT/src/$SLOT $ROOT/cargo $ROOT/target $ROOT/pnpm"
    rsync -az --delete \
        --exclude '.git' --exclude 'target' --exclude 'target-*' \
        --exclude 'node_modules' --exclude '.svelte-kit' --exclude 'build' \
        --exclude 'docker/e2e/ncrs/ncrs.deb' --exclude 'dist' \
        "$SRC/" "$HOST:$ROOT/src/$SLOT/"
}

ensure_image() {
    if ! "${SSH[@]}" "docker image inspect $IMAGE >/dev/null 2>&1"; then
        echo "remote-build: building $IMAGE (first use; pulls rust:1-bookworm)" >&2
        "${SSH[@]}" "mkdir -p $ROOT/image"
        rsync -az "$SRC/docker/build/Dockerfile" "$HOST:$ROOT/image/Dockerfile"
        "${SSH[@]}" "docker build -t $IMAGE $ROOT/image"
    fi
}

# Run $2.. inside $1 (an image) with the checkout mounted, under the host-wide lock.
run_in() {
    local image="$1"; shift
    "${SSH[@]}" "cd \$HOME/$ROOT && flock \$HOME/$ROOT/lock \
        docker run --rm --user \$(id -u):\$(id -g) \
        -v \$HOME/$ROOT/src/$SLOT:/src -w /src \
        -v \$HOME/$ROOT/cargo:/cargo -v \$HOME/$ROOT/target:/target -v \$HOME/$ROOT/pnpm:/pnpm \
        -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target -e HOME=/tmp \
        -e PNPM_HOME=/pnpm -e npm_config_store_dir=/pnpm/store -e CI=1 \
        $image $(quote "$@")"
}

case "$mode" in
    cargo)  ensure_image; sync_src; run_in "$IMAGE" cargo "$@" ;;
    sh)     ensure_image; sync_src; run_in "$IMAGE" sh -c "$*" ;;
    pnpm)   sync_src; run_in node:22-bookworm sh -c "COREPACK_HOME=/pnpm/corepack corepack pnpm $(quote "$@")" ;;
    image)  "${SSH[@]}" "docker rmi $IMAGE 2>/dev/null || true"; ensure_image ;;
    fetch)  [ $# -eq 2 ] || die "fetch <path under the target dir, e.g. release/ncrs> <local dest>"
            mkdir -p "$(dirname "$2")"; rsync -az "$HOST:$ROOT/target/$1" "$2" ;;
    host)   sync_src
            "${SSH[@]}" "cd \$HOME/$ROOT/src/$SLOT && NCRS_TARGET=\$HOME/$ROOT/target sh -c $(printf '%q' "$*")" ;;
    e2e)    ensure_image; sync_src
            run_in "$IMAGE" cargo build --release -p ncrs_core -p ncrs_passthrough --bin ncrs --bin ncrs-passthrough
            # The e2e image takes the binaries out of a .deb (see .claude/skills/verify). A
            # per-slot compose project keeps parallel runs, and a wedged one, apart.
            "${SSH[@]}" "set -e; export E2E_ONLY=$(printf %q "${E2E_ONLY:-}"); cd \$HOME/$ROOT/src/$SLOT; d=\$(mktemp -d); \
                mkdir -p \$d/pkg/usr/bin \$d/pkg/usr/libexec/ncrs \$d/pkg/DEBIAN; \
                cp \$HOME/$ROOT/target/release/ncrs \$d/pkg/usr/bin/ncrs; \
                cp \$HOME/$ROOT/target/release/ncrs-passthrough \$d/pkg/usr/libexec/ncrs/ncrs-passthrough; \
                printf 'Package: ncrs\nVersion: 0.0.0-e2e\nArchitecture: amd64\nMaintainer: e2e <e2e@local>\nDescription: e2e\n' > \$d/pkg/DEBIAN/control; \
                dpkg-deb --build \$d/pkg docker/e2e/ncrs/ncrs.deb >/dev/null; rm -rf \$d; \
                flock \$HOME/$ROOT/e2e.lock env COMPOSE_PROJECT_NAME=ncrs_e2e_$(printf %s "$SLOT" | tr -c 'a-z0-9' _) PREBUILT_BINARY=1 scripts/e2e.sh" ;;
    clean)  "${SSH[@]}" "rm -rf \$HOME/$ROOT/target \$HOME/$ROOT/src \$HOME/$ROOT/pnpm" ;;
    *)      die "unknown mode '$mode'" ;;
esac
