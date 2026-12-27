// SPDX-License-Identifier: MIT
// D3D12 resolve tests. Use all 4096 pixels, including the untouched guard area.
#include "../d3d12util.h"
#include <d3dcompiler.h>

#define WIDTH 64
#define DATA(b) ID3D10Blob_GetBufferPointer(b)
#define SIZE(b) ID3D10Blob_GetBufferSize(b)

struct image {
	ID3D12Resource *tex;
	ID3D12DescriptorHeap *heap;
	D3D12_CPU_DESCRIPTOR_HANDLE view;
	D3D12_RESOURCE_DESC desc;
};

static const char vs[] =
	"float4 main(uint n:SV_VertexID):SV_Position { return float4(n==2?1:-1,n==1?-1:1,0.5,1); }";

static int shader(const char *text, const char *profile, ID3DBlob **out)
{
	ID3DBlob *error = NULL;
	HRESULT hr = D3DCompile(text, strlen(text), NULL, NULL, NULL, "main", profile, 0, 0, out, &error);
	if (error) {
		fprintf(stderr, "%s\n", (char *)DATA(error));
		ID3D10Blob_Release(error);
	}
	CHECK(profile, hr);
	return 0;
}

static int create(struct ctx *c, struct image *image, DXGI_FORMAT fmt, UINT samples, BOOL depth, UINT slices)
{
	image->desc = (D3D12_RESOURCE_DESC){
		.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D, .Width = WIDTH, .Height = WIDTH,
		.DepthOrArraySize = slices, .MipLevels = 1, .SampleDesc = {samples, 0}, .Format = fmt,
		.Flags = depth ? D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL : D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
	};
	D3D12_RESOURCE_STATES state = depth ? D3D12_RESOURCE_STATE_DEPTH_WRITE : D3D12_RESOURCE_STATE_RENDER_TARGET;
	D3D12_DESCRIPTOR_HEAP_DESC hd = {.Type = depth ? D3D12_DESCRIPTOR_HEAP_TYPE_DSV : D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
					 .NumDescriptors = 1};
	CHECK("image", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, 0, &image->desc, state, NULL,
							    &IID_ID3D12Resource, (void **)&image->tex));
	CHECK("view heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap,
							      (void **)&image->heap));
	image->view = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(image->heap);
	if (depth)
		ID3D12Device_CreateDepthStencilView(c->dev, image->tex, NULL, image->view);
	else
		ID3D12Device_CreateRenderTargetView(c->dev, image->tex, NULL, image->view);
	return 0;
}

static void destroy(struct image *image)
{
	if (image->heap)
		ID3D12DescriptorHeap_Release(image->heap);
	ID3D12Resource_Release(image->tex);
}

enum kind { FLOAT_COLOR, SINT, UINT32_COLOR, DEPTH, STENCIL };
struct test {
	const char *name;
	enum kind kind;
	DXGI_FORMAT format;
	const char *ps;
	UINT expected[3];
};

static const struct test tests[] = {
	{"float", FLOAT_COLOR, DXGI_FORMAT_R32_FLOAT, "float main(uint i:SV_SampleIndex):SV_Target {return i+1;}",
	 {0x3f800000, 0x40800000, 0x40200000}},
	{"signed", SINT, DXGI_FORMAT_R8G8B8A8_SINT,
	 "int4 main(uint i:SV_SampleIndex):SV_Target {return int4(int(i)*4-8,0,0,0);}",
	 {248, 4, 0}},
	{"unsigned", UINT32_COLOR, DXGI_FORMAT_R8G8B8A8_UINT,
	 "uint4 main(float4 p:SV_Position,uint i:SV_SampleIndex):SV_Target {"
	 "return uint4(i==2 ? 237u : i+2,uint(p.x),uint(p.y),0);}", {2, 237, 0}},
	{"depth", DEPTH, DXGI_FORMAT_D32_FLOAT, "float main(uint i:SV_SampleIndex):SV_Depth {return (i+1)*0.125;}",
	 {0x3e000000, 0x3f000000, 0x3ea00000}},
	{"stencil", STENCIL, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, NULL, {77, 77, 0}},
};

