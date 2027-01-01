#!/bin/sh
# SPDX-License-Identifier: MIT
# Build Windows ARM64X + WoW64 KosmicKrisp Vulkan ICD(s) and Vulkan tests.
#
# Usage:
#   sh build.sh ROOT
#
# Environment:
#   RUXN_VK_SPLIT=0|1|both|auto (default: auto)
#     0 / full  : Full KosmicKrisp ICD -> ruxnvk.dll + ruxnvk_icd.json
#                 (and WoW64 ruxnvk32.dll + ruxnvk32_icd.json)
#     1 / split : Host Split-ICD       -> ruxnvk_split.dll + ruxnvk_split_icd.json
#                 (and WoW64 ruxnvk32_split.dll + ruxnvk32_split_icd.json)
#     both / ab : Build both Full and Split-ICD side by side into ROOT/build/vk-win/stick/
#                 with distinct build dirs (full/ vs split/) and output names (no clobber).
#     auto      : Selects split if $mesa/src/kosmickrisp/split/ks_transport_win.c exists,
#                 otherwise full.
#   RUXN_ARM64X=1|0 (default: 1)  Build hybrid ARM64X DLL (0 = ARM64 only)
#   RUXN_WOW64=1|0  (default: 1)  Build x86 WoW64 DLL + probes
#   RUXN_DEV_PDB=1|0 (default: 0) Keep optimization, compile ARM64/ARM64EC/x64
#                                 with -g -gcodeview, and write PDBs beside the
#                                 built DLLs/EXEs (never copied to stick/).
#
# Guest A/B selection:
#   set VK_DRIVER_FILES=.\ruxnvk_icd.json         (Full ICD)
#   set VK_DRIVER_FILES=.\ruxnvk_split_icd.json   (Split-ICD)
set -eu

[ $# -ge 1 ] || { echo "usage: sh $0 ROOT" >&2; exit 2; }
src=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH='' cd -- "$1" && pwd)
arm64x=${RUXN_ARM64X:-1}
wow64=${RUXN_WOW64:-1}
vk_split_raw=${RUXN_VK_SPLIT:-auto}
dev_pdb=0
if [ "${RUXN_DEV_PDB:-0}" = 1 ]; then dev_pdb=1; fi
pdb_cflags=
pdb_link_exe=
if [ "$dev_pdb" = 1 ]; then
	pdb_cflags="-g -gcodeview"
	pdb_link_exe="-Wl,--pdb= -Wl,--Xlink=/pdbaltpath:%_PDB%"
fi

llvm="$root/.tools/llvm-mingw/bin"
venv=${VENV:-$root/.venv/bin}
if [ ! -x "$venv/meson" ] && [ -x "$root/.venv-py313/bin/meson" ]; then
	venv="$root/.venv-py313/bin"
fi
brew_prefix=${HOMEBREW_PREFIX:-$(brew --prefix 2>/dev/null || echo /opt/homebrew)}
mesa="$root/.tools/src/mesa"
spv_cache="$root/.tools/kk-spirv"
native_bin="$root/.tools/native-mesa-bin"

export PATH="$brew_prefix/opt/bison/bin:$venv:$native_bin:$brew_prefix/bin:/usr/bin:/bin"

if [ ! -d "$mesa/src/kosmickrisp/vulkan" ]; then
	echo "error: missing Mesa tree at $mesa" >&2
	exit 1
fi

build_full=0
build_split=0
case "$vk_split_raw" in
	0|false|off|full)
		build_full=1
		;;
	1|true|on|split)
		build_split=1
		;;
	both|ab)
		build_full=1
		build_split=1
		;;
	auto)
		if [ -f "$mesa/src/kosmickrisp/split/ks_transport_win.c" ]; then
			build_split=1
		else
			build_full=1
		fi
		;;
	*)
		echo "error: invalid RUXN_VK_SPLIT='$vk_split_raw' (expected 0, 1, both, or auto)" >&2
		exit 2
		;;
esac

if [ "$build_full" = 1 ]; then
	if [ ! -f "$spv_cache/libkk.spv" ] || [ ! -f "$spv_cache/libpoly.spv" ] ||
	   [ ! -x "$native_bin/kk_clc" ] || [ ! -x "$native_bin/vtn_bindgen2" ]; then
		echo "error: run vk-win/mesa-tools-build.sh $root first" >&2
		exit 1
	fi
fi

