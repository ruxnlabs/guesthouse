#!/bin/sh
# SPDX-License-Identifier: MIT
# Exercise the real event writer on the host. Only the ETW calls are stand-ins.
set -eu
out=${1:?usage: check-lens.sh OUT}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
: > "$out/evntprov.h"
"${HOST_CC:-cc}" -std=gnu11 -Wall -Wextra -Werror -fsanitize=address,undefined \
	-I"$here/stand-in" -I"$out" "$here/lens_test.c" -o "$out/lens"
"$out/lens"

# Compile the production formatting and failure paths without the Windows DDI tables.
{
	sed -n '/^#define UMD_S(/p; /^#define umd_sformat(/p' "$here/../../ruxnwddm/umd.h"
	sed -n '/^static void put_text(/,/^\/\/ A line of the log/p; /^void umd_lens_error(/,/^}/p' "$here/../../ruxnwddm/umd_log.c"
	sed -n '/^static volatile LONG lens_devices;/,/^}/p' "$here/../../ruxnwddm/umd_device.c"
	sed -n '/^HRESULT umd12_ret(/,/^}/p' "$here/../../ruxnwddm/umd12_diag.c"
	sed -n '/^static const char \*const lost_work_lines/,/^}/p; /^static bool means_lost_work/,/^}/p; /^__declspec(dllexport) void RuxnLensFault/,/^}/p; /^static void lens_failed/,/^}/p' "$here/../winemetal_pvg.c"
} > "$out/diagnostics.inc"
"${HOST_CC:-cc}" -std=gnu11 -Wall -Wextra -Werror -fsanitize=address,undefined \
	-I"$here/stand-in" -I"$out" "$here/lens_diagnostics_test.c" -o "$out/lens_diagnostics"
"$out/lens_diagnostics"
# Only errors from the general logger. Omitted calls have their own sites.
patch="$here/../patches/dxmt-f9bff57/83-lens.diff"
test "$(grep -c '^+.*LensFault(LensDxmtError' "$patch")" = 2
! grep -q '^+.*level == LogLevel::Warn' "$patch"
