# syntax=docker/dockerfile:1
#
# Build/test toolchain used by scripts/remote-build.sh on a machine that has
# Docker but no Rust. bookworm on purpose: binaries built here run in the e2e
# image (debian:bookworm-slim, glibc 2.36) — see .claude/skills/verify.
#
# mold: .cargo/config.toml forces `-fuse-ld=mold`.
# The webkit/gtk/appindicator packages are only for `cargo check -p ncrs-gui`.
FROM rust:1-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends \
        mold clang libfuse3-dev fuse3 pkg-config libssl-dev libdbus-1-dev \
        libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
        librsvg2-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev \
        python3 \
    && rm -rf /var/lib/apt/lists/*
RUN rustup component add clippy
