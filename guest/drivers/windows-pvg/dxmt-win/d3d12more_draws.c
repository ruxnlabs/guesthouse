// SPDX-License-Identifier: MIT
//
// d3d12more's draw tests (see d3d12more.c for the program), each on a
// 16x16 RGBA8 target or none, shaders from sm6/draws.hlsl:
//   baseinstance  one instance at StartInstanceLocation 3: the triangle
//                 takes element 3 of a per-instance colour buffer (blue),
//                 and SV_InstanceID is 0 (else it is drawn off the target)
//   cubecopy      two instances (left and right half) through a geometry
//                 shader that copies each triangle to all 6 slices of an
//                 array: every slice all red (the N-layer fold, N = 6)
//   noattach      a pass with no render target, 16x16 viewport, whose
//                 pixel shader adds 1 to a UAV per pixel: 256
//   depthcopy     a D32_FLOAT_S8X24 target cleared to depth 0.25 and
//                 stencil 7, both planes copied to a buffer and read
//   gssprite      a geometry shader no fold takes (a point to a quad over
//                 the bottom-right quarter): 64 of 256 pixels red
//   gsrows        point p (0..3) emits p one-row quads, each strip cut
//                 after its quad: in column block p rows 0..p-1 red, 96
//   gsbig         gssprite with 60000 points (about 5 MiB of scratch, more
//                 than the 4 MiB GPU heap): still the quarter, 64

#include "d3d12more.h"
#include "sm6/sm6_draws.h"

#define SIDE 16
#define ROW_PITCH 256
#define SLICE_PITCH (ROW_PITCH * SIDE)
#define CODE(a) { a, sizeof(a) }

static const D3D12_VIEWPORT whole_vp = { 0, 0, SIDE, SIDE, 0, 1 };
static const D3D12_RECT whole_sc = { 0, 0, SIDE, SIDE };

static void pipeline_base(D3D12_GRAPHICS_PIPELINE_STATE_DESC *pd, ID3D12RootSignature *rs)
{
	memset(pd, 0, sizeof(*pd));
	pd->pRootSignature = rs;
	pd->BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	pd->SampleMask = UINT_MAX;
	pd->RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	pd->RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	pd->RasterizerState.DepthClipEnable = TRUE;
	pd->PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	pd->NumRenderTargets = 1;
	pd->RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
	pd->SampleDesc.Count = 1;
}

static int texture(struct ctx *c, D3D12_RESOURCE_DIMENSION dim, UINT slices, DXGI_FORMAT format,
		   D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state, ID3D12Resource **out)
{
	D3D12_RESOURCE_DESC rd;

	memset(&rd, 0, sizeof(rd));
	rd.Dimension = dim;
	rd.Width = SIDE;
	rd.Height = SIDE;
	rd.DepthOrArraySize = (UINT16)slices;
	rd.MipLevels = 1;
	rd.Format = format;
	rd.SampleDesc.Count = 1;
	rd.Flags = flags;
	CHECK("texture", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
							      state, NULL, &IID_ID3D12Resource, (void **)out));
	return 0;
}

// Copies subresource `sub` of an RGBA8 target into the readback buffer at
// `offset`, rows ROW_PITCH apart.
static void copy_out(ID3D12GraphicsCommandList *cl, ID3D12Resource *rt, UINT sub, ID3D12Resource *rb, UINT64 offset,
		     DXGI_FORMAT format)
{
	D3D12_TEXTURE_COPY_LOCATION dst, src;

	memset(&dst, 0, sizeof(dst));
	memset(&src, 0, sizeof(src));
	dst.pResource = rb;
	dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst.PlacedFootprint.Offset = offset;
	dst.PlacedFootprint.Footprint.Format = format;
	dst.PlacedFootprint.Footprint.Width = SIDE;
	dst.PlacedFootprint.Footprint.Height = SIDE;
	dst.PlacedFootprint.Footprint.Depth = 1;
	dst.PlacedFootprint.Footprint.RowPitch = ROW_PITCH;
	src.pResource = rt;
	src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	src.SubresourceIndex = sub;
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
}

