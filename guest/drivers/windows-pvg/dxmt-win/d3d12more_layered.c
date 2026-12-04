// SPDX-License-Identifier: MIT
//
// d3d12more's layered test (see d3d12more.c for the program): a 16x16
// target of 4 slices, cleared to black, all slices bound; a whole-target
// red triangle whose vertex shader writes SV_RenderTargetArrayIndex = 2
// (no geometry shader). Every slice is read back: slice 2 must be all red
// (256 pixels), the others all black. Once as a 2D array, once as a 3D
// texture (the index then picks the depth slice). With sm6/sm6_layered.h
// (DXC, sm6/make.sh) also in DXIL, directly and through a pass-through
// geometry shader, which the driver folds into the vertex stage.
//
// What it needs on the paravirtual device: the vertex function writing
// render_target_array_index (airconv), the pipeline's inputPrimitiveTopology
// (setting 11 on the wire) and the pass's renderTargetArrayLength (command
// 26, offset 568).

#include "d3d12more.h"
#include "triangle_dxbc.h"
#if __has_include("sm6/sm6_layered.h")
#include "sm6/sm6_layered.h"
#define HAVE_DXIL_LAYERED 1
#endif

#define SIDE 16
#define SLICES 4
#define ROW_PITCH 256	// D3D12_TEXTURE_DATA_PITCH_ALIGNMENT, more than 16 * 4 bytes
#define SLICE_PITCH (ROW_PITCH * SIDE)

struct shaders {
	const char *kind;
	D3D12_SHADER_BYTECODE vs, gs, ps;
};

static int make_pipeline(struct ctx *c, ID3D12RootSignature *rs, const struct shaders *sh, ID3D12PipelineState **pso)
{
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;

	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.VS = sh->vs;
	pd.GS = sh->gs;
	pd.PS = sh->ps;
	pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	pd.SampleMask = UINT_MAX;
	pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	pd.RasterizerState.DepthClipEnable = TRUE;
	pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	pd.NumRenderTargets = 1;
	pd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
	pd.SampleDesc.Count = 1;
	printf("layered: pipeline of %s\n", sh->kind);
	CHECK("layered PSO", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState,
								      (void **)pso));
	return 0;
}

// Red pixels in each slice of the readback buffer, and each slice's first
// pixel (its clear colour shows which slice the copy really read).
static UINT corner[SLICES];

static void count_red(const BYTE *data, UINT counts[SLICES])
{
	UINT s, y, x;

	for (s = 0; s < SLICES; s++) {
		memcpy(&corner[s], data + s * SLICE_PITCH, 4);
		counts[s] = 0;
		for (y = 0; y < SIDE; y++)
			for (x = 0; x < SIDE; x++) {
				const BYTE *p = data + s * SLICE_PITCH + y * ROW_PITCH + x * 4;

				counts[s] += p[0] == 255 && p[1] == 0 && p[2] == 0;
			}
	}
}

