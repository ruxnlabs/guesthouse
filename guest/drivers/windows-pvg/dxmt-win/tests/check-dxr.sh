#!/bin/sh
# SPDX-License-Identifier: MIT
# Run after airconv-build.sh ROOT airconv_mac. The optional indirect test
# also needs the helper library produced by dxmt-win/build.sh ROOT.
set -eu
test "$#" -eq 2 || { echo "usage: $0 ROOT OUT" >&2; exit 2; }
tests=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$1" && pwd)
mkdir -p "$2"
out=$(cd "$2" && pwd)
cc=${HOST_CC:-/usr/bin/clang}
cxx=${HOST_CXX:-/usr/bin/clang++}

for name in plan wire rdat association; do
    "$cc" -std=c11 -Wall -Wextra -Werror -fsanitize=address,undefined \
        -I"$tests/.." -I"$tests/../../ruxnwddm" "$tests/dxr_${name}_test.c" -o "$out/$name"
    "$out/$name"
done
for name in prepare kernels; do
    "$cxx" -std=c++17 -Wall -Wextra -Werror -fsanitize=address,undefined \
        "$tests/dxr_${name}_test.cpp" -o "$out/$name"
    "$out/$name"
done
"$cc" -std=c11 -Wall -Wextra -Werror -fsanitize=address,undefined \
    "$tests/../../ruxnwddm/tests/fl12_2_caps_test.c" -o "$out/caps"
"$out/caps"
dxmt=$root/build/dxmt-win/src
[ -d "$dxmt" ] || dxmt=
python3 "$tests/ray-launch.py" "$root/.tools" "$out/launch" ${dxmt:+"$dxmt"}
sh "$tests/rayquery/check.sh" "$root" "$out/query"

if [ "${RUN_GPU:-0}" = 1 ]; then
    "$cc" -fobjc-arc -Wall -Wextra -Werror -framework Foundation -framework Metal \
        "$tests/dxr_indirect_gpu.m" -o "$out/indirect"
    "$out/indirect" "$root/build/dxmt-win/gen/dxmt_indirect_expand.metallib"
fi
