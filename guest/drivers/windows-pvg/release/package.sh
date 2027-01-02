#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Lays out the Windows graphics driver's release package, exactly as the Mac app's installer
# expects it (mac/host/src/install/driver.rs), from files that are ALREADY SIGNED. It
# signs nothing, holds no key, and uploads nothing: it copies the files into a folder under the
# names they are published by, writes the manifest with a SHA-256 for each, and stops.
#
# The shape is the Linux and Windows releases': files named guesthouse-WHAT-VERSION-NAME, a .sha256
# beside each, and a guesthouse-windows-driver-latest.json (like guesthouse-windows-latest.json) that
# names the version and every file's SHA-256. Integrity is those SHA-256 sums over https from the
# owner's file site, which only the release workflow writes to; nothing here is signed or signs.
#
# Usage: package.sh SIGNED_DIR OUT_DIR [VERSION]
#   SIGNED_DIR  holds, signed by the release build: ruxnwddm.sys, ruxnwddm-full.inf,
#               ruxnwddm-full.cat, ruxnumd.dll, winemetal.dll, ruxndxgi.dll, ruxnd3d11.dll,
#               ruxnd3d12.dll, ruxnvk.dll, ruxnvk_icd.json, ruxngl.dll, guesthouse-kosm-panel.exe, and the PUBLIC
#               certificate ruxn-driver.cer.
#               (install.ps1 comes from beside this script.)
#   OUT_DIR     is made, and gets the files as guesthouse-windows-driver-VERSION-NAME and the
#               manifest guesthouse-windows-driver-latest.json, ready to be published flat at
#               https://files.ruxn.com/p/guesthouse/ by whoever publishes releases.
#   VERSION     three numbers; without it, the first three of the INF's DriverVer.
#   RUXN_PDB_ROOT  optional build root of these same ARM64X binaries. Keep a
#                  private zip beside OUT_DIR, outside the files to publish.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
signed=${1:?usage: package.sh SIGNED_DIR OUT_DIR [VERSION]}
out=${2:?usage: package.sh SIGNED_DIR OUT_DIR [VERSION]}

# What the installer needs, by the name each has in the package.
names="install.ps1 GuesthouseResize.cs ruxn-driver.cer ruxnwddm.sys ruxnwddm-full.inf ruxnwddm-full.cat ruxnumd.dll winemetal.dll ruxndxgi.dll ruxnd3d11.dll ruxnd3d12.dll ruxnvk.dll ruxnvk_icd.json ruxngl.dll ruxnumd32.dll winemetal32.dll ruxndxgi32.dll ruxnd3d11_32.dll ruxnd3d12_32.dll ruxnvk32.dll ruxnvk32_icd.json ruxngl32.dll guesthouse-kosm-panel.exe"

# A package never carries a private key, whoever made it.
for file in "$signed"/*; do
	case $(basename "$file" | tr '[:upper:]' '[:lower:]') in
	*.pfx | *.p12 | *.pvk | *.key | *.snk)
		echo "package.sh: $file looks like a private key. A package carries the public certificate only." >&2
		exit 1
		;;
	esac
done

source_of() {
	case "$1" in
	install.ps1 | GuesthouseResize.cs) echo "$here/$1" ;;
	*) echo "$signed/$1" ;;
	esac
}

for name in $names; do
	if [ ! -f "$(source_of "$name")" ]; then
		echo "package.sh: $(source_of "$name") is not there." >&2
		exit 1
	fi
done

version=${3:-}
if [ -z "$version" ]; then
	# DriverVer = 11/26/2026,0.3.39.0 -> 0.3.39
	version=$(sed -n 's/^DriverVer *= *[0-9/]*, *\([0-9]*\.[0-9]*\.[0-9]*\)\..*/\1/p' "$signed/ruxnwddm-full.inf" | head -n 1)
fi
case $version in
[0-9]*.[0-9]*.[0-9]*) ;;
*)
	echo "package.sh: the version is not three numbers: '$version'." >&2
	exit 1
	;;
esac

mkdir -p "$out"
manifest=$out/guesthouse-windows-driver-latest.json
printf '{"version": "%s", "files": [' "$version" >"$manifest"
first=1
for name in $names; do
	published=guesthouse-windows-driver-$version-$name
	cp "$(source_of "$name")" "$out/$published"
	sum=$(shasum -a 256 "$out/$published" | awk '{print $1}')
	# Beside each file its .sha256 in sha256sum's own format, as the Linux and Windows releases
	# publish theirs (scripts/files-publish.sh takes FILE and FILE.sha256).
	printf '%s  %s\n' "$sum" "$published" >"$out/$published.sha256"
	[ $first = 1 ] || printf ', ' >>"$manifest"
	first=0
	printf '{"name": "%s", "as": "%s", "sha256": "%s"}' "$published" "$name" "$sum" >>"$manifest"
done
printf ']}\n' >>"$manifest"
# The "latest" file is the one a release replaces (files-publish.sh --replace); every other file
# is published once and never changes, which is why each has the version in its name.
echo "package.sh: wrote $manifest and $(printf '%s\n' "$names" | wc -w | tr -d ' ') files for $version in $out"

# Ask for this separately. PDBs may give away source names and paths.
if [ -n "${RUXN_PDB_ROOT:-}" ]; then
	(
		umask 077
		symbols=$(cd "$out/.." && pwd)/guesthouse-windows-driver-$version-symbols.zip
		build=$RUXN_PDB_ROOT/build
		set -- "$build/ruxnwddm/ruxnwddm.pdb" "$build/ruxnwddm/ruxnumd.pdb" "$build/dxmt-win/obj/winemetal.pdb" \
			"$build/dxmt-win/arm64x/ruxndxgi.pdb" "$build/dxmt-win/arm64x/ruxnd3d11.pdb" "$build/dxmt-win/arm64x/ruxnd3d12.pdb"
		vk=$build/vk-win/full/arm64x/ruxnvk.pdb
		if [ -f "$vk" ]; then set -- "$@" "$vk"; fi
		tmp=$(mktemp "$symbols.XXXXXX")
		trap 'rm -f "$tmp"' EXIT
		zip -jqMM - "$@" > "$tmp"
		mv "$tmp" "$symbols"
		echo "package.sh: kept $symbols"
	)
fi
