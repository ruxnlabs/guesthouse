#!/bin/sh
# SPDX-License-Identifier: MIT
# lock-wait.sh DXMT OUT [SANITIZERS]   winemetal's own sources against a
# stand-in for Windows and the Mac (tests/stand-in): who has to wait during a
# long pipeline build, and does anything break. DXMT: its patched source, for
# winemetal.h.
set -eu
dxmt=$1 out=$2 san=${3:-address,undefined}
here=$(cd "$(dirname "$0")" && pwd)
src=$here/..
mkdir -p "$out"
for f in wm_objects wm_resources wm_views wm_pipelines wm_commands wm_heap wm_kosm wm_kosm_ids wm_kosm_res \
		wm_kosm_state wm_kosm_cb wm_kosm_enc wm_kosm_enc_bc wm_kosm_as wm_kosm_rt wm_kosm_rt_encode \
		tests/stand-in/mac tests/lock_wait_test; do
	echo "$src/$f.c"
done | xargs -P 6 -I{} sh -c 'cc -std=gnu11 -O1 -g -Wall -Wno-unused -Wno-unknown-pragmas -fsanitize='"$san"' -D_WIN64 \
	-I"'"$here"'/stand-in" -I"'"$src"'" -I"'"$src"'/../ruxnwddm" -I"'"$dxmt"'/src/winemetal" -I"'"$dxmt"'/src/airconv" \
	-c "$1" -o "'"$out"'/$(basename "$1" .c).o"' _ {}
cc -fsanitize="$san" "$out"/*.o -o "$out/lock-wait"
shift $(($# < 3 ? $# : 3))
"$out/lock-wait" "$@"