if [ "$build_split" = 1 ]; then
	if [ ! -f "$mesa/src/kosmickrisp/split/meson.build" ] ||
	   ! grep -q "'kosm_split'" "$mesa/meson.options"; then
		echo "error: Mesa tree at $mesa does not provide vulkan-drivers=kosm_split" >&2
		exit 1
	fi
	if [ ! -f "$mesa/src/kosmickrisp/split/ks_transport_win.c" ] &&
	   ! grep -q "windows" "$mesa/src/kosmickrisp/split/meson.build"; then
		echo "error: Mesa tree at $mesa lacks Windows Split-ICD transport support (ks_transport_win.c)" >&2
		exit 1
	fi
fi

out="$root/build/vk-win"
sync_pdb_dir() {
	prev_pdb=0
	[ -f "$1/.ruxn_dev_pdb" ] && prev_pdb=1
	if [ "$prev_pdb" != "$dev_pdb" ]; then
		rm -rf "$1"
	fi
}
sync_pdb_dir "$out/obj"
mkdir -p "$out/gen" "$out/obj" "$out/stick"
if [ "$dev_pdb" = 1 ]; then touch "$out/obj/.ruxn_dev_pdb"; fi

cat > "$out/gen/cross-aarch64.txt" <<EOF
[binaries]
c = '$llvm/aarch64-w64-mingw32-clang'
cpp = '$llvm/aarch64-w64-mingw32-clang++'
ar = '$llvm/aarch64-w64-mingw32-ar'
strip = '$llvm/aarch64-w64-mingw32-strip'
windres = '$llvm/aarch64-w64-mingw32-windres'
pkg-config = '/usr/bin/false'

[host_machine]
system = 'windows'
cpu_family = 'aarch64'
cpu = 'aarch64'
endian = 'little'

[properties]
needs_exe_wrapper = true
EOF

cat > "$out/gen/cross-arm64ec.txt" <<EOF
[binaries]
c = '$llvm/arm64ec-w64-mingw32-clang'
cpp = '$llvm/arm64ec-w64-mingw32-clang++'
ar = '$llvm/arm64ec-w64-mingw32-ar'
strip = '$llvm/arm64ec-w64-mingw32-strip'
windres = '$llvm/arm64ec-w64-mingw32-windres'
pkg-config = '/usr/bin/false'

[host_machine]
system = 'windows'
cpu_family = 'aarch64'
cpu = 'arm64ec'
endian = 'little'

[properties]
needs_exe_wrapper = true
EOF

cat > "$out/gen/cross-i686.txt" <<EOF
[binaries]
c = '$llvm/i686-w64-mingw32-clang'
cpp = '$llvm/i686-w64-mingw32-clang++'
ar = '$llvm/i686-w64-mingw32-ar'
strip = '$llvm/i686-w64-mingw32-strip'
windres = '$llvm/i686-w64-mingw32-windres'
pkg-config = '/usr/bin/false'

[host_machine]
system = 'windows'
cpu_family = 'x86'
cpu = 'i686'
endian = 'little'

[properties]
needs_exe_wrapper = true
EOF

cat > "$out/gen/native-mac.txt" <<EOF
[binaries]
c = 'cc'
cpp = 'c++'
ar = 'ar'
pkg-config = '$brew_prefix/bin/pkgconf'
bison = '$brew_prefix/opt/bison/bin/bison'
mesa_clc = '$native_bin/mesa_clc'
vtn_bindgen2 = '$native_bin/vtn_bindgen2'
kk_clc = '$native_bin/kk_clc'
EOF

spv_rel=
if [ "$build_full" = 1 ]; then
	spv_rel=$("$venv/python3" -c 'import os, sys; print(os.path.relpath(os.path.realpath(sys.argv[1]), os.path.realpath(sys.argv[2])))' "$spv_cache" "$mesa")
fi