// A resolve destination is not required to have ALLOW_RENDER_TARGET.
static int plain_destination(struct ctx *c, ID3D12GraphicsCommandList *list, struct image *image,
			     DXGI_FORMAT fmt, ID3D12Resource **upload)
{
	UINT bytes = WIDTH * WIDTH * 4;
	image->heap = NULL;
	image->desc = (D3D12_RESOURCE_DESC){
		.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D, .Width = WIDTH, .Height = WIDTH,
		.DepthOrArraySize = 1, .MipLevels = 1, .SampleDesc = {1, 0}, .Format = fmt,
	};
	CHECK("plain image", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, 0, &image->desc,
		D3D12_RESOURCE_STATE_COPY_DEST, NULL, &IID_ID3D12Resource, (void **)&image->tex));
	if (util_buffer(c, &util_upload_heap, bytes, 0, D3D12_RESOURCE_STATE_GENERIC_READ, upload))
		return 1;
	void *map;
	CHECK("zero", ID3D12Resource_Map(*upload, 0, NULL, &map));
	memset(map, 0, bytes);
	ID3D12Resource_Unmap(*upload, 0, NULL);
	D3D12_TEXTURE_COPY_LOCATION a = {.pResource = *upload, .Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
					 .PlacedFootprint = {0, {fmt, WIDTH, WIDTH, 1, WIDTH * 4}}};
	D3D12_TEXTURE_COPY_LOCATION b = {.pResource = image->tex, .Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
	ID3D12GraphicsCommandList_CopyTextureRegion(list, &b, 0, 0, 0, &a, NULL);
	return 0;
}