// Pixels of one RGBA8 slice in the readback memory equal to `want`.
static UINT count_pixels(const BYTE *slice, UINT want)
{
	UINT x, y, n = 0, v;

	for (y = 0; y < SIDE; y++)
		for (x = 0; x < SIDE; x++) {
			memcpy(&v, slice + y * ROW_PITCH + x * 4, 4);
			n += v == want;
		}
	return n;
}

static int map_read(ID3D12Resource *rb, void *out, SIZE_T bytes)
{
	void *p;

	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, &p));
	memcpy(out, p, bytes);
	ID3D12Resource_Unmap(rb, 0, NULL);
	return 0;
}

static int test_base_instance(struct ctx *c, ID3D12RootSignature *rs)
{
	static const float colours[4][4] = { { 1, 0, 0, 1 }, { 1, 1, 0, 1 }, { 0, 1, 0, 1 }, { 0, 0, 1, 1 } };
	static const D3D12_INPUT_ELEMENT_DESC element = { "COLOR", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 0,
							   D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA, 1 };
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	const float black[4] = { 0, 0, 0, 1 };
	ID3D12PipelineState *pso;
	ID3D12DescriptorHeap *heap;
	ID3D12Resource *rt, *rb, *vb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	D3D12_VERTEX_BUFFER_VIEW vbv;
	static BYTE pixels[SLICE_PITCH];
	UINT blue;

	pipeline_base(&pd, rs);
	pd.VS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_vs_inst);
	pd.PS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_ps_colour);
	pd.InputLayout.pInputElementDescs = &element;
	pd.InputLayout.NumElements = 1;
	CHECK("base instance PSO", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState,
									    (void **)&pso));
	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	if (texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1, DXGI_FORMAT_R8G8B8A8_UNORM,
		    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET, &rt) ||
	    upload(c, colours, sizeof(colours), &vb) ||
	    util_buffer(c, &util_readback_heap, SLICE_PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
			&rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	ID3D12Device_CreateRenderTargetView(c->dev, rt, NULL, rtv);
	vbv.BufferLocation = ID3D12Resource_GetGPUVirtualAddress(vb);
	vbv.SizeInBytes = sizeof(colours);
	vbv.StrideInBytes = sizeof(colours[0]);
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &whole_vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &whole_sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, black, 0, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_IASetVertexBuffers(cl, 0, 1, &vbv);
	ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, 0, 3);
	util_transition(cl, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
	copy_out(cl, rt, 0, rb, 0, DXGI_FORMAT_R8G8B8A8_UNORM);
	if (util_run(c, cl) || map_read(rb, pixels, sizeof(pixels)))
		return 1;
	blue = count_pixels(pixels, 0xffff0000u);
	printf("base instance: %u of %u pixels blue (element 3, SV_InstanceID 0); first pixel %08x\n", blue,
	       SIDE * SIDE, *(UINT *)pixels);
	return blue != SIDE * SIDE;
}