setup_arch() {
	mode=$1
	arch=$2
	cross=$3
	bdir="$out/$mode/$arch"
	if [ "$arch" = arm64 ] || [ "$arch" = arm64ec ]; then
		sync_pdb_dir "$bdir"
	fi
	extra_c="-DVK_USE_PLATFORM_WIN32_KHR"
	if [ "$arch" = arm64ec ]; then
		extra_c="$extra_c -fms-extensions"
	fi
	if [ "$dev_pdb" = 1 ] && { [ "$arch" = arm64 ] || [ "$arch" = arm64ec ]; }; then
		extra_c="$extra_c -g -gcodeview"
	fi
	set --
	if [ "$arch" = x86 ]; then
		set -- -Dc_link_args="-static -s -Wl,--kill-at" -Dcpp_link_args="-static -s -Wl,--kill-at"
	elif [ "$arch" = arm64 ] && [ "$dev_pdb" = 1 ]; then
		set -- -Dc_link_args="-Wl,--pdb= -Wl,--Xlink=/pdbaltpath:%_PDB%" \
			-Dcpp_link_args="-Wl,--pdb= -Wl,--Xlink=/pdbaltpath:%_PDB%"
	fi
	if [ "$mode" = split ]; then
		vk_driver="kosm_split"
		target_dll="src/kosmickrisp/split/vulkan_kosm_split.dll"
		mode_opts=""
	else
		vk_driver="kosmickrisp"
		target_dll="src/kosmickrisp/vulkan/vulkan_kosmickrisp.dll"
		mode_opts="-Dkosmickrisp-bridge=kosm -Dkosmickrisp-spirv=$spv_rel -Dprecomp-compiler=system -Dmesa-clc=system"
	fi
	if [ ! -f "$bdir/build.ninja" ]; then
		# shellcheck disable=SC2086
		"$venv/meson" setup "$bdir" "$mesa" \
			--cross-file "$cross" \
			--native-file "$out/gen/native-mac.txt" \
			--buildtype=release \
			-Dwrap_mode=nodownload \
			-Dplatforms=windows \
			-Dvulkan-drivers="$vk_driver" \
			-Dgallium-drivers= \
			$mode_opts \
			-Dllvm=disabled \
			-Dshader-cache=disabled \
			-Dzlib=disabled \
			-Dzstd=disabled \
			-Dexpat=disabled \
			-Degl=disabled \
			-Dopengl=false \
			-Dglx=disabled \
			-Dshared-glapi=disabled \
			-Dc_args="$extra_c" \
			-Dcpp_args="$extra_c" \
			"$@"
		if [ "$dev_pdb" = 1 ] && { [ "$arch" = arm64 ] || [ "$arch" = arm64ec ]; }; then
			touch "$bdir/.ruxn_dev_pdb"
		fi
	fi
	ninja -C "$bdir" "$target_dll"
	if [ "$mode" = full ]; then
		# Generated weak entry points alone also link. Require the implementations
		# in each input to the hybrid DLL and in the WoW64 driver.
		"$llvm/llvm-nm" --defined-only "$bdir/src/kosmickrisp/vulkan/libkk.a" > "$out/gen/$mode-$arch-symbols.txt"
		for symbol in CmdDrawMeshTasksEXT CreateAccelerationStructureKHR CmdBuildAccelerationStructuresKHR has_ray_query has_rt_v2; do
			grep -Eq " T [#_]?kk_${symbol}(@[0-9]+)?$" "$out/gen/$mode-$arch-symbols.txt" || {
				echo "error: $mode/$arch missing kk_$symbol" >&2
				exit 1
			}
		done
	fi
}

