#!/bin/sh
# SPDX-License-Identifier: MIT
# Usage: sh check.sh ROOT OUT after airconv-build.sh ROOT airconv_mac
set -eu
here=$(cd "$(dirname "$0")" && pwd)
tools=$1/.tools
out=$2
mkdir -p "$out"
python3 "$here/fixture.py" "$out" "$tools/llvm15-mac/bin/llvm-as"
# Windows DDI shader blobs have DXIL metadata and may lack RDAT.
"$tools/airconv-mac/bin/airconvtest" --dxr-exports "$out/pipeline.dxil" > "$out/exports"
printf '%s\n' Callable Closest Generate Ignore Miss > "$out/expected"
LC_ALL=C sort "$out/exports" | cmp "$out/expected" -
if "$tools/airconv-mac/bin/airconvtest" --dxr-exports "$out/query.dxil"; then
    echo "compute shader accepted as a ray library" >&2
    exit 1
fi
for kind in root table; do
    "$tools/airconv-mac/bin/airconvtest" "$out/query.dxil" "$out/$kind.metallib" cs_main "$out/$kind.rts"
    "$tools/airconv-mac/bin/airconvtest" "$out/pixel.dxil" "$out/ps-$kind.metallib" ps_main "$out/$kind.rts"
done
for kind in pipeline descriptors ranges edge layer deep aliases loops sm66 calls libraries; do
    "$tools/airconv-mac/bin/airconvtest" "$out/$kind.rt" "$out/$kind.metallib" cs_main "$out/root.rts"
done
"$tools/airconv-mac/bin/airconvtest" "$out/sm66-heap.rt" "$out/sm66-heap.metallib" cs_main "$out/heap.rts"
"$tools/airconv-mac/bin/airconvtest" "$out/typed.rt" "$out/typed.metallib" cs_main "$out/empty.rts"
"$tools/airconv-mac/bin/airconvtest" "$out/static.rt" "$out/static.metallib" cs_main "$out/empty.rts"
if "$tools/airconv-mac/bin/airconvtest" "$out/invalid.rt" "$out/invalid.metallib" cs_main "$out/root.rts" 2>"$out/invalid.log"; then
    echo "truncated library was accepted" >&2
    exit 1
fi
grep -q 'truncated library' "$out/invalid.log"
python3 "$here/switch.py" "$tools" "$out"
python3 "$here/globals.py" "$tools" "$out"
python3 "$here/raygen.py" "$tools" "$out"
python3 "$here/coordinates.py" "$tools" "$out"
python3 "$here/distance.py" "$tools" "$out"
# The default only checks conversion. Opt in to the bounded GPU test on an RT-capable Mac.
if [ "${RUN_GPU:-0}" = 1 ]; then
    /usr/bin/clang -fobjc-arc -Wall -Wextra -Werror -framework Foundation -framework Metal "$here/run.m" -o "$out/run"
    "$out/run" "$out/root.metallib" "$out/table.metallib" "$out/ps-root.metallib" "$out/ps-table.metallib" "$out/pipeline.metallib" \
        "$out/descriptors.metallib" "$out/ranges.metallib" "$out/edge.metallib" "$out/typed.metallib" "$out/layer.metallib" "$out/layer.metallib" "$out/layer.metallib" "$out/deep.metallib" \
        "$out/aliases.metallib" "$out/aliases.metallib" "$out/loops.metallib" "$out/calls.metallib" \
        "$out/pipeline.metallib" "$out/table.metallib"
fi