static int test_cube_copy(struct ctx *c, ID3D12RootSignature *rs)
{
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	D3D12_RENDER_TARGET_VIEW_DESC vd;
	const float black[4] = { 0, 0, 0, 1 };
	ID3D12PipelineState *pso;
	ID3D12DescriptorHeap *heap;
	ID3D12Resource *rt, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	static BYTE pixels[SLICE_PITCH * 6];
	UINT s, red[6], wrong = 0;

	pipeline_base(&pd, rs);
	pd.VS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_vs_half);
	pd.GS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_gs_cube);
	pd.PS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_ps_red);
	CHECK("cube copy PSO", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState,
									(void **)&pso));
	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	if (texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE2D, 6, DXGI_FORMAT_R8G8B8A8_UNORM,
		    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET, &rt) ||
	    util_buffer(c, &util_readback_heap, sizeof(pixels), D3D12_RESOURCE_FLAG_NONE,
			D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	memset(&vd, 0, sizeof(vd));
	vd.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	vd.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2DARRAY;
	vd.Texture2DArray.ArraySize = 6;
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	ID3D12Device_CreateRenderTargetView(c->dev, rt, &vd, rtv);
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &whole_vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &whole_sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, black, 0, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	more_draw(c, cl, 6, 2, 0, 0);
	util_transition(cl, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
	for (s = 0; s < 6; s++)
		copy_out(cl, rt, s, rb, (UINT64)s * SLICE_PITCH, DXGI_FORMAT_R8G8B8A8_UNORM);
	if (util_run(c, cl) || map_read(rb, pixels, sizeof(pixels)))
		return 1;
	for (s = 0; s < 6; s++) {
		red[s] = count_pixels(pixels + s * SLICE_PITCH, 0xff0000ffu);
		wrong += red[s] != SIDE * SIDE;
	}
	printf("cube copy (geometry shader to 6 slices, two instances): red pixels per slice %u %u %u %u %u %u "
	       "(want %u each)\n", red[0], red[1], red[2], red[3], red[4], red[5], SIDE * SIDE);
	return wrong != 0;
}

static int test_no_attachment(struct ctx *c)
{
	D3D12_ROOT_PARAMETER param;
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12Resource *uav, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	UINT count = 0;

	memset(&param, 0, sizeof(param));
	param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
	param.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
	if (more_root_sig(c, &param, 1, &rs))
		return 1;
	pipeline_base(&pd, rs);
	pd.VS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_vs_half);
	pd.PS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_ps_count);
	pd.NumRenderTargets = 0;
	pd.RTVFormats[0] = DXGI_FORMAT_UNKNOWN;
	pd.BlendState.RenderTarget[0].RenderTargetWriteMask = 0;
	CHECK("no-attachment PSO", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState,
									    (void **)&pso));
	if (util_buffer(c, &util_default_heap, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &uav) ||
	    util_buffer(c, &util_readback_heap, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_SetGraphicsRootUnorderedAccessView(cl, 0, ID3D12Resource_GetGPUVirtualAddress(uav));
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &whole_vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &whole_sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 0, NULL, FALSE, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	// Instances 0 and 1: the left and the right half, 128 pixels each.
	ID3D12GraphicsCommandList_DrawInstanced(cl, 6, 2, 0, 0);
	util_transition(cl, uav, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, uav, 0, 4);
	if (util_run(c, cl) || map_read(rb, &count, sizeof(count)))
		return 1;
	printf("pass with no render target: %u pixels counted (want %u)\n", count, SIDE * SIDE);
	return count != SIDE * SIDE;
}

static int test_depth_copy(struct ctx *c)
{
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1, 0, 0 };
	D3D12_TEXTURE_COPY_LOCATION dst, src;
	D3D12_PLACED_SUBRESOURCE_FOOTPRINT prints[2];
	D3D12_RESOURCE_DESC rd;
	UINT64 total;
	ID3D12DescriptorHeap *heap;
	ID3D12Resource *ds, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE dsv;
	static BYTE out[65536];
	float depth;
	UINT plane, stencil;

	CHECK("DSV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	if (texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1, DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
		    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_STATE_DEPTH_WRITE, &ds) ||
	    util_buffer(c, &util_readback_heap, sizeof(out), D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
			&rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	// The two planes' footprints as the runtime lays them out.
	rd = ID3D12Resource_GetDesc(ds);
	ID3D12Device_GetCopyableFootprints(c->dev, &rd, 0, 2, 0, prints, NULL, NULL, &total);
	if (total > sizeof(out)) {
		printf("depth copy: FAIL, footprints of %llu bytes, more than the test's %u\n",
		       (unsigned long long)total, (unsigned)sizeof(out));
		return 1;
	}
	dsv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	ID3D12Device_CreateDepthStencilView(c->dev, ds, NULL, dsv);
	ID3D12GraphicsCommandList_ClearDepthStencilView(cl, dsv, D3D12_CLEAR_FLAG_DEPTH | D3D12_CLEAR_FLAG_STENCIL,
							0.25f, 7, 0, NULL);
	util_transition(cl, ds, D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_COPY_SOURCE);
	for (plane = 0; plane < 2; plane++) {
		memset(&dst, 0, sizeof(dst));
		memset(&src, 0, sizeof(src));
		dst.pResource = rb;
		dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
		dst.PlacedFootprint = prints[plane];
		src.pResource = ds;
		src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
		src.SubresourceIndex = plane;	// plane 1 of a one-subresource texture is subresource 1
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	}
	if (util_run(c, cl) || map_read(rb, out, sizeof(out)))
		return 1;
	memcpy(&depth, out + prints[0].Offset + 5 * prints[0].Footprint.RowPitch + 5 * 4, 4);
	stencil = out[prints[1].Offset + 5 * prints[1].Footprint.RowPitch + 5];
	printf("depth copy: depth %.4f (want 0.2500), stencil %u (want 7)\n", depth, stencil);
	return depth != 0.25f || stencil != 7;
}

// A geometry shader in compute: `points` points through vs_point and `gs`,
// red where drawn; returns the red pixels inside and outside `want`.
static int draw_points(struct ctx *c, ID3D12RootSignature *rs, D3D12_SHADER_BYTECODE gs, UINT points,
		       int (*want)(UINT x, UINT y), UINT *inside, UINT *outside)
{
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	const float black[4] = { 0, 0, 0, 1 };
	ID3D12PipelineState *pso;
	ID3D12DescriptorHeap *heap;
	ID3D12Resource *rt, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	static BYTE pixels[SLICE_PITCH];
	UINT x, y, v;

	pipeline_base(&pd, rs);
	pd.VS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_vs_point);
	pd.GS = gs;
	pd.PS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_ps_red);
	pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT;
	CHECK("geometry PSO", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState,
								       (void **)&pso));
	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	if (texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1, DXGI_FORMAT_R8G8B8A8_UNORM,
		    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET, &rt) ||
	    util_buffer(c, &util_readback_heap, SLICE_PITCH, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
			&rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	ID3D12Device_CreateRenderTargetView(c->dev, rt, NULL, rtv);
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &whole_vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &whole_sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, black, 0, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_POINTLIST);
	more_draw(c, cl, points, 1, 0, 0);
	util_transition(cl, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
	copy_out(cl, rt, 0, rb, 0, DXGI_FORMAT_R8G8B8A8_UNORM);
	if (util_run(c, cl) || map_read(rb, pixels, sizeof(pixels)))
		return 1;
	*inside = *outside = 0;
	for (y = 0; y < SIDE; y++)
		for (x = 0; x < SIDE; x++) {
			memcpy(&v, pixels + y * ROW_PITCH + x * 4, 4);
			if (v == 0xff0000ffu)
				*(want(x, y) ? inside : outside) += 1;
		}
	return 0;
}

