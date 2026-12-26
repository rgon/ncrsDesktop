#!/usr/bin/env bash
# Builds the .rpm from source in an openSUSE Tumbleweed container (needs docker)
# and leaves it in dist/. Used by the rpm and build-release jobs in ci.yml.
#
# The image and the repository are the same dated snapshot. With the rolling
# ones, a snapshot being published breaks the dependency install for hours: see
# tumbleweed-pin-repos.sh. If a snapshot's image, repository or packages cannot
# be fetched, the next older one is tried. A failure of the build itself is not
# retried.
#
# In GitHub Actions the image used is exported as TUMBLEWEED_IMAGE for test-rpm.sh.
set -euo pipefail
cd "$(dirname "$0")/.."

IMAGE_REPO=registry.opensuse.org/opensuse/tumbleweed
MAX_SNAPSHOTS=4
DEPS_FAILED=75

# Newest first.
SNAPSHOTS="$(curl -fsSL --retry 5 --retry-all-errors --retry-delay 10 \
    http://download.opensuse.org/history/list | grep -xE '20[0-9]{6}' | sort -r)"

tried=0
for snapshot in $SNAPSHOTS; do
    [[ $tried -lt $MAX_SNAPSHOTS ]] || break
    image="$IMAGE_REPO:$snapshot"
    # Not every snapshot has an image.
    docker pull -q "$image" || continue
    tried=$((tried + 1))
    echo "→ Building in Tumbleweed snapshot $snapshot"

    rc=0
    docker run --rm -v "$PWD":/src -w /src -e TUMBLEWEED_HOSTS \
        -e OWNER="$(id -u):$(id -g)" -e DEPS_FAILED="$DEPS_FAILED" "$image" bash -ec '
        deps="$(sed -n "s/^BuildRequires:[[:space:]]*//p" packaging/ncrs.spec)"
        { bash scripts/tumbleweed-pin-repos.sh &&
          zypper -n install --no-recommends rpm-build git $deps; } || exit "$DEPS_FAILED"
        git config --global --add safe.directory /src
        bash scripts/build-rpm.sh --out-dir dist
        chown -R "$OWNER" dist' || rc=$?

    if [[ $rc -eq 0 ]]; then
        if [[ -n "${GITHUB_ENV:-}" ]]; then echo "TUMBLEWEED_IMAGE=$image" >> "$GITHUB_ENV"; fi
        exit 0
    fi
    [[ $rc -eq $DEPS_FAILED ]] || exit "$rc"
    echo "warning: could not install the build dependencies from snapshot $snapshot" >&2
done
echo "error: no Tumbleweed snapshot could provide the build dependencies" >&2
exit 1
