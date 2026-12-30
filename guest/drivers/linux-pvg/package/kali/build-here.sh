#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# Usage: sh guest/drivers/linux-pvg/package/kali/build-here.sh ROOT OUT
# Run as root inside a fresh Kali rolling arm64 container. Builds the two Kali
# 2026.3 packages (guesthouse-kosm-kmod.deb and guesthouse-kosm-mesa.deb),
# SHA256SUMS, and guesthouse-linux-driver-latest.json into OUT.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "${1:?expected repo root}" && pwd)
out=${2:?expected output folder}
abi=7.1.5+kali-arm64
pool=https://http.kali.org/kali/pool/main/l/linux
# shellcheck source=../lib.sh
. "$here/../lib.sh"

export DEBIAN_FRONTEND=noninteractive
apt-get -q update
apt-get -q -y install --no-install-recommends \
	build-essential bc bison flex libelf-dev libssl-dev dwarves curl ca-certificates git \
	gcc-15-for-host linux-base \
	python3 dpkg-dev kmod binutils xz-utils tar \
	meson ninja-build pkg-config cmake python3-mako python3-yaml python3-packaging python3-ply \
	glslang-tools spirv-tools spirv-tools-dev llvm-21-dev clang-21 lld-21 \
	libclang-21-dev libclang-cpp21-dev libclc-21-dev libllvmspirvlib-21-dev \
	libvulkan-dev libdrm-dev libexpat1-dev libudev-dev libwayland-dev wayland-protocols \
	libx11-dev libx11-xcb-dev libxext-dev libxfixes-dev libxcb1-dev libxcb-dri3-dev \
	libxcb-present-dev libxcb-shm0-dev libxcb-sync-dev libxcb-xfixes0-dev libxcb-randr0-dev \
	libxcb-keysyms1-dev libxshmfence-dev libxxf86vm-dev libxrandr-dev \
	libwayland-egl-backend-dev libzstd-dev zlib1g-dev libdisplay-info-dev

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fetch_deb() {
	url=$1 want=$2 dest=$3
	curl -fsSL --retry 3 -o "$dest" "$url"
	got=$(pvg_sha256 "$dest")
	[ "$got" = "$want" ] || { echo "SHA-256 mismatch for $url ($got != $want)" >&2; exit 1; }
}

fetch_deb "$pool/linux-base-7.1.5%2Bkali-arm64_7.1.5-1kali1_arm64.deb" \
	741a3a41a48cb6d359a2055a17a401d160242e5c097c23f5ca1444c23f955a33 \
	"$work/linux-base-arm64.deb"
fetch_deb "$pool/linux-headers-7.1.5%2Bkali-common_7.1.5-1kali1_all.deb" \
	67e05cdb67199bc40fde8108d278062efff5fd94b8242b6688fb87c481f8cba4 \
	"$work/headers-common.deb"
fetch_deb "$pool/linux-kbuild-7.1.5%2Bkali_7.1.5-1kali1_arm64.deb" \
	0c2dffa3351d9bfa533c01b350bc80d5a8cefef98903ac44a338a650c9e2f735 \
	"$work/kbuild.deb"
fetch_deb "$pool/linux-headers-7.1.5%2Bkali-arm64_7.1.5-1kali1_arm64.deb" \
	7b3fd7ec556c8a8945a03d1bab05523b065caedfe0577cec0dfa6ef159dc44b4 \
	"$work/headers-arm64.deb"
dpkg -i "$work/linux-base-arm64.deb" "$work/headers-common.deb" "$work/kbuild.deb" "$work/headers-arm64.deb"

cp -RL "$root/guest/drivers/linux-pvg/driver" "$work/driver"
cp -RL "$root/guest/drivers/linux-pvg/uapi" "$work/uapi"
make -C "/lib/modules/$abi/build" M="$work/driver" modules
objcopy --strip-debug "$work/driver/pvg.ko" "$work/pvg.ko"

pin=$(pvg_kosm_pin "$root")
[ -n "$pin" ] || { echo "could not read MESA_COMMIT pin" >&2; exit 1; }
mkdir -p "$work/dl"
pvg_fetch_mesa "$work/kosm-src" "$pin"
pvg_fetch_protocols "$work/dl/wayland-protocols-1.50.tar.xz"
PATH="/usr/lib/llvm-21/bin:$PATH" HOME=$work PVG_MESA_KIND=kosm PVG_KOSM_X86_BUILD=no sh "$here/../vm-mesa.sh"

icd=$work/kosm-stage/opt/kosm-mesa/lib/libvulkan_kosmickrisp.so
mkdir -p "$out"
set -- "$out" --module "$work/pvg.ko" --mesa "$work/kosm-src" --icd "$icd"
if readelf -d "$icd" | grep -q 'libSPIRV-Tools\.so'; then
	spirv=$(ldd "$icd" | awk '/libSPIRV-Tools\.so/ {print $3; exit}')
	[ -f "$spirv" ] || { echo "could not resolve libSPIRV-Tools.so" >&2; exit 1; }
	license=$(ls /usr/share/doc/libspirv-tools*/copyright 2>/dev/null | head -n 1 || true)
	[ -n "$license" ] || license=$work/kosm-src/licenses/Apache-2.0
	set -- "$@" --spirv "$spirv" --spirv-license "$license"
fi
python3 "$here/build.py" "$@"
(cd "$out" && sha256sum -c SHA256SUMS)
version=$(tr -d '[:space:]' < "$here/../version.txt")
pvg_write_manifest_files "$out" "$version" guesthouse-kosm-kmod.deb guesthouse-kosm-mesa.deb SHA256SUMS
