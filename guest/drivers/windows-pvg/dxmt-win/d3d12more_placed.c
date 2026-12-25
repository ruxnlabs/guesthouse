// SPDX-License-Identifier: MIT
//
// d3d12more's placedtex test (see d3d12more.c for the program): textures
// placed in heaps as Unreal's transient pools place them.
//   1. CreateHeap of 128 MiB, alignment 4 MiB and 64 KiB, with heap flags
//      none and each ALLOW_ONLY kind: every hr printed.
//   2. For a list of descriptions, GetResourceAllocationInfo (size and
//      alignment printed), then CreatePlacedResource at the next offset of
//      that alignment in the 4 MiB-aligned heap that allows everything.
//   3. Two 64x64 RGBA8 textures placed side by side, each filled with its
//      own colour from an upload buffer and read back: neither may show
//      the other's colour.
//   4. The engine's own transient pool (d3d12more_pool.c).
// The test fails on any refusal: on WARP (d3d12more warp placedtex) each of
// these succeeds at resource heap tier 2, which we report.

#include "d3d12more.h"

#define HEAP_BYTES (128ull << 20)
#define SIDE 64

struct texture_case {
	const char *name;
	D3D12_RESOURCE_DIMENSION dim;
	UINT64 width;
	UINT height, depth, mips, samples;
	DXGI_FORMAT format;
	D3D12_RESOURCE_FLAGS flags;
	UINT64 alignment;
};

static const struct texture_case cases[] = {
	{ "2D RGBA8 256x256, 9 levels", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 256, 256, 1, 9, 1,
	  DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, 0 },
	{ "BC1 256x256", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 256, 256, 1, 1, 1, DXGI_FORMAT_BC1_UNORM,
	  D3D12_RESOURCE_FLAG_NONE, 0 },
	{ "BC3 256x256", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 256, 256, 1, 1, 1, DXGI_FORMAT_BC3_UNORM,
	  D3D12_RESOURCE_FLAG_NONE, 0 },
	{ "BC7 256x256", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 256, 256, 1, 1, 1, DXGI_FORMAT_BC7_UNORM,
	  D3D12_RESOURCE_FLAG_NONE, 0 },
	{ "render target RGBA16F 512x512", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 512, 512, 1, 1, 1,
	  DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, 0 },
	{ "depth D32 512x512", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 512, 512, 1, 1, 1, DXGI_FORMAT_D32_FLOAT,
	  D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, 0 },
	{ "depth D24S8 512x512", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 512, 512, 1, 1, 1,
	  DXGI_FORMAT_D24_UNORM_S8_UINT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, 0 },
	{ "UAV R32F 256x256", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 256, 256, 1, 1, 1, DXGI_FORMAT_R32_FLOAT,
	  D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, 0 },
	{ "2D array RGBA8 128x128x4", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 128, 128, 4, 1, 1,
	  DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, 0 },
	{ "cube RGBA8 128x128x6, 8 levels", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 128, 128, 6, 8, 1,
	  DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, 0 },
	{ "3D RGBA8 64x64x64", D3D12_RESOURCE_DIMENSION_TEXTURE3D, 64, 64, 64, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM,
	  D3D12_RESOURCE_FLAG_NONE, 0 },
	{ "4x target RGBA8 256x256", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 256, 256, 1, 1, 4,
	  DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, 0 },
	{ "4x depth D32 256x256", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 256, 256, 1, 1, 4, DXGI_FORMAT_D32_FLOAT,
	  D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, 0 },
	{ "small RGBA8 64x64, 4 KiB alignment asked", D3D12_RESOURCE_DIMENSION_TEXTURE2D, 64, 64, 1, 1, 1,
	  DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, 4096 },
};

static void describe(const struct texture_case *t, D3D12_RESOURCE_DESC *rd)
{
	memset(rd, 0, sizeof(*rd));
	rd->Dimension = t->dim;
	rd->Alignment = t->alignment;
	rd->Width = t->width;
	rd->Height = t->height;
	rd->DepthOrArraySize = (UINT16)t->depth;
	rd->MipLevels = (UINT16)t->mips;
	rd->Format = t->format;
	rd->SampleDesc.Count = t->samples;
	rd->Flags = t->flags;
}

static D3D12_RESOURCE_STATES first_state(D3D12_RESOURCE_FLAGS flags)
{
	if (flags & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)
		return D3D12_RESOURCE_STATE_DEPTH_WRITE;
	if (flags & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)
		return D3D12_RESOURCE_STATE_RENDER_TARGET;
	return D3D12_RESOURCE_STATE_COMMON;
}

static UINT64 align_up(UINT64 v, UINT64 a)
{
	return a ? (v + a - 1) / a * a : v;
}

