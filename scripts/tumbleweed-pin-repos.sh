#!/usr/bin/env bash
# Runs INSIDE an openSUSE container: points zypper at the frozen repository of
# the snapshot the image was made from, and refreshes it.
#
# The rolling repository (tumbleweed/repo/oss) is replaced in place while a
# snapshot is published. For hours its index can name files its mirrors have
# already dropped, and it can be older than the image. history/<snapshot> never
# changes and matches the image exactly. The other repositories the image
# enables (update, non-oss, openh264) are not needed and can only fail.
#
# Exits 0 without touching anything on other distributions. Exits 1 when no
# host has a usable copy of the snapshot.
#
# TUMBLEWEED_HOSTS overrides the hosts to try, in order. The first serves the
# files itself; download.opensuse.org redirects to mirrors.
set -euo pipefail

. /etc/os-release
[[ "$ID" == opensuse-tumbleweed ]] || exit 0

mkdir -p /etc/zypp/repos.d
rm -f /etc/zypp/repos.d/*.repo
for host in ${TUMBLEWEED_HOSTS:-http://downloadcontentcdn.opensuse.org http://download.opensuse.org}; do
    printf '[repo-oss]\nname=Tumbleweed %s\nenabled=1\nautorefresh=0\nbaseurl=%s\n' \
        "$VERSION_ID" "$host/history/$VERSION_ID/tumbleweed/repo/oss/" > /etc/zypp/repos.d/repo-oss.repo
    if zypper -n refresh; then exit 0; fi
    echo "warning: snapshot $VERSION_ID is not usable from $host" >&2
done
echo "error: no usable repository for Tumbleweed snapshot $VERSION_ID" >&2
exit 1
