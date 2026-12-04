// SPDX-License-Identifier: MIT
//
// d3d12sm6's two files: d3d12sm6.c (the program, shader model 6.0 tests)
// and d3d12sm6_66.c (shader model 6.6 and 64-bit atomics).

#ifndef D3D12SM6_H
#define D3D12SM6_H

#include "d3d12util.h"
#include "sm6/sm6_shaders.h"

#define GROUPS 4
#define WORDS (GROUPS * 64)

extern BOOL sm6_dxmt_mode;

int sm6_root_sig(struct ctx *c, const D3D12_ROOT_PARAMETER *params, UINT count, D3D12_ROOT_SIGNATURE_FLAGS flags,
		 ID3D12RootSignature **out);
int run_compute(struct ctx *c, const void *code, SIZE_T bytes, ID3D12Resource *target, UINT *words,
		BOOL heap_indexed);
int count_wrong_index(const UINT *words);

int test_sm66(struct ctx *c, ID3D12Resource *buf);
int test_atomic64(struct ctx *c);

#endif