link_arm64x() {
	mode=$1
	target_dll=$2
	out_name=$3
	imp_name=$4
	pdb_name=${out_name%.dll}.pdb
	sync_pdb_dir "$out/$mode/arm64x"
	mkdir -p "$out/$mode/arm64x"
	if [ "$dev_pdb" = 1 ]; then touch "$out/$mode/arm64x/.ruxn_dev_pdb"; fi
	"$venv/python3" - "$llvm/aarch64-w64-mingw32-clang++" "$out/$mode" "$target_dll" "$out_name" "$imp_name" "$pdb_name" "$dev_pdb" <<'PY_LINK'
import os, shlex, subprocess, sys

cxx, mode_dir, target_suffix, out_name, imp_name, pdb_name, dev_pdb = sys.argv[1:8]

def collect(bdir, target_suffix):
    ninja = os.path.join(bdir, "build.ninja")
    link_args = []
    direct_objs = []
    found = False
    with open(ninja, "r", encoding="utf-8") as f:
        lines = f.read().splitlines()
    for i, line in enumerate(lines):
        if line.startswith("build ") and target_suffix in line and (": cpp_LINKER" in line or ": c_LINKER" in line):
            rhs = line.split(":", 1)[1].strip()
            parts = rhs.split("|", 1)[0]
            for tok in shlex.split(parts)[1:]:
                if tok.endswith((".o", ".obj")):
                    direct_objs.append(os.path.join(bdir, tok))
            for j in range(i + 1, min(i + 15, len(lines))):
                if lines[j].startswith(" LINK_ARGS = "):
                    link_args = shlex.split(lines[j][len(" LINK_ARGS = "):])
                    found = True
                    break
                if lines[j].startswith("build "):
                    break
            if found:
                break
    if not found:
        raise RuntimeError(f"Missing LINK_ARGS for {target_suffix} in {ninja}")

    whole_archives = []
    archives = []
    sys_libs = []
    def_file = None
    in_whole = False
    for tok in link_args:
        if tok == "-Wl,--whole-archive":
            in_whole = True
        elif tok == "-Wl,--no-whole-archive":
            in_whole = False
        elif not tok.startswith("-") and tok.endswith(".def"):
            def_file = os.path.join(bdir, tok)
        elif not tok.startswith("-") and tok.endswith(".a"):
            p = os.path.join(bdir, tok)
            if in_whole:
                whole_archives.append(p)
            else:
                archives.append(p)
        elif tok.startswith("-l") and tok != "-lm":
            if tok not in sys_libs:
                sys_libs.append(tok)
    return direct_objs, whole_archives, archives, sys_libs, def_file

a64_o, a64_w, a64_a, sys_libs, def_file = collect(os.path.join(mode_dir, "arm64"), target_suffix)
ec_o, ec_w, ec_a, _, _ = collect(os.path.join(mode_dir, "arm64ec"), target_suffix)

vk_out = os.path.join(mode_dir, "arm64x", out_name)
vk_imp = os.path.join(mode_dir, "arm64x", imp_name)
vk_pdb = os.path.join(mode_dir, "arm64x", pdb_name)
link_dbg = [f"-Wl,--pdb={vk_pdb}", "-Wl,--Xlink=/pdbaltpath:%_PDB%"] if dev_pdb == "1" else ["-s"]
cmd = [
    cxx, "-shared", "-static", *link_dbg, "-Wl,-m,arm64xpe", "-Wl,--file-alignment=4096",
    "-Wl,--nxcompat", "-Wl,--dynamicbase",
    "-o", vk_out,
    f"-Wl,--out-implib,{vk_imp}",
]
if def_file:
    cmd.append(def_file)
cmd.extend([
    *a64_o, *ec_o,
    "-Wl,--start-group",
    "-Wl,--whole-archive", *a64_w, *ec_w, "-Wl,--no-whole-archive",
    *a64_a, *ec_a,
    *sys_libs,
    "-Wl,--end-group",
])
print(f"Linking ARM64X {out_name}...")
subprocess.check_call(cmd)
PY_LINK
}

build_icd_mode() {
	mode=$1
	if [ "$mode" = split ]; then
		target_rel="src/kosmickrisp/split/vulkan_kosm_split.dll"
		dll64="ruxnvk_split.dll"
		imp64="libruxnvk_split.dll.a"
		json64="ruxnvk_split_icd.json"
		dll32="ruxnvk32_split.dll"
		json32="ruxnvk32_split_icd.json"
	else
		target_rel="src/kosmickrisp/vulkan/vulkan_kosmickrisp.dll"
		dll64="ruxnvk.dll"
		imp64="libruxnvk.dll.a"
		json64="ruxnvk_icd.json"
		dll32="ruxnvk32.dll"
		json32="ruxnvk32_icd.json"
	fi

	setup_arch "$mode" arm64 "$out/gen/cross-aarch64.txt"
	if [ "$arm64x" = 1 ]; then
		setup_arch "$mode" arm64ec "$out/gen/cross-arm64ec.txt"
		link_arm64x "$mode" "$target_rel" "$dll64" "$imp64"
		vk_dll="$out/$mode/arm64x/$dll64"
		"$llvm/llvm-readobj" --file-headers --coff-exports "$vk_dll" > "$out/gen/$dll64-inspect.txt"
		grep -q "IMAGE_FILE_MACHINE_ARM64X" "$out/gen/$dll64-inspect.txt" || {
			echo "error: $dll64 is not ARM64X" >&2
			exit 1
		}
		grep -q "vk_icdGetInstanceProcAddr" "$out/gen/$dll64-inspect.txt" || {
			echo "error: $dll64 missing vk_icdGetInstanceProcAddr export" >&2
			exit 1
		}
	else
		vk_dll="$out/$mode/arm64/$target_rel"
	fi

	cp "$vk_dll" "$out/stick/$dll64"
	cp "$src/$json64" "$out/stick/$json64"

	if [ "$wow64" = 1 ]; then
		setup_arch "$mode" x86 "$out/gen/cross-i686.txt"
		vk32_dll="$out/$mode/x86/$target_rel"
		"$llvm/llvm-readobj" --file-headers --coff-exports --coff-imports "$vk32_dll" | tr -d '\r' > "$out/gen/$dll32-inspect.txt"
		grep -q "IMAGE_FILE_MACHINE_I386" "$out/gen/$dll32-inspect.txt" || {
			echo "error: $dll32 is not i386" >&2
			exit 1
		}
		grep -q "Name: vk_icdGetInstanceProcAddr$" "$out/gen/$dll32-inspect.txt" || {
			echo "error: $dll32 missing undecorated vk_icdGetInstanceProcAddr export" >&2
			exit 1
		}
		if grep -qiE 'Name: (libc\+\+|libunwind|libwinpthread)' "$out/gen/$dll32-inspect.txt"; then
			echo "error: $dll32 imports non-system runtime DLL" >&2
			exit 1
		fi
		cp "$vk32_dll" "$out/stick/$dll32"
		cp "$src/$json32" "$out/stick/$json32"
	fi
}

