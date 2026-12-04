// SPDX-License-Identifier: MIT
//
// placedtex, part 4 (d3d12more_placed.c runs it): Unreal 5.0's transient
// pool as the Black Myth Wukong benchmark tool made it in run r139 (driver
// log lines "res args: reuse hResource ..."):
//   a 128 MiB heap of 4 MiB alignment that allows everything; a buffer as
//   wide as the heap placed at 0, then a 256 KiB buffer at 0 over it; then
//   render targets and UAV textures of odd sizes from 0x40000 on, in the
//   formats and initial states the engine used; and the small textures it
//   asks GetResourceAllocationInfo for with 4 KiB alignment, placed too.
// Each line prints the runtime's size and alignment and the hr; any refusal
// fails the group.
//
// Why: parts 1 to 3 did not have the engine's own cases; the game's
// E_INVALIDARG at D3D12Resources.cpp:718 came at the start of this pool
// (intermittent: runs of the same driver passed and failed there).

#include "d3d12more.h"

#define POOL_BYTES (128ull << 20)

struct pool_texture {
	const char *name;
	UINT64 width;
	UINT height, mips;
	DXGI_FORMAT format;
	D3D12_RESOURCE_FLAGS flags;
	D3D12_RESOURCE_STATES state;
	UINT64 asked;	// alignment asked; 4096 the small-texture request
};

#define RT D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
#define UAV D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
#define S_RT D3D12_RESOURCE_STATE_RENDER_TARGET
#define S_UAV D3D12_RESOURCE_STATE_UNORDERED_ACCESS
#define S_COMMON D3D12_RESOURCE_STATE_COMMON

static const struct pool_texture pool[] = {
	// The first one, at 0x40000 after the two buffers (the old assert).
	{ "R32_UINT 1276x716 target+UAV", 1276, 716, 1, DXGI_FORMAT_R32_UINT, RT | UAV, S_RT, 0 },
	{ "R16_UNORM 2048x2048 target", 2048, 2048, 1, DXGI_FORMAT_R16_UNORM, RT, S_RT, 0 },
	{ "R8G8B8A8_TYPELESS 1276x716 target+UAV", 1276, 716, 1, DXGI_FORMAT_R8G8B8A8_TYPELESS, RT | UAV, S_RT, 0 },
	{ "R16G16B16A16_FLOAT 1276x716 target", 1276, 716, 1, DXGI_FORMAT_R16G16B16A16_FLOAT, RT, S_RT, 0 },
	{ "R11G11B10_FLOAT 1276x716 UAV", 1276, 716, 1, DXGI_FORMAT_R11G11B10_FLOAT, UAV, S_UAV, 0 },
	{ "R16_FLOAT 638x358 UAV", 638, 358, 1, DXGI_FORMAT_R16_FLOAT, UAV, S_UAV, 0 },
	{ "R8_UNORM 1276x716 target+UAV", 1276, 716, 1, DXGI_FORMAT_R8_UNORM, RT | UAV, S_RT, 0 },
	{ "R32_UINT 1x1 UAV", 1, 1, 1, DXGI_FORMAT_R32_UINT, UAV, S_UAV, 0 },
	// The small textures it asks for with 4 KiB alignment (no flags).
	{ "BC3_TYPELESS 128x128, 4 KiB asked", 128, 128, 1, DXGI_FORMAT_BC3_TYPELESS, 0, S_COMMON, 4096 },
	{ "B8G8R8A8_TYPELESS 86x82, 4 KiB asked", 86, 82, 1, DXGI_FORMAT_B8G8R8A8_TYPELESS, 0, S_COMMON, 4096 },
	{ "BC1_TYPELESS 64x64 7 levels, 4 KiB asked", 64, 64, 7, DXGI_FORMAT_BC1_TYPELESS, 0, S_COMMON, 4096 },
	{ "B8G8R8A8_TYPELESS 1x1, 4 KiB asked", 1, 1, 1, DXGI_FORMAT_B8G8R8A8_TYPELESS, 0, S_COMMON, 4096 },
};

