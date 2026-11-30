#!/bin/sh
# SPDX-License-Identifier: MIT
# Build Windows ARM64X Mesa Zink+WGL OpenGL ICD (ruxngl.dll) and glprobe tests.
set -eu

[ $# -ge 1 ] || { echo "usage: sh $0 ROOT" >&2; exit 2; }
src=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH='' cd -- "$1" && pwd)
arm64x=${RUXN_ARM64X:-1}
wow64=${RUXN_WOW64:-1}

llvm="$root/.tools/llvm-mingw/bin"
venv=${VENV:-$root/.venv/bin}
if [ ! -x "$venv/meson" ] && [ -x "$root/.venv-py313/bin/meson" ]; then
	venv="$root/.venv-py313/bin"
fi
brew_prefix=${HOMEBREW_PREFIX:-$(brew --prefix 2>/dev/null || echo /opt/homebrew)}
mesa="$root/.tools/src/mesa"

export PATH="$brew_prefix/opt/bison/bin:$venv:$brew_prefix/bin:/usr/bin:/bin"

if [ ! -d "$mesa/src/gallium/targets/wgl" ]; then
	echo "error: missing Mesa tree at $mesa" >&2
	exit 1
fi

out="$root/build/gl-win"
mkdir -p "$out/gen" "$out/obj" "$out/stick"
if [ "$arm64x" = 1 ]; then
	mkdir -p "$out/arm64x"
fi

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
EOF

setup_arch() {
	arch=$1
	cross=$2
	bdir="$out/$arch"
	extra_c="-DVK_USE_PLATFORM_WIN32_KHR"
	if [ "$arch" = arm64ec ]; then
		extra_c="$extra_c -fms-extensions"
	fi
	wgl_name=ruxngl
	set --
	if [ "$arch" = x86 ]; then
		wgl_name=ruxngl32
		set -- -Dc_link_args="-static -s -Wl,--kill-at" -Dcpp_link_args="-static -s -Wl,--kill-at"
	fi
	if [ ! -f "$bdir/build.ninja" ]; then
		"$venv/meson" setup "$bdir" "$mesa" \
			--cross-file "$cross" \
			--native-file "$out/gen/native-mac.txt" \
			--buildtype=release \
			-Dwrap_mode=nodownload \
			-Dplatforms=windows \
			-Dgallium-drivers=zink \
			-Dvulkan-drivers= \
			-Dgallium-wgl-dll-name="$wgl_name" \
			-Dopengl=true \
			-Dgles1=disabled \
			-Dgles2=disabled \
			-Degl=disabled \
			-Dglx=disabled \
			-Dllvm=disabled \
			-Dshared-llvm=disabled \
			-Dshader-cache=disabled \
			-Dxmlconfig=disabled \
			-Dzlib=disabled \
			-Dzstd=disabled \
			-Dexpat=disabled \
			-Dshared-glapi=disabled \
			-Dc_args="$extra_c" \
			-Dcpp_args="$extra_c" \
			"$@"
	fi
	ninja -C "$bdir" "src/gallium/targets/wgl/$wgl_name.dll"
}

setup_arch arm64 "$out/gen/cross-aarch64.txt"

if [ "$arm64x" = 1 ]; then
	setup_arch arm64ec "$out/gen/cross-arm64ec.txt"
	"$venv/python3" - "$llvm/aarch64-w64-mingw32-clang++" "$out" <<'PY_LINK'
import os, shlex, subprocess, sys

cxx, out = sys.argv[1], sys.argv[2]

def collect(bdir, target_suffix):
    ninja = os.path.join(bdir, "build.ninja")
    link_line = None
    link_args = []
    with open(ninja, "r", encoding="utf-8") as f:
        lines = f.read().splitlines()
    for i, line in enumerate(lines):
        if line.startswith("build ") and target_suffix in line and ("_LINKER" in line):
            link_line = line
            for j in range(i + 1, min(i + 15, len(lines))):
                if lines[j].startswith(" LINK_ARGS = "):
                    link_args = shlex.split(lines[j][len(" LINK_ARGS = "):])
                    break
                if lines[j].startswith("build "):
                    break
            break
    if not link_line or not link_args:
        raise RuntimeError(f"Missing LINK_ARGS for {target_suffix} in {ninja}")

    after_rule = link_line.split(": ", 1)[1].split(" ", 1)[1]
    direct_part = after_rule.split(" |", 1)[0]
    objs = []
    for tok in shlex.split(direct_part):
        if tok.endswith(".obj") or tok.endswith(".o"):
            objs.append(os.path.join(bdir, tok))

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
        elif not tok.startswith("-") and (tok.endswith(".obj") or tok.endswith(".o")):
            p = os.path.join(bdir, tok)
            if p not in objs:
                objs.append(p)
        elif not tok.startswith("-") and tok.endswith(".a"):
            p = os.path.join(bdir, tok)
            if in_whole:
                whole_archives.append(p)
            else:
                archives.append(p)
        elif tok.startswith("-l") and tok != "-lm":
            if tok not in sys_libs:
                sys_libs.append(tok)
    return objs, whole_archives, archives, sys_libs, def_file

