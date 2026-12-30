#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Builds our Mesa for Ubuntu 26.04 in the build VM, from a commit of a Mesa
# tree, and brings the install back to the Mac: OUT/stage-COMMIT (a DESTDIR
# install with opt/pvg-mesa in it), the logs beside it. Under the lock that
# keeps Mesa builds in guests apart; the VM runs at most an hour.
#
# Usage: build-mesa.sh PROJECT_ROOT MESA_TREE COMMIT [MESON_OPTION...]
# Environment: PVG_OUT (target/linux-pvg/mesa); PVG_WAYLAND_PROTOCOLS, the
#   release tarball wayland-protocols-1.50.tar.xz; PVG_VM, PVG_VM_PORT as
#   for vm.sh. PVG_VM_UP=yes: the VM runs already (no start, no stop, no
#   lock: the caller holds it). PVG_MESA_KIND=kosm: Kosmodrom's Vulkan driver
#   (vm-mesa.sh), in the VM's kosm-* folders, to OUT/kosm-stage-COMMIT (or
#   OUT/kosm-stage-COMMIT-split-MODE when PVG_KOSM_SPLIT=1|both), with
#   its x86-64 build on Fedora (PVG_KOSM_X86_BUILD, passed on to vm-mesa.sh).
#   PVG_KOSM_SPLIT=0|1|both (default 0): kosmickrisp, kosm_split, or both.
set -eu
root=$(cd "$1" && pwd)
tree=$2
commit=$(git -C "$tree" rev-parse --short=11 "$3")
shift 3
out=${PVG_OUT:-$root/target/linux-pvg/mesa}
protocols=${PVG_WAYLAND_PROTOCOLS:?names wayland-protocols-1.50.tar.xz}
vm="sh $root/guest/drivers/linux-pvg/package/vm.sh $root"
mkdir -p "$out"
if [ "${PVG_VM_UP:-}" != yes ]; then
	exec lockf -t 3600 "$out/mesa-guest.lock" env PVG_VM_UP=yes PVG_STARTED_VM=yes \
		sh "$0" "$root" "$tree" "$commit" "$@"
fi
if [ "${PVG_STARTED_VM:-}" = yes ]; then
	$vm start 3600
	trap '$vm stop' EXIT
fi
# The VM's folders (vm-mesa.sh's), and the names here, of the one or the other.
kind=${PVG_MESA_KIND:-pvg}
split_tag=
case $kind in
pvg) k='' src=mesa-src builds=build-mesa vstage=mesa-stage split=0 ;;
kosm)
	k=kosm- src=kosm-src builds="build-kosm-mesa build-kosm-mesa-x86" vstage=kosm-stage
	split=${PVG_KOSM_SPLIT:-0}
	case $split in
	0) ;;
	1|both) split_tag="-split-$split" ;;
	*) echo "build-mesa: PVG_KOSM_SPLIT is 0, 1 or both" >&2; exit 1 ;;
	esac
	;;
*) echo "build-mesa: PVG_MESA_KIND is pvg or kosm" >&2; exit 1 ;;
esac
stamp="${commit}${split_tag}"
echo "build-mesa: $tree at $commit${k:+ (Kosmodrom${split_tag:+ split=$split})}"
# The tree at that commit, and the wayland-protocols release Mesa wants
# (Ubuntu 26.04 has 1.47).
$vm ssh "rm -rf ~/$src ~/dl && mkdir -p ~/$src ~/dl"
git -C "$tree" archive "$commit" | $vm ssh "tar -C ~/$src -xf -"
cat "$protocols" |
	$vm ssh 'cat > ~/dl/wayland-protocols-1.50.tar.xz'
# A build of another commit or split mode starts its build folders again.
$vm ssh "[ \"\$(cat ~/${k}mesa-commit 2>/dev/null)\" = $stamp ] || (cd && rm -rf $builds); echo $stamp > ~/${k}mesa-commit"
status=0
$vm ssh "PVG_MESA_KIND=$kind PVG_KOSM_SPLIT=$split PVG_KOSM_X86_BUILD=${PVG_KOSM_X86_BUILD:-}" sh -s -- "$@" < "$root/guest/drivers/linux-pvg/package/vm-mesa.sh" > "$out/${k}build-$stamp.log" 2>&1 || status=$?
grep "vm-mesa\|error" "$out/${k}build-$stamp.log" | tail -60
for log in clc-setup clc-ninja mesa-setup mesa-ninja mesa-install x86-setup x86-ninja; do
	$vm ssh "cat ~/$k$log.log" > "$out/$k$log-$stamp.log" 2>/dev/null || true
done
[ $status = 0 ] || { echo "build-mesa: failed, see $out/${k}build-$stamp.log" >&2; exit 1; }
rm -rf "$out/${k}stage-$stamp"
mkdir -p "$out/${k}stage-$stamp"
$vm ssh "tar -C ~/$vstage -cf - ." | tar -C "$out/${k}stage-$stamp" -xf -
echo "build-mesa: $out/${k}stage-$stamp"
