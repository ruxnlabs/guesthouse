#!/bin/sh
# SPDX-License-Identifier: GPL-2.0
# Build the driver's fence and K_SHOW paths with userspace stand-ins for DRM.
set -eu
cd "$(dirname "$0")/.."
out=$(mktemp -d "${TMPDIR:-/tmp}/pvg-show.XXXXXX")
trap 'rm -rf "$out"' EXIT

sed -n '/^struct pvg_show_wait {/,/^};/p' pvg.h > "$out/types.h"
sed -n '/^struct pvg_kosm_fence {/,/^};/p' pvg_kosm.h >> "$out/types.h"
sed -n '/^enum kosm_fence_extract_result {/,/^void kosm_ctx_signal_locked(/{
	/^void kosm_ctx_signal_locked(/!p
}' pvg_kosm_wait.c > "$out/wait.h"
sed -n '/^int pvg_kosm_display_show(/,/^}/p' pvg_kosm_display.c > "$out/show.h"
sed -n '/if (surface && !pstate->wait\./,/pvg->frames.undrawn++;/p' pvg_kms.c > "$out/count.h"
"${CC:-cc}" -std=gnu11 -Wall -Wextra -Werror -I. -I"$out" "$@" tests/show_wait.c -o "$out/test"
"$out/test"
