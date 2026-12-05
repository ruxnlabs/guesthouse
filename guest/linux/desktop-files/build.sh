#!/bin/bash
# Builds a Linux release's desktop files for the Windows host, in a guest of that release (Ubuntu,
# Fedora, Debian or Arch), as root: Guesthouse's Mesa (upstream Mesa with the ghkms patches, d3d12 and Dozen) packed
# as ghkms-mesa.tar.gz, beside the presenter if one is given. They go in OUT/DISTRO-RELEASE, the
# folder windows-setup.ps1 -DesktopFiles packs and the service looks in for a machine made with a
# desktop on that release (guest\linux-desktop\DISTRO-RELEASE beside it).
#
# For now they're built on the owner's PC (owner, 2026-12-03), in a plain guest of each release.
#
# Usage: build.sh PATCHES OUT [PRESENTER]
#   PATCHES   a folder of the ghkms patches for Mesa (git am order)
#   OUT       where DISTRO-RELEASE/ is made
#   PRESENTER a built guesthouse-presenter (cargo build --release -p guesthouse-presenter); one
#             build serves every release, as it needs glibc 2.34 at most
set -euo pipefail
patches=$(realpath "$1")
out=$(realpath -m "$2")
presenter=${3:-}
mesa_tag=mesa-26.2.6
src=/opt/src/ghkms-mesa

. /etc/os-release
# A rolling release (Arch) has no VERSION_ID.
release="$ID-${VERSION_ID:-rolling}"
case $ID in
ubuntu)
    export DEBIAN_FRONTEND=noninteractive
    sed -i 's/^Types: deb$/Types: deb deb-src/' /etc/apt/sources.list.d/ubuntu.sources 2> /dev/null || true
    apt-get update -q
    apt-get build-dep -y -q mesa
    apt-get install -y -q git meson ninja-build
    libdir=lib/x86_64-linux-gnu
    ;;
fedora)
    dnf install -y dnf-plugins-core git meson ninja-build
    dnf builddep -y mesa
    libdir=lib64
    ;;
debian)
    # Debian has no build of it beside the service: a Debian guest's desktop.sh runs this as it installs.
    export DEBIAN_FRONTEND=noninteractive
    sed -i 's/^Types: deb$/Types: deb deb-src/' /etc/apt/sources.list.d/debian.sources 2> /dev/null || true
    # Debian's installer writes deb-src lines already (seen: apt warns of each twice once more are added).
    if [ -f /etc/apt/sources.list ] && ! grep -q '^deb-src ' /etc/apt/sources.list; then
        sed -i 's/^deb \(.*\)$/deb \1\ndeb-src \1/' /etc/apt/sources.list
    fi
    apt-get update -q
    # With backports' kernel, libelf comes from backports and stable's libelf-dev can't go beside it
    # (seen on Debian 13): backports' libelf-dev first. Backports has no Mesa source, so build-dep
    # can't be pointed at it (seen: "Unable to find a source package for mesa").
    codename=$(. /etc/os-release && echo "$VERSION_CODENAME")
    if grep -rqs "$codename-backports" /etc/apt/sources.list /etc/apt/sources.list.d; then
        apt-get install -y -q -t "$codename-backports" libelf-dev
    fi
    apt-get build-dep -y -q mesa
    apt-get install -y -q git meson ninja-build
    libdir=lib/x86_64-linux-gnu
    ;;
arch)
    # A rolling release: its Mesa is built on the guest as it installs, against its own LLVM, as a
    # build made ahead would stop loading at Arch's next LLVM.
    pacman -S --needed --noconfirm base-devel git meson ninja python-mako python-packaging python-yaml \
        glslang libclc llvm clang spirv-llvm-translator spirv-tools wayland wayland-protocols libdrm \
        libglvnd libx11 libxcb libxext libxfixes libxrandr libxshmfence libxxf86vm libxdamage expat zstd \
        elfutils lm_sensors libdisplay-info
    libdir=lib
    ;;
*)
    echo "build.sh: $ID isn't a release Guesthouse's desktops are made for (Ubuntu, Fedora, Debian, Arch)." >&2
    exit 1
    ;;
esac

if [ ! -d "$src/.git" ]; then
    mkdir -p "$(dirname "$src")"
    git clone -q --depth 1 -b "$mesa_tag" https://gitlab.freedesktop.org/mesa/mesa.git "$src"
fi
cd "$src"
# The clone is one commit deep, the tag; the patches go on it afresh each time.
git am --abort 2> /dev/null || true
git checkout -q -B ghkms "$(git rev-list --max-parents=0 HEAD | tail -n 1)"
git reset -q --hard
git -c user.name=build -c user.email=build@localhost am -q "$patches"/*.patch
rm -rf build
meson setup --prefix=/opt/ghkms-mesa --buildtype=release \
    -D gallium-drivers=llvmpipe,d3d12 -D vulkan-drivers=swrast,microsoft-experimental \
    -D microsoft-clc=enabled -D glvnd=enabled -D platforms=x11,wayland \
    -D vulkan-layers=device-select build/
ninja -C build
# Installed into a stage, not /opt itself: a desktop guest's own desktop runs on /opt/ghkms-mesa.
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
DESTDIR=$stage ninja -C build install

# ghkms is on the faux bus, which libdrm knows from 2.4.126 on (its d870a12c): with an older one,
# drmGetDevice2 refuses its node and wlroots can't start (seen on Debian 13, which has 2.4.124).
# A newer libdrm then goes beside Mesa, first in the loader's cache with it.
if ! pkg-config --atleast-version=2.4.126 libdrm; then
    drm_src=$(dirname "$src")/libdrm
    [ -d "$drm_src/.git" ] || git clone -q --depth 1 -b libdrm-2.4.134 https://gitlab.freedesktop.org/mesa/libdrm.git "$drm_src"
    rm -rf "$drm_src/build"
    meson setup --prefix=/opt/ghkms-mesa --libdir="$libdir" --buildtype=release -D tests=false \
        -D man-pages=disabled -D valgrind=disabled -D cairo-tests=disabled "$drm_src/build" "$drm_src"
    ninja -C "$drm_src/build"
    DESTDIR=$stage ninja -C "$drm_src/build" install
fi

mkdir -p "$out/$release"
tar -czf "$out/$release/ghkms-mesa.tar.gz" -C "$stage/opt" ghkms-mesa
if [ -n "$presenter" ]; then
    install -m 0755 "$presenter" "$out/$release/guesthouse-presenter"
fi
echo "Made $out/$release:"
ls -la "$out/$release"
# What it links to, for desktop.sh's package list on this release.
echo "Links to:"
ldd "$stage/opt/ghkms-mesa/$libdir"/libgallium-*.so "$stage/opt/ghkms-mesa/$libdir/libvulkan_dzn.so" \
    | awk '/=>/ { print $1 }' | sort -u | tr '\n' ' '
echo
