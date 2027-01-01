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
