#!/bin/sh
# SPDX-License-Identifier: MIT
# async-close.sh OUT [SANITIZERS]   closes of a Direct3D 11 device while its
# completer is held up, on the CPU: umd_async.c against stand-ins for Windows.
# With "thread" scene 10 is left out: it only plays the death of a thread.
set -eu
out=$1 san=${2:-address,undefined}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
sed '/^#include/d' "$here/../umd_async.c" > "$out/umd_async.inc"
"${CC:-cc}" -std=gnu11 -g -O1 -Wall -Wextra -Werror -Wno-format -pthread -fsanitize="$san" -I"$out" -I"$here" \
	"$here/async_close_test.c" -o "$out/async-close"
bad=0 scenes="1 2 3 4 5 6 7 8 9 10 11 12"
[ "$san" != thread ] || scenes="1 2 3 4 5 6 7 8 9 11 12"
# Each scene in a process of its own, side by side.
for scene in $scenes; do "$out/async-close" $scene > "$out/$scene.log" 2>&1 & eval "p$scene=$!"; done
for scene in $scenes; do
	eval "wait \$p$scene" || bad=1
	grep -E "^(ok|FAIL)|ERROR: |WARNING: Thread|^    #[0-3]" "$out/$scene.log" | head -12 || true
done
[ $bad = 0 ] && echo "async-close: PASS" || { echo "async-close: FAIL"; exit 1; }
