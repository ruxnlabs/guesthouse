#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Compiles the shader model 6.0 and 6.6 shaders of d3d12sm6 with DXC and writes
# them as C arrays in headers under sm6/, which are kept in the repo so the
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
	(cd "$tmp" && xxd -i -n "$4" "$4.cso") |
		sed 's/^unsigned char/static const unsigned char/; s/^unsigned int .*//'
}

write_part() {
	# $1 out header, $2 note, followed by triples: profile entry hlsl c_name
	out=$here/$1
	note=$2
	shift 2
	{
		echo "/* SPDX-License-Identifier: MIT */"
		echo "/* $note */"
		while [ $# -ge 4 ]; do
			compile "$1" "$2" "$3" "$4"
			shift 4
		done
	} > "$out"
}

write_umbrella() {
	# $1 out header, $2 note, followed by included sub-headers
	out=$here/$1
	note=$2
	shift 2
	{
		echo "/* SPDX-License-Identifier: MIT */"
		echo "/* $note */"
		for sub in "$@"; do
			echo "#include \"$sub\""
		done
	} > "$out"
}

n_shaders="Made by sm6/make.sh with DXC from triangle.hlsl, compute.hlsl, heap.hlsl, atomic64.hlsl and occlusion.hlsl; do not edit."
write_part sm6_shaders_tri.h "$n_shaders" \
	vs_6_0 vs_main triangle.hlsl sm6_vs \
	ps_6_0 ps_main triangle.hlsl sm6_ps \
	cs_6_0 cs_index compute.hlsl sm6_cs_index
write_part sm6_shaders_cs.h "$n_shaders" \
	cs_6_0 cs_wave compute.hlsl sm6_cs_wave \
	cs_6_0 cs_base compute.hlsl sm6_cs_base \
	cs_6_0 cs_alloc compute.hlsl sm6_cs_alloc
write_part sm6_shaders_alloc.h "$n_shaders" \
	cs_6_0 cs_alloc_sum compute.hlsl sm6_cs_alloc_sum \
	cs_6_0 cs_count compute.hlsl sm6_cs_count \
	vs_6_0 vs_rect occlusion.hlsl sm6_vs_rect
write_part sm6_shaders_66a.h "$n_shaders" \
	ps_6_0 ps_rect occlusion.hlsl sm6_ps_rect \
	cs_6_6 cs_index compute.hlsl sm66_cs_index \
	cs_6_6 cs_heap heap.hlsl sm66_cs_heap
write_part sm6_shaders_66b.h "$n_shaders" \
	cs_6_6 cs_max64 atomic64.hlsl sm66_cs_max64 \
	cs_6_6 cs_add64 atomic64.hlsl sm66_cs_add64
write_umbrella sm6_shaders.h "$n_shaders" \
	sm6_shaders_tri.h sm6_shaders_cs.h sm6_shaders_alloc.h sm6_shaders_66a.h sm6_shaders_66b.h

# The layered test's DXIL shaders, in headers of their own: d3d12more
# builds the geometry-shader variant only when sm6_layered.h exists.
n_layered="Made by sm6/make.sh with DXC from layered.hlsl; do not edit."
write_part sm6_layered_vs.h "$n_layered" \
	vs_6_0 vs_direct layered.hlsl sm6_layered_vs_direct \
	vs_6_0 vs_feed layered.hlsl sm6_layered_vs_feed
write_part sm6_layered_gs.h "$n_layered" \
	gs_6_0 gs_route layered.hlsl sm6_layered_gs \
	ps_6_0 ps_red layered.hlsl sm6_layered_ps
write_umbrella sm6_layered.h "$n_layered" sm6_layered_vs.h sm6_layered_gs.h

# d3d12more's draw tests, in headers of their own (d3d12more_draws.c).
n_draws="Made by sm6/make.sh with DXC from draws.hlsl; do not edit."
write_part sm6_draws_inst.h "$n_draws" \
	vs_6_0 vs_inst draws.hlsl sm6_draws_vs_inst \
	ps_6_0 ps_colour draws.hlsl sm6_draws_ps_colour \
	vs_6_0 vs_half draws.hlsl sm6_draws_vs_half
write_part sm6_draws_cube.h "$n_draws" \
	gs_6_0 gs_cube draws.hlsl sm6_draws_gs_cube \
	ps_6_0 ps_red draws.hlsl sm6_draws_ps_red \
	ps_6_0 ps_count draws.hlsl sm6_draws_ps_count
write_part sm6_draws_gs.h "$n_draws" \
	vs_6_0 vs_point draws.hlsl sm6_draws_vs_point \
	gs_6_0 gs_sprite draws.hlsl sm6_draws_gs_sprite \
	gs_6_0 gs_rows draws.hlsl sm6_draws_gs_rows
write_umbrella sm6_draws.h "$n_draws" sm6_draws_inst.h sm6_draws_cube.h sm6_draws_gs.h

# d3d12more's texture test (d3d12more_textures.c).
write_part sm6_textures.h "Made by sm6/make.sh with DXC from textures.hlsl; do not edit." \
	cs_6_0 cs_plain textures.hlsl sm6_tex_plain \
	cs_6_0 cs_slices textures.hlsl sm6_tex_slices \
	cs_6_0 cs_cube textures.hlsl sm6_tex_cube

# d3d12more's tessellation tests (d3d12more_tess.c).
write_part sm6_tess.h "Made by sm6/make.sh with DXC from tess.hlsl; do not edit." \
	vs_6_0 vs_cp tess.hlsl sm6_tess_vs \
	hs_6_0 hs_main tess.hlsl sm6_tess_hs \
	ds_6_0 ds_main tess.hlsl sm6_tess_ds
