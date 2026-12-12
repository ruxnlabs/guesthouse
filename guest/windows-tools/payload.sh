#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Lays out what Guesthouse Tools installs in an x64 Windows guest (the payload of windows/setup built
# with its `tools` feature) from a build. It signs nothing, holds no key and uploads nothing: it copies
# the files into the shape setup.ps1 expects and stops.
#
# Usage: payload.sh BUILD_DIR OUT_DIR
#   BUILD_DIR  holds, as built:
#                GuesthouseDisplay.dll, GuesthouseDisplay.inf   guest/drivers/windows-display/BUILDING.md
#                GuesthouseDisplay.cat   the driver's catalog, made unsigned on the machine that built the
#                                        driver, over a folder holding those two files and nothing else:
#                                        powershell -File guest/drivers/windows-display/setup/make-catalog.ps1 FOLDER
#                                        Without one the guest signs the build itself, as the hosts do now.
#                guesthouse-screen-helper.exe   cargo build --release -p guesthouse-screen-helper (Windows)
#                nvapi64.dll                    guest/nvapi-shim/nvapi-shim.sh
#                uninstall.exe   optional: guesthouse-setup --pack --uninstaller --exe TOOLS_EXE --version V
#                                --out BUILD_DIR/uninstall.exe, so that the signing below covers it too
#   OUT_DIR    is made new:
#                setup.ps1                      from beside this script
#                driver/sign-and-install.ps1    the driver's install script, which both the hosts and this run
#                driver/vdd_settings.xml
#                driver/pkg/GuesthouseDisplay.dll, .inf, .cat
#                guesthouse-screen-helper.exe
#                nvapi64.dll
#                uninstall.exe                  when BUILD_DIR has one
#                LICENSE, driver/LICENSE, driver/LICENSE-MS-PL
#
# Signing, in two hand-offs to the signing PC (scripts/sign/sign.sh in the lab; it signs .exe .dll .cat in
# place and leaves alone what already carries a signature):
#   1. OUT_DIR, whole. Every exe and DLL and the catalog arrive unsigned; sign.sh signs each of them.
#      The catalog may be signed before or after the DLL in it: it holds the DLL's Authenticode hash,
#      which leaves out the DLL's own signature, so one embedded later does not change it (seen with
#      osslsigncode verify -catalog, 2026-12-11). What the catalog may not outlive is any other change to
#      the DLL or the INF: it is made from the final build, before this script runs.
#   2. The setup packed around the signed OUT_DIR:
#        guesthouse-setup --pack --exe TOOLS_EXE --payload OUT_DIR --version V --out guesthouse-tools-setup-V.exe
#      where TOOLS_EXE is windows/setup built for x86_64-pc-windows-msvc with --features tools, and
#      guesthouse-setup the packer built for the machine that packs. Signing the packed exe changes nothing
#      the program reads; guesthouse-setup --check FILE reads the signed copy back.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
display=$repo/guest/drivers/windows-display
build=${1:?usage: payload.sh BUILD_DIR OUT_DIR}
out=${2:?usage: payload.sh BUILD_DIR OUT_DIR}
die() {
	echo "payload.sh: $*" >&2
	exit 1
}

# A package never carries a private key, whoever made it.
for file in "$build"/*; do
	case $(basename "$file" | tr '[:upper:]' '[:lower:]') in
	*.pfx | *.p12 | *.pvk | *.key | *.snk) die "$file looks like a private key. A package carries none." ;;
	esac
done

for name in GuesthouseDisplay.dll GuesthouseDisplay.inf guesthouse-screen-helper.exe nvapi64.dll; do
	[ -s "$build/$name" ] || die "$build/$name is not there."
done
for name in GuesthouseDisplay.dll guesthouse-screen-helper.exe nvapi64.dll; do
	[ "$(head -c 2 "$build/$name")" = MZ ] || die "$build/$name isn't a Windows program."
done
! grep -q '\$ARCH\$\|\$UMDFVERSION\$' "$build/GuesthouseDisplay.inf" ||
	die "$build/GuesthouseDisplay.inf is the source's, not the build's."
if [ -f "$build/GuesthouseDisplay.cat" ]; then
	# A catalog is a PKCS#7 file: DER, starting with a SEQUENCE.
	[ "$(head -c 1 "$build/GuesthouseDisplay.cat" | od -An -tx1 | tr -d ' ')" = 30 ] ||
		die "$build/GuesthouseDisplay.cat isn't a catalog."
	for name in GuesthouseDisplay.dll GuesthouseDisplay.inf; do
		[ ! "$build/$name" -nt "$build/GuesthouseDisplay.cat" ] ||
			die "$build/$name is newer than the catalog: make the catalog again from this build."
	done
else
	echo "payload.sh: no GuesthouseDisplay.cat in $build: each guest will sign the driver itself, with a root of its own" >&2
fi

[ ! -e "$out" ] || die "$out is there already; name a new folder."
mkdir -p "$out/driver/pkg"
cp "$here/setup.ps1" "$out/setup.ps1"
cp "$display/setup/sign-and-install.ps1" "$display/vdd_settings.xml" "$display/LICENSE" "$display/LICENSE-MS-PL" "$out/driver/"
for name in GuesthouseDisplay.dll GuesthouseDisplay.inf GuesthouseDisplay.cat; do
	if [ -f "$build/$name" ]; then cp "$build/$name" "$out/driver/pkg/$name"; fi
done
cp "$build/guesthouse-screen-helper.exe" "$out/guesthouse-screen-helper.exe"
cp "$build/nvapi64.dll" "$out/nvapi64.dll"
if [ -f "$build/uninstall.exe" ]; then cp "$build/uninstall.exe" "$out/uninstall.exe"; fi
cp "$repo/LICENSE" "$out/LICENSE"

echo "payload.sh: $(find "$out" -type f | wc -l | tr -d ' ') files in $out; hand-off 1 is that folder" >&2
