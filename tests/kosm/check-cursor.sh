#!/bin/sh
# SPDX-License-Identifier: MIT
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
drivers=$root/guest/drivers
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Compile with the same local includes as each isolated driver. _KERNEL_MODE
# selects the kernel records with host stdint types for these native tests.
mkdir "$tmp/linux" "$tmp/windows"
for header in kosm_cursor.h kosm_protocol.h kosm_kernel_records.h; do
	cp -L "$drivers/linux-pvg/driver/$header" "$tmp/linux/"
	cp "$drivers/windows-pvg/ruxnwddm/$header" "$tmp/windows/"
done
for guest in linux windows; do
	"${CC:-cc}" -std=c11 -Wall -Wextra -Werror -D_KERNEL_MODE -I"$tmp/$guest" \
		"$root/tests/kosm/cursor.c" -o "$tmp/cursor"
	"$tmp/cursor"
	echo "K_CURSOR vectors passed ($guest)"
done
