#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Makes the packages for Steam as an option in a Fedora guest, in the Fedora
# build VM (vm.sh, with PVG_VM naming the VM made for Fedora 45), into OUT_DIR:
#   fex-emu-2611.1-1.1.guesthouse.fc45 and its subpackages   FEX with our patch
#   guesthouse-steam-V-1.fc45.noarch.rpm                     the command, menu entry and settings
# They are installed beside the driver's packages, after them:
#   dnf install ./fex-emu-*.rpm ./fex-emu-thunks-*.rpm ./fex-emu-filesystem-*.rpm ./guesthouse-steam-*.rpm
#
# fex-emu carries a patch that is not part of FEX and was written with an AI
# assistant (fex-thunk-fast-fpcr.patch): it is never to be sent to FEX.
#
# Usage: make-steam.sh PROJECT_ROOT OUT_DIR
# Environment: PVG_VERSION (version.txt), PVG_VM_UP (yes: the build VM runs already)
set -eu
root=$(cd "$1" && pwd)
out=$2
here=$root/guest/drivers/linux-pvg/package
version=${PVG_VERSION:-$(cat "$here/version.txt")}
vm="sh $here/vm.sh $root"
if [ "${PVG_VM_UP:-}" != yes ]; then
	$vm start 900
	trap '$vm stop' EXIT
fi
in=$(mktemp -d /tmp/steam-pkg.XXXXXX)
cp "$here"/steam/* "$in/"
cp "$here/copyright/guesthouse-steam" "$in/copyright"
echo "$version" > "$in/version"
$vm ssh 'rm -rf ~/steam-in && mkdir ~/steam-in'
COPYFILE_DISABLE=1 tar -C "$in" -cf - . | $vm ssh 'tar -C ~/steam-in -xf - 2>/dev/null'
rm -rf "$in"
$vm ssh sh -s < "$here/steam/vm-steam.sh"
rm -rf "$out"
mkdir -p "$out"
$vm ssh 'tar -C ~/steam-out -cf - .' | tar -C "$out" -xf -
ls -l "$out"