static int run(struct ctx *c, const struct test *test, D3D12_RESOLVE_MODE mode, BOOL copy)
{
	UINT plane = test->kind == STENCIL;
	BOOL depth = test->kind >= DEPTH;
	BOOL plain = test->kind == UINT32_COLOR && copy;
	ID3D12Resource *upload = NULL;
	DXGI_FORMAT resolve_fmt = plane ? DXGI_FORMAT_X32_TYPELESS_G8X24_UINT :
		depth ? DXGI_FORMAT_R32_FLOAT : test->format;
	ID3D12GraphicsCommandList *list;
	ID3D12GraphicsCommandList1 *cl;
	ID3D12CommandAllocator *alloc;
	ID3D12Resource *read;
	ID3D12PipelineState *pso = NULL;
	ID3D12RootSignature *rs = NULL;
	struct image src, dst, tmp;
	if (util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &list) ||
	    create(c, &src, test->format, 4, depth, 1) ||
	    (plain ? plain_destination(c, list, &dst, test->format, &upload) : create(c, &dst, test->format, 1, depth, 1)) ||
	    (copy && create(c, &tmp, test->format, 4, depth, 1)))
		return 1;
	CHECK("list1", ID3D12GraphicsCommandList_QueryInterface(list, &IID_ID3D12GraphicsCommandList1, (void **)&cl));
	if (depth) {
		UINT flags = D3D12_CLEAR_FLAG_DEPTH | (plane ? D3D12_CLEAR_FLAG_STENCIL : 0);
		ID3D12GraphicsCommandList_ClearDepthStencilView(list, src.view, flags, 1, 77, 0, NULL);
		ID3D12GraphicsCommandList_ClearDepthStencilView(list, dst.view, flags, 0, 0, 0, NULL);
	} else if (!plain) {
		float zero[4] = {0};
		ID3D12GraphicsCommandList_ClearRenderTargetView(list, dst.view, zero, 0, NULL);
	}
	if (test->ps) {
		ID3DBlob *vb, *pb;
		if (shader(vs, "vs_5_0", &vb) || shader(test->ps, "ps_5_0", &pb) || util_root_sig(c, NULL, 0, &rs))
			return 1;
		D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {
			.pRootSignature = rs, .VS = {DATA(vb), SIZE(vb)}, .PS = {DATA(pb), SIZE(pb)},
			.SampleMask = UINT_MAX, .SampleDesc = {4, 0},
			.RasterizerState = {.FillMode = D3D12_FILL_MODE_SOLID, .CullMode = D3D12_CULL_MODE_NONE,
					    .DepthClipEnable = TRUE, .MultisampleEnable = TRUE},
			.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
			.NumRenderTargets = depth ? 0 : 1, .RTVFormats = {depth ? DXGI_FORMAT_UNKNOWN : test->format},
			.DSVFormat = depth ? test->format : DXGI_FORMAT_UNKNOWN,
			.DepthStencilState = {.DepthEnable = depth, .DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL,
					      .DepthFunc = D3D12_COMPARISON_FUNC_ALWAYS},
		};
		pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
		CHECK("PSO", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));
		ID3D10Blob_Release(vb);
		ID3D10Blob_Release(pb);
		D3D12_VIEWPORT vp = {0, 0, 3 * WIDTH, 3 * WIDTH, 0, 1};
		D3D12_RECT rect = {0, 0, WIDTH, WIDTH};
		ID3D12GraphicsCommandList_SetGraphicsRootSignature(list, rs);
		ID3D12GraphicsCommandList_OMSetRenderTargets(list, depth ? 0 : 1, depth ? NULL : &src.view,
							      FALSE, depth ? &src.view : NULL);
		ID3D12GraphicsCommandList_IASetPrimitiveTopology(list, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
		ID3D12GraphicsCommandList_RSSetViewports(list, 1, &vp);
		ID3D12GraphicsCommandList_RSSetScissorRects(list, 1, &rect);
		ID3D12GraphicsCommandList_SetPipelineState(list, pso);
		ID3D12GraphicsCommandList_DrawInstanced(list, 3, 1, 0, 0);
	}
	D3D12_RESOURCE_STATES state = depth ? D3D12_RESOURCE_STATE_DEPTH_WRITE : D3D12_RESOURCE_STATE_RENDER_TARGET;
	util_transition(list, src.tex, state, D3D12_RESOURCE_STATE_RESOLVE_SOURCE);
	util_transition(list, dst.tex, plain ? D3D12_RESOURCE_STATE_COPY_DEST : state, D3D12_RESOURCE_STATE_RESOLVE_DEST);
	D3D12_RECT region = {3, 5, 37, 39};
	if (copy) {
		util_transition(list, tmp.tex, state, D3D12_RESOURCE_STATE_RESOLVE_DEST);
		ID3D12GraphicsCommandList1_ResolveSubresourceRegion(cl, tmp.tex, plane, 7, 9, src.tex, plane, &region,
								   resolve_fmt, D3D12_RESOLVE_MODE_DECOMPRESS);
		util_transition(list, tmp.tex, D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_RESOLVE_SOURCE);
		region = (D3D12_RECT){7, 9, 41, 43};
	}
	ID3D12GraphicsCommandList1_ResolveSubresourceRegion(cl, dst.tex, plane, 12, 14, copy ? tmp.tex : src.tex,
							  plane, &region, resolve_fmt, mode);
	util_transition(list, dst.tex, D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	UINT64 bytes;
	D3D12_TEXTURE_COPY_LOCATION a = {.pResource = dst.tex, .Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
					 .SubresourceIndex = plane};
	D3D12_TEXTURE_COPY_LOCATION b = {.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
	ID3D12Device_GetCopyableFootprints(c->dev, &dst.desc, plane, 1, 0, &b.PlacedFootprint, NULL, NULL, &bytes);
	if (!bytes || bytes > 65536 || util_buffer(c, &util_readback_heap, bytes, 0, D3D12_RESOURCE_STATE_COPY_DEST, &read))
		return 1;
	b.pResource = read;
	ID3D12GraphicsCommandList_CopyTextureRegion(list, &b, 0, 0, 0, &a, NULL);
	if (util_run(c, list))
		return 1;
	const BYTE *map = NULL;
	CHECK("readback", ID3D12Resource_Map(read, 0, NULL, (void **)&map));
	UINT errors = 0, inside = 0, outside = 0, expected = 0;
	for (unsigned y = 0; y < WIDTH; ++y) {
		const BYTE *row = map + y * b.PlacedFootprint.Footprint.RowPitch;
		for (unsigned x = 0; x < WIDTH; ++x) {
			UINT value = plane ? row[x] : ((const UINT *)row)[x];
			BOOL written = x >= 12 && x < 46 && y >= 14 && y < 48;
			if (written) {
				inside = value;
				expected = test->expected[mode - 1];
				if (test->kind == UINT32_COLOR)
					expected |= ((x - 12 + 3) << 8) | ((y - 14 + 5) << 16);
			} else {
				outside = value;
			}
			errors += value != (written ? expected : 0);
		}
	}
	printf("%s mode=%u copy=%d inside=%08x outside=%08x expected=%08x errors=%u\n", test->name, mode, copy,
	       inside, outside, expected, errors);
	ID3D12Resource_Unmap(read, 0, NULL);
	ID3D12Resource_Release(read);
	ID3D12GraphicsCommandList1_Release(cl);
	ID3D12GraphicsCommandList_Release(list);
	ID3D12CommandAllocator_Release(alloc);
	if (pso) ID3D12PipelineState_Release(pso);
	if (rs) ID3D12RootSignature_Release(rs);
	if (upload) ID3D12Resource_Release(upload);
	destroy(&src);
	destroy(&dst);
	if (copy) destroy(&tmp);
	return !!errors;
}

// An 8x cube capture resolves all six faces on EndRenderPass. The clear
// makes the test independent of shader compilation and layered draws.
static int six_faces(struct ctx *c)
{
	ID3D12GraphicsCommandList *list;
	ID3D12GraphicsCommandList4 *pass;
	ID3D12CommandAllocator *alloc;
	ID3D12Resource *read;
	struct image color, depth, dst;
	const DXGI_FORMAT fmt = DXGI_FORMAT_R11G11B10_FLOAT;
	const UINT bytes = WIDTH * WIDTH * 4;
	if (util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &list) ||
	    create(c, &color, fmt, 8, FALSE, 6) || create(c, &depth, DXGI_FORMAT_D16_UNORM, 8, TRUE, 6) ||
	    create(c, &dst, fmt, 1, FALSE, 6) ||
	    util_buffer(c, &util_readback_heap, 6 * bytes, 0, D3D12_RESOURCE_STATE_COPY_DEST, &read))
		return 1;
	CHECK("list4", ID3D12GraphicsCommandList_QueryInterface(list, &IID_ID3D12GraphicsCommandList4, (void **)&pass));
	util_transition(list, dst.tex, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_RESOLVE_DEST);
	D3D12_RENDER_PASS_ENDING_ACCESS_RESOLVE_SUBRESOURCE_PARAMETERS regions[6] = {0};
	for (UINT i = 0; i < 6; ++i) {
		regions[i].SrcSubresource = regions[i].DstSubresource = i;
		regions[i].SrcRect = (D3D12_RECT){0, 0, WIDTH, WIDTH};
	}
	D3D12_RENDER_PASS_RENDER_TARGET_DESC rt = {.cpuDescriptor = color.view};
	rt.BeginningAccess.Type = D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_CLEAR;
	rt.BeginningAccess.Clear.ClearValue = (D3D12_CLEAR_VALUE){.Format = fmt, .Color = {1, 1, 1, 1}};
	rt.EndingAccess.Type = D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_RESOLVE;
	rt.EndingAccess.Resolve = (D3D12_RENDER_PASS_ENDING_ACCESS_RESOLVE_PARAMETERS){
		.pSrcResource = color.tex, .pDstResource = dst.tex, .SubresourceCount = 6,
		.pSubresourceParameters = regions, .Format = fmt, .ResolveMode = D3D12_RESOLVE_MODE_AVERAGE,
	};
	D3D12_RENDER_PASS_DEPTH_STENCIL_DESC ds = {.cpuDescriptor = depth.view};
	ds.DepthBeginningAccess.Type = D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_CLEAR;
	ds.DepthBeginningAccess.Clear.ClearValue.Format = DXGI_FORMAT_D16_UNORM;
	ds.DepthEndingAccess.Type = D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_DISCARD;
	ds.StencilBeginningAccess.Type = D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_NO_ACCESS;
	ds.StencilEndingAccess.Type = D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_NO_ACCESS;
	ID3D12GraphicsCommandList4_BeginRenderPass(pass, 1, &rt, &ds, 0);
	ID3D12GraphicsCommandList4_EndRenderPass(pass);
	util_transition(list, dst.tex, D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	for (UINT i = 0; i < 6; ++i) {
		D3D12_TEXTURE_COPY_LOCATION a = {.pResource = dst.tex, .Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
						 .SubresourceIndex = i};
		D3D12_TEXTURE_COPY_LOCATION b = {.pResource = read, .Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
						 .PlacedFootprint = {i * bytes, {fmt, WIDTH, WIDTH, 1, WIDTH * 4}}};
		ID3D12GraphicsCommandList_CopyTextureRegion(list, &b, 0, 0, 0, &a, NULL);
	}
	if (util_run(c, list))
		return 1;
	const UINT *pixels;
	CHECK("faces", ID3D12Resource_Map(read, 0, NULL, (void **)&pixels));
	const UINT white = (15u << 6) | (15u << 17) | (15u << 27);
	UINT errors = 0;
	for (UINT i = 0; i < 6 * WIDTH * WIDTH; ++i)
		errors += pixels[i] != white;
	printf("8x six-face render pass, errors=%u\n", errors);
	ID3D12Resource_Unmap(read, 0, NULL);
	ID3D12Resource_Release(read);
	ID3D12GraphicsCommandList4_Release(pass);
	ID3D12GraphicsCommandList_Release(list);
	ID3D12CommandAllocator_Release(alloc);
	destroy(&color);
	destroy(&depth);
	destroy(&dst);
	return errors != 0;
}

int main(int argc, char **argv)
{
	struct ctx c;
	if (argc < 2 || util_open(argv[1], D3D_FEATURE_LEVEL_11_0, &c))
		return 1;
	D3D12_FEATURE_DATA_D3D12_OPTIONS2 options = {0};
	CHECK("positions tier", ID3D12Device_CheckFeatureSupport(c.dev, D3D12_FEATURE_D3D12_OPTIONS2, &options, sizeof(options)));
	printf("programmable sample positions tier %d\n", options.ProgrammableSamplePositionsTier);
	if (argc > 2 && !strcmp(argv[2], "faces"))
		return six_faces(&c);
	int failed = 0, total = 0;
	for (UINT i = 0; i < ARRAYSIZE(tests); ++i) {
		if (argc > 2 && strcmp(argv[2], tests[i].name))
			continue;
		for (UINT mode = 1; mode <= (tests[i].expected[2] ? 3u : 2u); ++mode) {
			++total;
			failed += run(&c, &tests[i], mode, FALSE);
		}
		++total;
		failed += run(&c, &tests[i], D3D12_RESOLVE_MODE_MAX, TRUE);
	}
	printf("%d/%d passed\n", total - failed, total);
	return !total || failed;
}