static int draw_layered(struct ctx *c, ID3D12RootSignature *rs, ID3D12PipelineState *pso, BOOL volume,
			UINT counts[SLICES])
{
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1 + SLICES, 0, 0 };
	D3D12_CPU_DESCRIPTOR_HANDLE one;
	UINT step;
	D3D12_VIEWPORT vp = { 0, 0, SIDE, SIDE, 0, 1 };
	D3D12_RECT sc = { 0, 0, SIDE, SIDE };
	D3D12_RESOURCE_DESC rd;
	D3D12_RENDER_TARGET_VIEW_DESC vd;
	D3D12_TEXTURE_COPY_LOCATION dst, src;
	ID3D12DescriptorHeap *heap;
	ID3D12Resource *rt, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	UINT s;
	void *p;

	memset(&rd, 0, sizeof(rd));
	rd.Dimension = volume ? D3D12_RESOURCE_DIMENSION_TEXTURE3D : D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = SIDE;
	rd.Height = SIDE;
	rd.DepthOrArraySize = SLICES;
	rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	rd.SampleDesc.Count = 1;
	rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
	CHECK("layered target", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE,
								      &rd, D3D12_RESOURCE_STATE_RENDER_TARGET, NULL,
								      &IID_ID3D12Resource, (void **)&rt));
	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	if (util_buffer(c, &util_readback_heap, SLICE_PITCH * SLICES, D3D12_RESOURCE_FLAG_NONE,
			D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	memset(&vd, 0, sizeof(vd));
	vd.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	if (volume) {
		vd.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE3D;
		vd.Texture3D.WSize = SLICES;
	} else {
		vd.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2DARRAY;
		vd.Texture2DArray.ArraySize = SLICES;
	}
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	ID3D12Device_CreateRenderTargetView(c->dev, rt, &vd, rtv);
	step = ID3D12Device_GetDescriptorHandleIncrementSize(c->dev, D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
	// Each slice cleared on its own first, to green 0, 0x40, 0x80, 0xc0 by
	// slice: a readback that reads the wrong slice shows the wrong green.
	for (s = 0; s < SLICES; s++) {
		const float green[4] = { 0, s * 64 / 255.0f, 0, 1 };

		if (volume) {
			vd.Texture3D.FirstWSlice = s;
			vd.Texture3D.WSize = 1;
		} else {
			vd.Texture2DArray.FirstArraySlice = s;
			vd.Texture2DArray.ArraySize = 1;
		}
		one.ptr = rtv.ptr + (SIZE_T)(1 + s) * step;
		ID3D12Device_CreateRenderTargetView(c->dev, rt, &vd, one);
		ID3D12GraphicsCommandList_ClearRenderTargetView(cl, one, green, 0, NULL);
	}

	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, 0, 0);
	util_transition(cl, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);

	memset(&dst, 0, sizeof(dst));
	memset(&src, 0, sizeof(src));
	dst.pResource = rb;
	dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst.PlacedFootprint.Footprint.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	dst.PlacedFootprint.Footprint.Width = SIDE;
	dst.PlacedFootprint.Footprint.Height = SIDE;
	dst.PlacedFootprint.Footprint.RowPitch = ROW_PITCH;
	src.pResource = rt;
	src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	if (volume) {
		// One subresource, all its depth slices.
		dst.PlacedFootprint.Footprint.Depth = SLICES;
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	} else {
		dst.PlacedFootprint.Footprint.Depth = 1;
		for (s = 0; s < SLICES; s++) {
			dst.PlacedFootprint.Offset = (UINT64)s * SLICE_PITCH;
			src.SubresourceIndex = s;
			ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
		}
	}
	if (util_run(c, cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, &p));
	count_red(p, counts);
	ID3D12Resource_Unmap(rb, 0, NULL);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12Resource_Release(rb);
	ID3D12Resource_Release(rt);
	ID3D12DescriptorHeap_Release(heap);
	return 0;
}

static int check(const char *kind, const UINT counts[SLICES])
{
	UINT s, wrong = 0;

	for (s = 0; s < SLICES; s++)
		wrong += counts[s] != (s == 2 ? SIDE * SIDE : 0);
	printf("layered %s: red pixels per slice %u %u %u %u (want 0 0 %u 0); first pixels %08x %08x %08x %08x "
	       "(cleared ff000000 ff004000 ff008000 ff00c000 before the draw)\n", kind, counts[0], counts[1],
	       counts[2], counts[3], SIDE * SIDE, corner[0], corner[1], corner[2], corner[3]);
	return wrong != 0;
}

#define CODE(a) { a, sizeof(a) }

static const struct shaders variants[] = {
	{ "DXBC, vertex shader", CODE(layered_vs_dxbc), { NULL, 0 }, CODE(red_ps_dxbc) },
#ifdef HAVE_DXIL_LAYERED
	{ "DXIL, vertex shader", CODE(sm6_layered_vs_direct), { NULL, 0 }, CODE(sm6_layered_ps) },
	{ "DXIL, pass-through geometry shader", CODE(sm6_layered_vs_feed), CODE(sm6_layered_gs),
	  CODE(sm6_layered_ps) },
#endif
};

int test_layered(struct ctx *c)
{
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	UINT counts[SLICES];
	char what[128];
	unsigned i;
	int failed = 0;

	if (more_root_sig(c, NULL, 0, &rs))
		return 1;
#ifndef HAVE_DXIL_LAYERED
	printf("layered: DXIL variants not built (no sm6/sm6_layered.h; run sm6/make.sh with DXC)\n");
#endif
	for (i = 0; i < ARRAYSIZE(variants); i++) {
		if (make_pipeline(c, rs, &variants[i], &pso)) {
			failed++;
			continue;
		}
		snprintf(what, sizeof(what), "2D array, %s", variants[i].kind);
		failed += draw_layered(c, rs, pso, FALSE, counts) ? 1 : check(what, counts);
		snprintf(what, sizeof(what), "3D, %s", variants[i].kind);
		failed += draw_layered(c, rs, pso, TRUE, counts) ? 1 : check(what, counts);
		ID3D12PipelineState_Release(pso);
	}
	ID3D12RootSignature_Release(rs);
	return failed != 0;
}
