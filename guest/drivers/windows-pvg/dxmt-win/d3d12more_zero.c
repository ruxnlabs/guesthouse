// SPDX-License-Identifier: MIT
//
// d3d12more's zerofresh test (see d3d12more.c for the program): what
// Direct3D 12 promises of new memory, that a committed buffer or texture
// and a new heap read zero (without D3D12_HEAP_FLAG_CREATE_NOT_ZEROED),
// also when their memory served something else just before. For each
// size, a buffer is made, filled with 0xa5 bytes by a copy, read and
// released, and made again at the same size: the new one must read all
// zero. The same for a 64x64 RGBA8 texture and for a 1 MiB heap with a
// buffer placed at 0. Pipelines are made and released first, so the memory
// their libraries held is handed out again too.
// Driver 0.3.143 failed this way: d3d12sm6's 64-bit add read the bytes the
// max test had left in a released buffer (r143).

#include "d3d12more.h"
#include "sm6/sm6_draws.h"

#define CODE(a) { a, sizeof(a) }
#define FILL 0xa5

static ID3D12Resource *buffer_of(struct ctx *c, ID3D12Heap *heap, UINT64 bytes, D3D12_RESOURCE_STATES state)
{
	D3D12_RESOURCE_DESC rd;
	ID3D12Resource *b = NULL;

	util_buffer_desc(&rd, bytes, D3D12_RESOURCE_FLAG_NONE);
	if (heap)
		ID3D12Device_CreatePlacedResource(c->dev, heap, 0, &rd, state, NULL, &IID_ID3D12Resource, (void **)&b);
	else
		ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd, state, NULL,
						     &IID_ID3D12Resource, (void **)&b);
	return b;
}

// Copies `res` (a buffer of `bytes`, or with `tex` a 64x64 RGBA8 texture)
// into a readback buffer, after first filling it with FILL when `fill`; the
// count of bytes read that are not zero.
static int read_nonzero(struct ctx *c, ID3D12Resource *res, BOOL tex, UINT64 bytes, BOOL fill, UINT64 *nonzero)
{
	ID3D12Resource *up = NULL, *rb = NULL;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_PLACED_SUBRESOURCE_FOOTPRINT print = { 0, { DXGI_FORMAT_R8G8B8A8_UNORM, 64, 64, 1, 256 } };
	UINT64 i;
	BYTE *p;

	if (util_buffer(c, &util_readback_heap, bytes, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	if (fill) {
		if (util_buffer(c, &util_upload_heap, bytes, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ,
				&up))
			return 1;
		CHECK("map", ID3D12Resource_Map(up, 0, NULL, (void **)&p));
		memset(p, FILL, (size_t)bytes);
		ID3D12Resource_Unmap(up, 0, NULL);
	}
	if (tex) {
		D3D12_TEXTURE_COPY_LOCATION t = { res, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, { 0 } };
		D3D12_TEXTURE_COPY_LOCATION b = { NULL, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, { 0 } };

		b.PlacedFootprint = print;
		if (fill) {
			b.pResource = up;
			ID3D12GraphicsCommandList_CopyTextureRegion(cl, &t, 0, 0, 0, &b, NULL);
			util_transition(cl, res, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
		}
		b.pResource = rb;
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &b, 0, 0, 0, &t, NULL);
	} else {
		if (fill) {
			ID3D12GraphicsCommandList_CopyBufferRegion(cl, res, 0, up, 0, bytes);
			util_transition(cl, res, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
		}
		ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, res, 0, bytes);
	}
	if (util_run(c, cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, (void **)&p));
	for (*nonzero = 0, i = 0; i < bytes; i++)
		*nonzero += p[i] != 0;
	ID3D12Resource_Unmap(rb, 0, NULL);
	ID3D12Resource_Release(rb);
	if (up)
		ID3D12Resource_Release(up);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	return 0;
}

static ID3D12Resource *texture_of(struct ctx *c, D3D12_RESOURCE_STATES state)
{
	D3D12_RESOURCE_DESC rd;
	ID3D12Resource *t = NULL;

	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = 64;
	rd.Height = 64;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	rd.SampleDesc.Count = 1;
	ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd, state, NULL,
					     &IID_ID3D12Resource, (void **)&t);
	return t;
}

// Made, dirtied and released, then made again: how many bytes of the second
// one are not zero. kind 0 a committed buffer, 1 a texture, 2 a heap.
static int round_trip(struct ctx *c, int kind, UINT64 bytes, UINT64 *nonzero)
{
	UINT pass;

	for (pass = 0; pass < 2; pass++) {
		D3D12_HEAP_DESC hd = { 1 << 20, util_default_heap, 0, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS };
		D3D12_RESOURCE_STATES first = pass ? D3D12_RESOURCE_STATE_COPY_SOURCE : D3D12_RESOURCE_STATE_COPY_DEST;
		ID3D12Heap *heap = NULL;
		ID3D12Resource *r;

		if (kind == 2)
			CHECK("heap", ID3D12Device_CreateHeap(c->dev, &hd, &IID_ID3D12Heap, (void **)&heap));
		r = kind == 1 ? texture_of(c, first) : buffer_of(c, heap, bytes, first);
		if (!r) {
			printf("zerofresh: resource not made\n");
			return 1;
		}
		if (read_nonzero(c, r, kind == 1, bytes, !pass, nonzero))
			return 1;
		ID3D12Resource_Release(r);
		if (heap)
			ID3D12Heap_Release(heap);
	}
	return 0;
}

int test_zero_fresh(struct ctx *c)
{
	static const UINT64 sizes[] = { 256, 2056, 4096, 65536, 100000 };
	static const char *const kinds[3] = { "committed buffer", "texture 64x64 RGBA8", "buffer at 0 of a new heap" };
	ID3D12RootSignature *rs;
	UINT i, failed = 0;
	UINT64 nonzero;

	// Libraries made and given back first.
	if (more_root_sig_ia(c, &rs))
		return 1;
	for (i = 0; i < 20; i++) {
		D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;
		ID3D12PipelineState *pso;

		memset(&pd, 0, sizeof(pd));
		pd.pRootSignature = rs;
		pd.VS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_vs_half);
		pd.PS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_ps_red);
		pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
		pd.SampleMask = UINT_MAX;
		pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
		pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
		pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
		pd.NumRenderTargets = 1;
		pd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
		pd.SampleDesc.Count = 1;
		if (SUCCEEDED(ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState,
								      (void **)&pso)))
			ID3D12PipelineState_Release(pso);
	}
	for (i = 0; i < ARRAYSIZE(sizes); i++) {
		if (round_trip(c, 0, sizes[i], &nonzero))
			return 1;
		printf("zerofresh %s of %llu bytes, made again after a dirty one: %llu bytes not zero (want 0)\n",
		       kinds[0], (unsigned long long)sizes[i], (unsigned long long)nonzero);
		failed += nonzero != 0;
	}
	if (round_trip(c, 1, 64 * 256, &nonzero))
		return 1;
	printf("zerofresh %s, made again after a dirty one: %llu bytes not zero (want 0)\n", kinds[1],
	       (unsigned long long)nonzero);
	failed += nonzero != 0;
	if (round_trip(c, 2, 65536, &nonzero))
		return 1;
	printf("zerofresh %s, made again after a dirty one: %llu bytes not zero (want 0)\n", kinds[2],
	       (unsigned long long)nonzero);
	failed += nonzero != 0;
	return failed != 0;
}
