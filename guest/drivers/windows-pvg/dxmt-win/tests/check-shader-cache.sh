#!/bin/sh
# SPDX-License-Identifier: MIT
# check-shader-cache.sh ROOT OUT: wm_shader.c's caches (shader_cache_test.c) on a Mac, with a stand-in for
# Windows and for airconv, under the address, undefined-behaviour and thread sanitizers.
# Run after airconv-build.sh ROOT airconv_mac, for its header.
set -eu
test "$#" -eq 2 || { echo "usage: $0 ROOT OUT" >&2; exit 2; }
here=$(cd "$(dirname "$0")" && pwd)
include=$(cd "$1" && pwd)/.tools/airconv-mac/include
mkdir -p "$2"
out=$(cd "$2" && pwd)
# The test has what it needs of these itself.
: > "$out/windows.h"
: > "$out/air_compiler.h"
echo '#define LENS_FAULT(kind, text) ((void)0)' > "$out/umd_lens.h"
echo 'static const unsigned char triangle_vs_dxbc[1], triangle_ps_dxbc[1];' > "$out/triangle_dxbc.h"
for sanitizer in address,undefined thread; do
	"${HOST_CC:-/usr/bin/clang}" -std=gnu11 -O1 -g -fsanitize="$sanitizer" -I"$out" -I"$include" \
		"$here/shader_cache_test.c" -o "$out/shader_cache_test"
	files=$(mktemp -d "$out/files.XXXXXX")
	(cd "$files" && "$out/shader_cache_test" "$files")
done
