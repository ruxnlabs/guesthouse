#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Makes, in a Fedora build VM, the packages for Steam as an option, from what
# make-steam.sh put in ~/steam-in (this folder, the copyright file and the
# version): Guesthouse's fex-emu (Fedora's packaging of FEX 2611.1 with our
# patch, fex-emu.spec) and guesthouse-steam (guesthouse-steam.spec). They land
# in ~/steam-out; the rpmbuild trees are in ~/steam-work.
#
# fex-emu's sources: Fedora's packaging files at the commit below (the sysroot
# script, its licence list, the toolchain files, README.fedora), its x86
# sysroot from Fedora's lookaside cache, FEX and its bundled libraries from
# GitHub; every archive checked against fex-emu.sources.
# Usage: vm-steam.sh (as the user; rpmbuild and sudo dnf for the build's needs)
set -eu
in=$HOME/steam-in
out=$HOME/steam-out
work=$HOME/steam-work
version=$(cat "$in/version")
dist_repo=https://src.fedoraproject.org/rpms/fex-emu.git
dist_ref=refs/pull/24/head
dist_commit=d439c7b2ded4a22aaec50b352195aab9025d5d05
lookaside=https://src.fedoraproject.org/repo/pkgs/rpms/fex-emu
rm -rf "$out"
mkdir -p "$out" "$work"

# fex-emu.
t=$work/fex
rm -rf "$t/SOURCES" "$t/SPECS"
mkdir -p "$t/SOURCES" "$t/SPECS"
d=$work/fex-dist
if [ "$(git -C "$d" rev-parse HEAD 2>/dev/null)" != "$dist_commit" ]; then
	rm -rf "$d"
	git init -q "$d"
	git -C "$d" fetch -q --depth 1 "$dist_repo" "$dist_ref"
	git -C "$d" checkout -q --detach FETCH_HEAD
	[ "$(git -C "$d" rev-parse HEAD)" = "$dist_commit" ] || {
		echo "vm-steam: $dist_repo $dist_ref is not $dist_commit"
		exit 1
	}
fi
cp "$d/README.fedora" "$d/build-fex-sysroot.sh" "$d/fex-sysroot-macros.inc" \
	"$d/toolchain_x86_32.cmake" "$d/toolchain_x86_64.cmake" "$t/SOURCES/"
cp "$in/fex-emu.spec" "$t/SPECS/"
cp "$in/fex-thunk-fast-fpcr.patch" "$t/SOURCES/"
# The archives, kept between runs in ~/steam-work/fex-archives.
a=$work/fex-archives
mkdir -p "$a"
sudo dnf -y -q install rpm-build rpmdevtools dnf-plugins-core git-core > /dev/null
spectool -g -C "$a" --define "_sourcedir $t/SOURCES" "$t/SPECS/fex-emu.spec" > /dev/null 2>&1 || true
sed -n 's/^SHA512 (\(.*\)) = \(.*\)$/\1 \2/p' "$in/fex-emu.sources" | while read -r f sum; do
	if [ ! -f "$a/$f" ] || [ "$(sha512sum "$a/$f" | cut -d ' ' -f 1)" != "$sum" ]; then
		case $f in
		fex-sysroot-*) curl -fsSL --retry 3 -o "$a/$f" "$lookaside/$f/sha512/$sum/$f" ;;
		*) echo "vm-steam: $f is missing or not as fex-emu.sources says"; exit 1 ;;
		esac
	fi
	[ "$(sha512sum "$a/$f" | cut -d ' ' -f 1)" = "$sum" ] || { echo "vm-steam: $f: SHA-512 differs"; exit 1; }
	cp "$a/$f" "$t/SOURCES/"
done
# The log is the user's own file.
# shellcheck disable=SC2024
sudo dnf -y -q builddep --define "_sourcedir $t/SOURCES" "$t/SPECS/fex-emu.spec" > "$work/fex-builddep.log" 2>&1 ||
	{ tail -20 "$work/fex-builddep.log"; echo "vm-steam: fex-emu's build needs could not be installed"; exit 1; }
echo "vm-steam: fex-emu: rpmbuild from $(date -u +%H:%M:%S)"
rpmbuild -bb --define "_topdir $t" --define "_smp_ncpus_max ${PVG_JOBS:-4}" "$t/SPECS/fex-emu.spec" > "$work/fex-build.log" 2>&1 ||
	{ tail -30 "$work/fex-build.log"; echo "vm-steam: rpmbuild of fex-emu failed"; exit 1; }
echo "vm-steam: fex-emu: done at $(date -u +%H:%M:%S)"
find "$t/RPMS" -name '*.rpm' ! -name '*-debuginfo-*' ! -name '*-debugsource-*' -exec cp {} "$out/" \;

# guesthouse-steam.
s=$work/steam
rm -rf "$s"
mkdir -p "$s/SOURCES" "$s/SPECS"
cp "$in/guesthouse-steam" "$in/guesthouse-steam.desktop" "$in/Steam_730_cs2.json" "$in/vulkan-thunk.json" \
	"$in/fex-config.json" "$s/SOURCES/"
cp "$in/copyright" "$s/SOURCES/copyright"
sed "s|@VERSION@|$version|g" "$in/guesthouse-steam.spec" > "$s/SPECS/guesthouse-steam.spec"
rpmbuild -bb --quiet --define "_topdir $s" "$s/SPECS/guesthouse-steam.spec" > "$work/steam-build.log" 2>&1 ||
	{ tail -30 "$work/steam-build.log"; echo "vm-steam: rpmbuild of guesthouse-steam failed"; exit 1; }
find "$s/RPMS" -name '*.rpm' -exec cp {} "$out/" \;

for f in "$out"/*.rpm; do
	echo "vm-steam: $(rpm -qp --qf '%{NAME} %{VERSION}-%{RELEASE} %{ARCH} %{SIZE}' "$f")"
done