if [ "$build_full" = 1 ]; then
	build_icd_mode full
fi
if [ "$build_split" = 1 ]; then
	build_icd_mode split
fi

for name in vert frag; do
	spirv-as --target-env vulkan1.0 "$src/tri.$name.spvasm" -o "$out/gen/tri.$name.spv"
	spirv-val --target-env vulkan1.0 "$out/gen/tri.$name.spv"
	"$venv/python3" - "$out/gen/tri.$name.spv" "$out/gen/tri_${name}_spv.inc" <<'PY_SPV'
import struct, sys
data = open(sys.argv[1], "rb").read()
assert len(data) % 4 == 0
words = struct.unpack(f"<{len(data)//4}I", data)
with open(sys.argv[2], "w", encoding="utf-8") as f:
    for i in range(0, len(words), 8):
        f.write("    " + ", ".join(f"0x{w:08x}u" for w in words[i:i+8]) + ",\n")
PY_SPV
done

cflags="-O2 -Wall -Wextra -Werror -mconsole -I$mesa/include -I$out/gen -I$src/../ruxnwddm -I$src/../dxmt-win"
# shellcheck disable=SC2086
"$llvm/aarch64-w64-mingw32-clang" $cflags $pdb_cflags $pdb_link_exe "$src/vkprobe.c" "$src/vk_split_win.c" -o "$out/obj/vkprobe-arm64.exe" -lgdi32 -luser32
# shellcheck disable=SC2086
"$llvm/x86_64-w64-mingw32-clang" $cflags $pdb_cflags $pdb_link_exe "$src/vkprobe.c" "$src/vk_split_win.c" -o "$out/obj/vkprobe-x64.exe" -lgdi32 -luser32
# shellcheck disable=SC2086
"$llvm/aarch64-w64-mingw32-clang" $cflags $pdb_cflags $pdb_link_exe "$src/vktri.c" -o "$out/obj/vktri-arm64.exe" -lgdi32 -luser32
# shellcheck disable=SC2086
"$llvm/x86_64-w64-mingw32-clang" $cflags $pdb_cflags $pdb_link_exe "$src/vktri.c" -o "$out/obj/vktri-x64.exe" -lgdi32 -luser32
if [ "$wow64" = 1 ]; then
	# shellcheck disable=SC2086
	"$llvm/i686-w64-mingw32-clang" $cflags "$src/vkprobe.c" "$src/vk_split_win.c" -o "$out/obj/vkprobe-x86.exe" -lgdi32 -luser32
	# shellcheck disable=SC2086
	"$llvm/i686-w64-mingw32-clang" $cflags "$src/vktri.c" -o "$out/obj/vktri-x86.exe" -lgdi32 -luser32
fi

cp "$out/obj/vkprobe-arm64.exe" "$out/obj/vkprobe-x64.exe" "$out/obj/vktri-arm64.exe" "$out/obj/vktri-x64.exe" "$out/stick/"
if [ "$wow64" = 1 ]; then
	cp "$src/check-parity.cmd" "$out/stick/"
	cp "$out/obj/vkprobe-x86.exe" "$out/obj/vktri-x86.exe" "$out/stick/"
fi
echo "built (full=$build_full split=$build_split); for the stick: $out/stick/"
ls -lh "$out/stick/"
