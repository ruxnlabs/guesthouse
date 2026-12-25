#!/bin/sh
# SPDX-License-Identifier: MIT
# Build Mesa's native macOS helpers (libkk.spv, libpoly.spv, kk_clc, vtn_bindgen2)
# so the Windows Vulkan cross-build can run without target LLVM.
set -eu

[ $# -ge 1 ] || { echo "usage: sh $0 ROOT" >&2; exit 2; }
root=$(CDPATH='' cd -- "$1" && pwd)

venv=${VENV:-$root/.venv/bin}
if [ ! -x "$venv/meson" ] && [ -x "$root/.venv-py313/bin/meson" ]; then
	venv="$root/.venv-py313/bin"
fi
brew_prefix=${HOMEBREW_PREFIX:-$(brew --prefix 2>/dev/null || echo /opt/homebrew)}
mesa="$root/.tools/src/mesa"
spv_cache="$root/.tools/kk-spirv"
native_bin="$root/.tools/native-mesa-bin"

if [ ! -d "$mesa/src/kosmickrisp" ]; then
	echo "mesa-tools-build.sh: missing Mesa tree at $mesa" >&2
	exit 1
fi

export PKG_CONFIG_PATH="$brew_prefix/opt/llvm/lib/pkgconfig:$brew_prefix/opt/spirv-llvm-translator/lib/pkgconfig:$brew_prefix/opt/spirv-tools/lib/pkgconfig:$brew_prefix/opt/libclc/share/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
export PATH="$brew_prefix/opt/llvm/bin:$brew_prefix/opt/bison/bin:$venv:$brew_prefix/bin:/usr/bin:/bin"

mkdir -p "$spv_cache" "$native_bin"

spv_bdir="$root/build/mesa-spv"
if [ ! -f "$spv_bdir/build.ninja" ]; then
	"$venv/meson" setup "$spv_bdir" "$mesa" \
		--buildtype=release \
		-Dplatforms= \
		-Dgallium-drivers= \
		-Dvulkan-drivers=kosmickrisp \
		-Dkosmickrisp-bridge=stubs \
		-Dglx=disabled \
		-Degl=disabled \
		-Dopengl=false \
		-Dllvm=enabled \
		-Dmesa-clc=enabled \
		-Dstatic-libclc=all \
		-Dzstd=disabled \
		-Dllvm-orcjit=false
fi
ninja -C "$spv_bdir" src/kosmickrisp/libkk/libkk.spv src/poly/cl/libpoly.spv src/compiler/clc/mesa_clc
cp "$spv_bdir/src/kosmickrisp/libkk/libkk.spv" "$spv_cache/libkk.spv"
cp "$spv_bdir/src/poly/cl/libpoly.spv" "$spv_cache/libpoly.spv"
cp "$spv_bdir/src/compiler/clc/mesa_clc" "$native_bin/mesa_clc"

spv_rel=$("$venv/python3" -c 'import os, sys; print(os.path.relpath(os.path.realpath(sys.argv[1]), os.path.realpath(sys.argv[2])))' "$spv_cache" "$mesa")
tools_bdir="$root/build/mesa-native-tools"
if [ ! -f "$tools_bdir/build.ninja" ]; then
	"$venv/meson" setup "$tools_bdir" "$mesa" \
		--buildtype=release \
		-Dplatforms= \
		-Dgallium-drivers= \
		-Dvulkan-drivers=kosmickrisp \
		-Dkosmickrisp-bridge=stubs \
		-Dkosmickrisp-spirv="$spv_rel" \
		-Dtools=air \
		-Dllvm=disabled \
		-Dglx=disabled \
		-Degl=disabled \
		-Dopengl=false \
		-Dzstd=disabled
fi
ninja -C "$tools_bdir" src/kosmickrisp/clc/kk_clc src/compiler/spirv/vtn_bindgen2
# Stubs normally generate MSL. Exercise the same AIR path as the Windows ICD
# before copying the tools, so an incomplete libkk is caught on the Mac.
"$tools_bdir/src/kosmickrisp/clc/kk_clc" --air "$spv_cache/libkk.spv" \
	"$tools_bdir/libkk_shaders.h" "$tools_bdir/libkk_shaders.c"
for kernel in write_header instances unpack_triangles unpack_aabbs finish_query geometry; do
	grep -q "^#define libkk_as_${kernel}(" "$tools_bdir/libkk_shaders.h" || {
		echo "error: libkk.spv lacks libkk_as_$kernel from kk_acceleration.cl" >&2
		exit 1
	}
done
cp "$tools_bdir/src/kosmickrisp/clc/kk_clc" "$native_bin/kk_clc"
cp "$tools_bdir/src/compiler/spirv/vtn_bindgen2" "$native_bin/vtn_bindgen2"
echo "mesa-tools-build.sh: wrote $spv_cache and $native_bin"