a64_o, a64_w, a64_a, sys_libs, def_file = collect(os.path.join(out, "arm64"), "ruxngl.dll")
ec_o, ec_w, ec_a, _, _ = collect(os.path.join(out, "arm64ec"), "ruxngl.dll")

gl_out = os.path.join(out, "arm64x", "ruxngl.dll")
gl_imp = os.path.join(out, "arm64x", "libruxngl.dll.a")
cmd = [
    cxx, "-shared", "-static", "-s", "-Wl,-m,arm64xpe", "-Wl,--file-alignment=4096",
    "-Wl,--nxcompat", "-Wl,--dynamicbase",
    "-o", gl_out,
    f"-Wl,--out-implib,{gl_imp}",
    def_file,
    *a64_o, *ec_o,
    "-Wl,--start-group",
    "-Wl,--whole-archive", *a64_w, *ec_w, "-Wl,--no-whole-archive",
    *a64_a, *ec_a,
    *sys_libs,
    "-Wl,--end-group",
]
print("Linking ARM64X ruxngl.dll...")
subprocess.check_call(cmd)
PY_LINK
	gl_dll="$out/arm64x/ruxngl.dll"
	"$llvm/llvm-readobj" --file-headers --coff-exports --coff-imports "$gl_dll" > "$out/gen/ruxngl-inspect.txt"
	grep -q "IMAGE_FILE_MACHINE_ARM64X" "$out/gen/ruxngl-inspect.txt" || {
		echo "error: ruxngl.dll is not ARM64X" >&2
		exit 1
	}
	for sym in DrvCreateContext DrvCreateLayerContext DrvSetContext DrvSwapBuffers DrvValidateVersion DrvDescribePixelFormat DrvSetPixelFormat DrvGetProcAddress; do
		count=$(grep -c "Name: $sym$" "$out/gen/ruxngl-inspect.txt" || true)
		if [ "$count" -lt 2 ]; then
			echo "error: ruxngl.dll missing dual ARM64+ARM64EC export for $sym (count=$count)" >&2
			exit 1
		fi
	done
else
	gl_dll="$out/arm64/src/gallium/targets/wgl/ruxngl.dll"
fi

if [ "$wow64" = 1 ]; then
	setup_arch x86 "$out/gen/cross-i686.txt"
	gl32_dll="$out/x86/src/gallium/targets/wgl/ruxngl32.dll"
	"$llvm/llvm-readobj" --file-headers --coff-exports --coff-imports "$gl32_dll" | tr -d '\r' > "$out/gen/ruxngl32-inspect.txt"
	grep -q "IMAGE_FILE_MACHINE_I386" "$out/gen/ruxngl32-inspect.txt" || {
		echo "error: ruxngl32.dll is not i386" >&2
		exit 1
	}
	for sym in DrvCreateContext DrvCreateLayerContext DrvSetContext DrvSwapBuffers DrvValidateVersion DrvDescribePixelFormat DrvSetPixelFormat DrvGetProcAddress; do
		grep -q "Name: $sym$" "$out/gen/ruxngl32-inspect.txt" || {
			echo "error: ruxngl32.dll missing undecorated export for $sym" >&2
			exit 1
		}
	done
	if grep -qiE 'Name: (libc\+\+|libunwind|libwinpthread)' "$out/gen/ruxngl32-inspect.txt"; then
		echo "error: ruxngl32.dll imports non-system runtime DLL" >&2
		exit 1
	fi
fi

cflags="-O2 -Wall -Wextra -Werror -mconsole"
# shellcheck disable=SC2086
"$llvm/aarch64-w64-mingw32-clang" $cflags "$src/glprobe.c" -o "$out/obj/glprobe-arm64.exe" -lopengl32 -lgdi32 -luser32
# shellcheck disable=SC2086
"$llvm/x86_64-w64-mingw32-clang" $cflags "$src/glprobe.c" -o "$out/obj/glprobe-x64.exe" -lopengl32 -lgdi32 -luser32
if [ "$wow64" = 1 ]; then
	# shellcheck disable=SC2086
	"$llvm/i686-w64-mingw32-clang" $cflags "$src/glprobe.c" -o "$out/obj/glprobe-x86.exe" -lopengl32 -lgdi32 -luser32
fi

cp "$gl_dll" "$out/stick/ruxngl.dll"
cp "$out/obj/glprobe-arm64.exe" "$out/obj/glprobe-x64.exe" "$out/stick/"
if [ "$wow64" = 1 ]; then
	cp "$gl32_dll" "$out/stick/ruxngl32.dll"
	cp "$out/obj/glprobe-x86.exe" "$out/stick/"
fi
echo "built; for the stick: $out/stick/"
ls -lh "$out/stick/"
