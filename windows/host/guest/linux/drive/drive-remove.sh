#!/bin/sh
# Takes Guesthouse's setup back out of a system started from the host's drive: exactly what
# /var/lib/guesthouse/manifest lists, last change first (drive-manifest.sh): files it added go, files
# it changed get their copies back, folders it put in go, units are disabled, DKMS modules removed,
# packages it installed marked as no longer needed, the initramfs and the loader's cache made again.
# Guest mode's files are taken away first, as guest-mode.sh would on the bare machine. Then this
# script and drive-manifest.sh go too, as the manifest lists them. Run as root, in the guest by the
# setup's boot from the host's disk (drive-setup.sh remove) or by hand on the bare machine.
set -u
here=$(cd "$(dirname "$0")" && pwd)
[ "$(id -u)" = 0 ] || [ -n "${GH_ROOT:-}" ] || {
    echo "drive-remove.sh: run it as root"
    exit 1
}
# shellcheck source=drive-manifest.sh
. "$here/drive-manifest.sh"
# What guest-mode.sh writes at each start under Hyper-V, which the manifest doesn't list.
for file in /etc/ld.so.conf.d/00-ghkms-mesa.conf /etc/ld.so.conf.d/ld.wsl.conf \
    /etc/environment.d/90-guesthouse.conf /etc/vulkan/icd.d/guesthouse-dzn.json; do
    rm -f "$GH_ROOT$file"
done
gh_run systemctl stop guesthouse-drive-presenter.service 2> /dev/null
gh_undo
ended=$?
[ "$ended" = 0 ] && echo "Guesthouse's changes are undone" || echo "some of Guesthouse's changes couldn't be undone"
exit "$ended"
