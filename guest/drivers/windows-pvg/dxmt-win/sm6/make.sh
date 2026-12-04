#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Compiles the shader model 6.0 and 6.6 shaders of d3d12sm6 with DXC and writes
# them as C arrays to sm6_shaders.h, which is kept in the repo so the
# driver's build needs no DXC. Run it again after changing the HLSL.
#
# Usage: DXC=/path/to/dxc sh make.sh   (DXC built from
#        github.com/microsoft/DirectXShaderCompiler; its validator signs
#        the containers, which Microsoft's runtime requires)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
dxc=${DXC:-dxc}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

compile() {
	# $1 profile, $2 entry, $3 file, $4 C name
	"$dxc" -T "$1" -E "$2" -Fo "$tmp/$4.cso" "$here/$3" > /dev/null
	(cd "$tmp" && xxd -i -n "$4" "$4.cso")
}

{
	echo "/* SPDX-License-Identifier: MIT */"
	echo "/* Made by sm6/make.sh with DXC from triangle.hlsl, compute.hlsl, heap.hlsl, atomic64.hlsl and occlusion.hlsl; do not edit. */"
	compile vs_6_0 vs_main triangle.hlsl sm6_vs
	compile ps_6_0 ps_main triangle.hlsl sm6_ps
	compile cs_6_0 cs_index compute.hlsl sm6_cs_index
	compile cs_6_0 cs_wave compute.hlsl sm6_cs_wave
	compile cs_6_0 cs_base compute.hlsl sm6_cs_base
	compile cs_6_0 cs_alloc compute.hlsl sm6_cs_alloc
	compile cs_6_0 cs_alloc_sum compute.hlsl sm6_cs_alloc_sum
	compile cs_6_0 cs_count compute.hlsl sm6_cs_count
	compile vs_6_0 vs_rect occlusion.hlsl sm6_vs_rect
	compile ps_6_0 ps_rect occlusion.hlsl sm6_ps_rect
	compile cs_6_6 cs_index compute.hlsl sm66_cs_index
	compile cs_6_6 cs_heap heap.hlsl sm66_cs_heap
	compile cs_6_6 cs_max64 atomic64.hlsl sm66_cs_max64
	compile cs_6_6 cs_add64 atomic64.hlsl sm66_cs_add64
} | sed 's/^unsigned char/static const unsigned char/; s/^unsigned int .*//' > "$here/sm6_shaders.h"

# The layered test's DXIL shaders, in a header of their own: d3d12more
# builds the geometry-shader variant only when sm6_layered.h exists.
{
	echo "/* SPDX-License-Identifier: MIT */"
	echo "/* Made by sm6/make.sh with DXC from layered.hlsl; do not edit. */"
	compile vs_6_0 vs_direct layered.hlsl sm6_layered_vs_direct
	compile vs_6_0 vs_feed layered.hlsl sm6_layered_vs_feed
	compile gs_6_0 gs_route layered.hlsl sm6_layered_gs
	compile ps_6_0 ps_red layered.hlsl sm6_layered_ps
} | sed 's/^unsigned char/static const unsigned char/; s/^unsigned int .*//' > "$here/sm6_layered.h"

# d3d12more's draw tests, in a header of their own (d3d12more_draws.c).
{
	echo "/* SPDX-License-Identifier: MIT */"
	echo "/* Made by sm6/make.sh with DXC from draws.hlsl; do not edit. */"
	compile vs_6_0 vs_inst draws.hlsl sm6_draws_vs_inst
	compile ps_6_0 ps_colour draws.hlsl sm6_draws_ps_colour
	compile vs_6_0 vs_half draws.hlsl sm6_draws_vs_half
	compile gs_6_0 gs_cube draws.hlsl sm6_draws_gs_cube
	compile ps_6_0 ps_red draws.hlsl sm6_draws_ps_red
	compile ps_6_0 ps_count draws.hlsl sm6_draws_ps_count
	compile vs_6_0 vs_point draws.hlsl sm6_draws_vs_point
	compile gs_6_0 gs_sprite draws.hlsl sm6_draws_gs_sprite
	compile gs_6_0 gs_rows draws.hlsl sm6_draws_gs_rows
} | sed 's/^unsigned char/static const unsigned char/; s/^unsigned int .*//' > "$here/sm6_draws.h"

# d3d12more's texture test (d3d12more_textures.c).
{
	echo "/* SPDX-License-Identifier: MIT */"
	echo "/* Made by sm6/make.sh with DXC from textures.hlsl; do not edit. */"
	compile cs_6_0 cs_plain textures.hlsl sm6_tex_plain
	compile cs_6_0 cs_slices textures.hlsl sm6_tex_slices
	compile cs_6_0 cs_cube textures.hlsl sm6_tex_cube
} | sed 's/^unsigned char/static const unsigned char/; s/^unsigned int .*//' > "$here/sm6_textures.h"

# d3d12more's tessellation tests (d3d12more_tess.c).
{
	echo "/* SPDX-License-Identifier: MIT */"
	echo "/* Made by sm6/make.sh with DXC from tess.hlsl; do not edit. */"
	compile vs_6_0 vs_cp tess.hlsl sm6_tess_vs
	compile hs_6_0 hs_main tess.hlsl sm6_tess_hs
	compile ds_6_0 ds_main tess.hlsl sm6_tess_ds
} | sed 's/^unsigned char/static const unsigned char/; s/^unsigned int .*//' > "$here/sm6_tess.h"
