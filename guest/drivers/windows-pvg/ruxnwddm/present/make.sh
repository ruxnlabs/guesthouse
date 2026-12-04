#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Compiles present.hlsl with DXC into ../umd12_present_shaders.h, kept in the
# repo so the driver's build needs no DXC. Run it again after changing the
# HLSL. Usage: DXC=/path/to/dxc sh make.sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
dxc=${DXC:-dxc}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

compile() {
	# $1 profile, $2 entry, $3 C name
	"$dxc" -T "$1" -E "$2" -Fo "$tmp/$3.cso" "$here/present.hlsl" > /dev/null
	(cd "$tmp" && xxd -i -n "$3" "$3.cso")
}

{
	echo "/* SPDX-License-Identifier: MIT */"
	echo "/* Made by present/make.sh with DXC from present.hlsl; do not edit. */"
	compile vs_6_0 vs_cover present_vs
	compile ps_6_0 ps_load present_ps
} | sed 's/^unsigned char/static const unsigned char/; s/^unsigned int .*//' > "$here/../umd12_present_shaders.h"
