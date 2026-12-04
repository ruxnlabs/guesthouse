#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Writes umd12_ddi_names.h: the field names of the Direct3D 12 DDI tables
# ruxnumd.dll fills, in table order, so the log can name a stub the runtime
# calls (umd12_stubs.c), and the names of the GetCaps types (umd12_diag.c). Run it again when the driver moves to another DDI
# version, with the tables of that version.
#
# Usage: sh umd12_ddi_names.sh d3d12umddi.h > umd12_ddi_names.h
set -eu

header=$1

table() {
	# $1 the struct, $2 the C name of the array
	echo "static const char *const $2[] = {"
	awk -v s="$1" '
		$0 ~ "^typedef struct " s "\r?$" { inside = 1; next }
		inside && /^}/ { exit }
		inside && /pfn/ {
			sub(/\r$/, ""); sub(/;.*/, "")
			n = split($0, words, /[ \t*]+/)
			print "\t\"" words[n] "\","
		}' "$header"
	echo "};"
	echo
}

echo "/* SPDX-License-Identifier: MIT */"
echo "/* Made by umd12_ddi_names.sh from d3d12umddi.h; do not edit. */"
echo
table D3D12DDI_DEVICE_FUNCS_CORE_0022 core_0022_names
table D3D12DDI_COMMAND_LIST_FUNCS_3D_0022 cl3d_0022_names
table D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001 queue_0001_names
table D3D12DDI_DEVICE_FUNCS_CORE_0080 core_0080_names
table D3D12DDI_COMMAND_LIST_FUNCS_3D_0074 cl3d_0074_names

echo "static const struct { UINT type; const char *name; } caps_names[] = {"
awk '
	/^typedef enum D3D12DDICAPS_TYPE\r?$/ { inside = 1; next }
	inside && /^}/ { exit }
	inside && /^ *D3D12DDICAPS_TYPE_[A-Z0-9_]+ *= *[0-9]+/ {
		sub(/\r$/, ""); split($0, parts, /[ =,]+/)
		name = parts[2]; sub(/^D3D12DDICAPS_TYPE_/, "", name)
		print "\t{ " parts[3] ", \"" name "\" },"
	}' "$header"
echo "};"