// 1: every heap kind; the 4 MiB-aligned one that allows everything is kept.
static int make_heaps(struct ctx *c, ID3D12Heap **keep)
{
	static const struct {
		const char *name;
		D3D12_HEAP_FLAGS flags;
	} kinds[] = {
		{ "all resources", D3D12_HEAP_FLAG_NONE },
		{ "buffers only", D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS },
		{ "non-target textures only", D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES },
		{ "target textures only", D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES },
	};
	static const UINT64 alignments[] = { 4194304, 65536 };
	UINT a, k, failed = 0;

	*keep = NULL;
	for (a = 0; a < ARRAYSIZE(alignments); a++)
		for (k = 0; k < ARRAYSIZE(kinds); k++) {
			D3D12_HEAP_DESC hd = { HEAP_BYTES, util_default_heap, alignments[a], kinds[k].flags };
			ID3D12Heap *heap = NULL;
			HRESULT hr = ID3D12Device_CreateHeap(c->dev, &hd, &IID_ID3D12Heap, (void **)&heap);

			printf("placedtex heap 128 MiB, alignment %llu, %s: %08lx\n", (unsigned long long)alignments[a],
			       kinds[k].name, (unsigned long)hr);
			failed += FAILED(hr);
			if (SUCCEEDED(hr) && a == 0 && k == 0)
				*keep = heap;
			else if (heap)
				ID3D12Heap_Release(heap);
		}
	return failed != 0 || !*keep;
}

// 2: each description's size and alignment, and its placement.
static int place_cases(struct ctx *c, ID3D12Heap *heap, UINT64 *next)
{
	UINT i, failed = 0;

	for (i = 0; i < ARRAYSIZE(cases); i++) {
		D3D12_RESOURCE_DESC rd;
		D3D12_RESOURCE_ALLOCATION_INFO info;
		ID3D12Resource *res = NULL;
		HRESULT hr;
		UINT64 at;

		describe(&cases[i], &rd);
		info = ID3D12Device_GetResourceAllocationInfo(c->dev, 0, 1, &rd);
		if (info.SizeInBytes == ~0ull && rd.Alignment == 4096) {
			// The runtime's answer when 4 KiB is not possible: ask again
			// with the default, as an application does.
			rd.Alignment = 0;
			info = ID3D12Device_GetResourceAllocationInfo(c->dev, 0, 1, &rd);
		}
		at = align_up(*next, info.Alignment);
		hr = info.SizeInBytes == ~0ull || at + info.SizeInBytes > HEAP_BYTES ? E_INVALIDARG :
		     ID3D12Device_CreatePlacedResource(c->dev, heap, at, &rd, first_state(rd.Flags), NULL,
						       &IID_ID3D12Resource, (void **)&res);
		printf("placedtex %s: %llu bytes, alignment %llu, placed at %llu: %08lx\n", cases[i].name,
		       (unsigned long long)info.SizeInBytes, (unsigned long long)info.Alignment,
		       (unsigned long long)at, (unsigned long)hr);
		failed += FAILED(hr);
		if (SUCCEEDED(hr)) {
			*next = at + info.SizeInBytes;
			ID3D12Resource_Release(res);
		}
	}
	return failed != 0;
}

// 3: two neighbours, each its own colour, read back.
static int neighbours(struct ctx *c, ID3D12Heap *heap, UINT64 next)
{
	static const UINT colours[2] = { 0xff0000ffu, 0xff00ff00u };
	D3D12_RESOURCE_DESC rd;
	D3D12_RESOURCE_ALLOCATION_INFO info;
	D3D12_PLACED_SUBRESOURCE_FOOTPRINT print;
	ID3D12Resource *tex[2], *up, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	UINT64 at, row_bytes, total;
	UINT rows, n, x, y, wrong[2] = { 0, 0 };
	BYTE *p;

	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = SIDE;
	rd.Height = SIDE;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	rd.SampleDesc.Count = 1;
	info = ID3D12Device_GetResourceAllocationInfo(c->dev, 0, 1, &rd);
	ID3D12Device_GetCopyableFootprints(c->dev, &rd, 0, 1, 0, &print, &rows, &row_bytes, &total);
	at = align_up(next, info.Alignment);
	for (n = 0; n < 2; n++)
		CHECK("neighbour", ID3D12Device_CreatePlacedResource(c->dev, heap, at + n * info.SizeInBytes, &rd,
								      D3D12_RESOURCE_STATE_COPY_DEST, NULL,
								      &IID_ID3D12Resource, (void **)&tex[n]));
	if (util_buffer(c, &util_upload_heap, total * 2, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ,
			&up) ||
	    util_buffer(c, &util_readback_heap, total * 2, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
			&rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(up, 0, NULL, (void **)&p));
	for (n = 0; n < 2; n++)
		for (y = 0; y < SIDE; y++)
			for (x = 0; x < SIDE; x++)
				memcpy(p + n * total + y * print.Footprint.RowPitch + x * 4, &colours[n], 4);
	ID3D12Resource_Unmap(up, 0, NULL);
	for (n = 0; n < 2; n++) {
		D3D12_TEXTURE_COPY_LOCATION t = { tex[n], D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, { 0 } };
		D3D12_TEXTURE_COPY_LOCATION b = { up, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, { 0 } };

		b.PlacedFootprint = print;
		b.PlacedFootprint.Offset = n * total;
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &t, 0, 0, 0, &b, NULL);
	}
	for (n = 0; n < 2; n++) {
		D3D12_TEXTURE_COPY_LOCATION t = { tex[n], D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, { 0 } };
		D3D12_TEXTURE_COPY_LOCATION b = { rb, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, { 0 } };

		util_transition(cl, tex[n], D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
		b.PlacedFootprint = print;
		b.PlacedFootprint.Offset = n * total;
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &b, 0, 0, 0, &t, NULL);
	}
	if (util_run(c, cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, (void **)&p));
	for (n = 0; n < 2; n++)
		for (y = 0; y < SIDE; y++)
			for (x = 0; x < SIDE; x++) {
				UINT v;

				memcpy(&v, p + n * total + y * print.Footprint.RowPitch + x * 4, 4);
				wrong[n] += v != colours[n];
			}
	ID3D12Resource_Unmap(rb, 0, NULL);
	printf("placedtex neighbours (%llu bytes apart): %u and %u of %u texels not their own colour\n",
	       (unsigned long long)info.SizeInBytes, wrong[0], wrong[1], SIDE * SIDE);
	for (n = 0; n < 2; n++)
		ID3D12Resource_Release(tex[n]);
	ID3D12Resource_Release(up);
	ID3D12Resource_Release(rb);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	return wrong[0] || wrong[1];
}

