// SPDX-License-Identifier: MIT
//
// d3d12more's tessellation tests (see d3d12more.c for the program), with
// sm6/tess.hlsl: flat quad patches at integer factors on a 16x16 target,
// so the red pixels are exactly the patches' rectangles.
//   tessquad   one patch (factor 3): the left half, 128 pixels
//   tessedge   two patches side by side (factors 3 and 5, the shared edge
//              4 on both sides): the whole target, 256, no crack
//   tessinst   one patch, two instances (the second one to the right):
//              256, the factors stepping per patch and instance

#include "d3d12more.h"
#include "sm6/sm6_tess.h"
#include "sm6/sm6_draws.h"

#define SIDE 16
#define ROW_PITCH 256
#define CODE(a) { a, sizeof(a) }

static int draw_patches(struct ctx *c, UINT patches, UINT instances, UINT *red, UINT *left_red)
{
	static const D3D12_VIEWPORT vp = { 0, 0, SIDE, SIDE, 0, 1 };
	static const D3D12_RECT sc = { 0, 0, SIDE, SIDE };
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	D3D12_RESOURCE_DESC rd;
	D3D12_TEXTURE_COPY_LOCATION dst, src;
	const float black[4] = { 0, 0, 0, 1 };
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12DescriptorHeap *heap;
	ID3D12Resource *rt, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	static BYTE pixels[ROW_PITCH * SIDE];
	UINT x, y, v;

	if (more_root_sig(c, NULL, 0, &rs))
		return 1;
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.VS = (D3D12_SHADER_BYTECODE)CODE(sm6_tess_vs);
	pd.HS = (D3D12_SHADER_BYTECODE)CODE(sm6_tess_hs);
	pd.DS = (D3D12_SHADER_BYTECODE)CODE(sm6_tess_ds);
	pd.PS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_ps_red);
	pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	pd.SampleMask = UINT_MAX;
	pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	pd.RasterizerState.DepthClipEnable = TRUE;
	pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH;
	pd.NumRenderTargets = 1;
	pd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
	pd.SampleDesc.Count = 1;
	CHECK("tessellation PSO", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState,
									   (void **)&pso));
	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = SIDE;
	rd.Height = SIDE;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	rd.SampleDesc.Count = 1;
	rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
	CHECK("target", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
							     D3D12_RESOURCE_STATE_RENDER_TARGET, NULL, &IID_ID3D12Resource,
							     (void **)&rt));
	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	if (util_buffer(c, &util_readback_heap, sizeof(pixels), D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
			&rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	ID3D12Device_CreateRenderTargetView(c->dev, rt, NULL, rtv);
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, black, 0, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_4_CONTROL_POINT_PATCHLIST);
	more_draw(c, cl, 4 * patches, instances, 0, 0);
	util_transition(cl, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
	memset(&dst, 0, sizeof(dst));
	memset(&src, 0, sizeof(src));
	dst.pResource = rb;
	dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst.PlacedFootprint.Footprint.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	dst.PlacedFootprint.Footprint.Width = SIDE;
	dst.PlacedFootprint.Footprint.Height = SIDE;
	dst.PlacedFootprint.Footprint.Depth = 1;
	dst.PlacedFootprint.Footprint.RowPitch = ROW_PITCH;
	src.pResource = rt;
	src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	if (util_run(c, cl))
		return 1;
	{
		void *p;

		CHECK("map", ID3D12Resource_Map(rb, 0, NULL, &p));
		memcpy(pixels, p, sizeof(pixels));
		ID3D12Resource_Unmap(rb, 0, NULL);
	}
	*red = *left_red = 0;
	for (y = 0; y < SIDE; y++)
		for (x = 0; x < SIDE; x++) {
			memcpy(&v, pixels + y * ROW_PITCH + x * 4, 4);
			if (v == 0xff0000ffu) {
				(*red)++;
				*left_red += x < SIDE / 2;
			}
		}
	return 0;
}

int test_tessellation(struct ctx *c, const char *name)
{
	UINT patches = !strcmp(name, "tessedge") ? 2 : 1;
	UINT instances = !strcmp(name, "tessinst") ? 2 : 1;
	UINT want = patches * instances * SIDE * SIDE / 2, red, left;

	if (draw_patches(c, patches, instances, &red, &left))
		return 1;
	printf("%s: %u patch(es), %u instance(s): %u red pixels (want %u), %u of them in the left half (want %u)\n",
	       name, patches, instances, red, want, left, SIDE * SIDE / 2);
	return red != want || left != SIDE * SIDE / 2;
}