static int sprite_quarter(UINT x, UINT y)
{
	return x >= SIDE / 2 && y >= SIDE / 2;
}

// Column block p (4 pixels wide) has rows 0..p-1 of 4 pixels each red.
static int rows_of_block(UINT x, UINT y)
{
	return y / 4 < x / 4;
}

static int test_gs_compute(struct ctx *c, ID3D12RootSignature *rs, int rows, UINT points)
{
	UINT inside, outside, want = rows ? (0 + 1 + 2 + 3) * 16 : SIDE * SIDE / 4;

	if (draw_points(c, rs, rows ? (D3D12_SHADER_BYTECODE)CODE(sm6_draws_gs_rows) :
				      (D3D12_SHADER_BYTECODE)CODE(sm6_draws_gs_sprite),
			rows ? 4 : points, rows ? rows_of_block : sprite_quarter, &inside, &outside))
		return 1;
	printf("%s (geometry shader in compute, %u points): %u red where wanted (want %u), %u elsewhere (want 0)\n",
	       rows ? "rows with strip cuts" : "point to quad", rows ? 4 : points, inside, want, outside);
	return inside != want || outside;
}

int test_draws(struct ctx *c, const char *name)
{
	ID3D12RootSignature *rs;

	if (!strcmp(name, "noattach"))
		return test_no_attachment(c);
	if (!strcmp(name, "depthcopy"))
		return test_depth_copy(c);
	if (more_root_sig_ia(c, &rs))
		return 1;
	if (!strcmp(name, "baseinstance"))
		return test_base_instance(c, rs);
	if (!strcmp(name, "gssprite") || !strcmp(name, "gsrows") || !strcmp(name, "gsbig"))
		return test_gs_compute(c, rs, !strcmp(name, "gsrows"), !strcmp(name, "gsbig") ? 60000 : 1);
	return test_cube_copy(c, rs);
}