static HRESULT place_buffer(struct ctx *c, ID3D12Heap *heap, UINT64 bytes, ID3D12Resource **out)
{
	D3D12_RESOURCE_DESC rd;

	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
	rd.Width = bytes;
	rd.Height = 1;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.SampleDesc.Count = 1;
	rd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
	return ID3D12Device_CreatePlacedResource(c->dev, heap, 0, &rd, D3D12_RESOURCE_STATE_COMMON, NULL,
						 &IID_ID3D12Resource, (void **)out);
}

int place_pool(struct ctx *c)
{
	D3D12_HEAP_DESC hd = { POOL_BYTES, util_default_heap, 4194304, D3D12_HEAP_FLAG_NONE };
	ID3D12Resource *wide = NULL, *small = NULL;
	ID3D12Heap *heap = NULL;
	UINT64 next = 0x40000;
	UINT i, failed = 0;
	HRESULT hr;

	hr = ID3D12Device_CreateHeap(c->dev, &hd, &IID_ID3D12Heap, (void **)&heap);
	printf("placedtex pool heap 128 MiB, alignment 4 MiB: %08lx\n", (unsigned long)hr);
	if (FAILED(hr))
		return 1;
	hr = place_buffer(c, heap, POOL_BYTES, &wide);
	printf("placedtex pool buffer of 128 MiB at 0: %08lx\n", (unsigned long)hr);
	failed += FAILED(hr);
	hr = place_buffer(c, heap, 0x40000, &small);
	printf("placedtex pool buffer of 256 KiB at 0, over it: %08lx\n", (unsigned long)hr);
	failed += FAILED(hr);
	for (i = 0; i < ARRAYSIZE(pool); i++) {
		const struct pool_texture *t = &pool[i];
		D3D12_RESOURCE_ALLOCATION_INFO info;
		D3D12_RESOURCE_DESC rd;
		ID3D12Resource *res = NULL;
		BOOL asked_again = FALSE;
		UINT64 at;

		memset(&rd, 0, sizeof(rd));
		rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
		rd.Alignment = t->asked;
		rd.Width = t->width;
		rd.Height = t->height;
		rd.DepthOrArraySize = 1;
		rd.MipLevels = (UINT16)t->mips;
		rd.Format = t->format;
		rd.SampleDesc.Count = 1;
		rd.Flags = t->flags;
		info = ID3D12Device_GetResourceAllocationInfo(c->dev, 0, 1, &rd);
		if (info.SizeInBytes == ~0ull && rd.Alignment == 4096) {
			// The answer when 4 KiB is not possible; the engine asks again.
			rd.Alignment = 0;
			info = ID3D12Device_GetResourceAllocationInfo(c->dev, 0, 1, &rd);
			asked_again = TRUE;
		}
		at = (next + info.Alignment - 1) / (info.Alignment ? info.Alignment : 1) *
		     (info.Alignment ? info.Alignment : 1);
		hr = info.SizeInBytes == ~0ull || at + info.SizeInBytes > POOL_BYTES ? E_INVALIDARG :
		     ID3D12Device_CreatePlacedResource(c->dev, heap, at, &rd, t->state, NULL, &IID_ID3D12Resource,
						       (void **)&res);
		printf("placedtex pool %s: %llu bytes, alignment %llu%s, placed at 0x%llx: %08lx\n", t->name,
		       (unsigned long long)info.SizeInBytes, (unsigned long long)info.Alignment,
		       asked_again ? " (asked again with 0)" : "", (unsigned long long)at, (unsigned long)hr);
		failed += FAILED(hr);
		if (SUCCEEDED(hr)) {
			next = at + info.SizeInBytes;
			ID3D12Resource_Release(res);
		}
	}
	if (small)
		ID3D12Resource_Release(small);
	if (wide)
		ID3D12Resource_Release(wide);
	ID3D12Heap_Release(heap);
	return failed != 0;
}