// 4: two identical textures placed at the same offset in the default heap must
// alias the same backing memory (writing tex[0] is visible through tex[1]).
static int aliasing(struct ctx *c, ID3D12Heap *heap, UINT64 next)
{
	static const UINT colour = 0xff33aa55u;
	D3D12_RESOURCE_DESC rd;
	D3D12_RESOURCE_ALLOCATION_INFO info;
	D3D12_PLACED_SUBRESOURCE_FOOTPRINT print;
	ID3D12Resource *tex[2], *up, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_RESOURCE_BARRIER ab;
	UINT64 at, row_bytes, total;
	UINT rows, n, x, y, wrong = 0;
	BYTE *p;

	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = SIDE;
	rd.Height = SIDE;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	rd.SampleDesc.Count = 1;
	info = ID3D12Device_GetResourceAllocationInfo(c->dev, 0, 1, &rd);
	ID3D12Device_GetCopyableFootprints(c->dev, &rd, 0, 1, 0, &print, &rows, &row_bytes, &total);
	at = align_up(next, info.Alignment);
	for (n = 0; n < 2; n++)
		CHECK("alias", ID3D12Device_CreatePlacedResource(c->dev, heap, at, &rd,
								  D3D12_RESOURCE_STATE_COPY_DEST, NULL,
								  &IID_ID3D12Resource, (void **)&tex[n]));
	if (util_buffer(c, &util_upload_heap, total, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ,
			&up) ||
	    util_buffer(c, &util_readback_heap, total, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
			&rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(up, 0, NULL, (void **)&p));
	for (y = 0; y < SIDE; y++)
		for (x = 0; x < SIDE; x++)
			memcpy(p + y * print.Footprint.RowPitch + x * 4, &colour, 4);
	ID3D12Resource_Unmap(up, 0, NULL);
	{
		D3D12_TEXTURE_COPY_LOCATION t = { tex[0], D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, { 0 } };
		D3D12_TEXTURE_COPY_LOCATION b = { up, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, { 0 } };

		b.PlacedFootprint = print;
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &t, 0, 0, 0, &b, NULL);
	}
	memset(&ab, 0, sizeof(ab));
	ab.Type = D3D12_RESOURCE_BARRIER_TYPE_ALIASING;
	ab.Aliasing.pResourceBefore = tex[0];
	ab.Aliasing.pResourceAfter = tex[1];
	ID3D12GraphicsCommandList_ResourceBarrier(cl, 1, &ab);
	util_transition(cl, tex[1], D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	{
		D3D12_TEXTURE_COPY_LOCATION t = { tex[1], D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, { 0 } };
		D3D12_TEXTURE_COPY_LOCATION b = { rb, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, { 0 } };

		b.PlacedFootprint = print;
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &b, 0, 0, 0, &t, NULL);
	}
	if (util_run(c, cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, (void **)&p));
	for (y = 0; y < SIDE; y++)
		for (x = 0; x < SIDE; x++) {
			UINT v;

			memcpy(&v, p + y * print.Footprint.RowPitch + x * 4, 4);
			wrong += v != colour;
		}
	ID3D12Resource_Unmap(rb, 0, NULL);
	printf("placedtex aliasing (same offset %llu): %u of %u texels mismatched\n",
	       (unsigned long long)at, wrong, SIDE * SIDE);
	for (n = 0; n < 2; n++)
		ID3D12Resource_Release(tex[n]);
	ID3D12Resource_Release(up);
	ID3D12Resource_Release(rb);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	return wrong != 0;
}

int test_placed_textures(struct ctx *c)
{
	ID3D12Heap *heap;
	UINT64 next = 0;
	int failed;

	failed = make_heaps(c, &heap);
	if (!heap)
		return 1;
	failed += place_cases(c, heap, &next);
	failed += neighbours(c, heap, next);
	failed += aliasing(c, heap, next + (2ull << 20));
	ID3D12Heap_Release(heap);
	failed += place_pool(c);
	return failed != 0;
}
