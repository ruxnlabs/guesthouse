// SPDX-License-Identifier: MIT
//
// Pixel-frequency side effects under MSAA. The triangle covers all 64x64
// pixels and stays inside the clip volume. A 192x192 viewport puts its
// hypotenuse outside the target. Each draw increments one word per pixel.
// With early tests the depth prepass occludes sample zero only.
#include "../d3d12util.h"
#include <d3d11.h>
#include <d3dcompiler.h>

#define SIDE 64
#define BYTES (SIDE * SIDE * sizeof(UINT))
#define DATA(b) ID3D10Blob_GetBufferPointer(b)
#define SIZE(b) ID3D10Blob_GetBufferSize(b)

static const char vs[] =
	"float4 main(uint n:SV_VertexID):SV_Position { return float4(n==2?1:-1,n==1?-1:1,0.5,1); }";
static const char depth[] = "float main():SV_Depth { return 0.25; }";
#define COUNTER "RWStructuredBuffer<uint> counts:register(u1);"
#define ADD "InterlockedAdd(counts[uint(p.y)*64+uint(p.x)],1);"
static const char pixel[] = COUNTER "float4 main(float4 p:SV_Position):SV_Target {" ADD "return 1;}";
static const char per_sample[] = COUNTER
	"float4 main(float4 p:SV_Position,uint s:SV_SampleIndex):SV_Target {" ADD "return float(s);}";
static const char early[] = COUNTER
	"[earlydepthstencil] float4 main(float4 p:SV_Position):SV_Target {" ADD "return 1;}";
static const char coverage[] = COUNTER
	"float4 main(float4 p:SV_Position,uint m:SV_Coverage):SV_Target {"
	"InterlockedAdd(counts[uint(p.y)*64+uint(p.x)],countbits(m)); return 1;}";

struct test {
	const char *name;
	const char *source;
	UINT samples, mask, expected;
};

static const struct test tests[] = {
	{ "single", pixel, 1, UINT_MAX, 1 },
	{ "pixel", pixel, 4, UINT_MAX, 1 },
	{ "masked", pixel, 4, 10, 1 },
	{ "sample", per_sample, 4, UINT_MAX, 4 },
	{ "coverage", coverage, 4, UINT_MAX, 4 },
	{ "early", early, 4, UINT_MAX, 1 },
};

// A six-face environment probe uses an R11G11B10 render target and D16
// depth. In the masked case only sample 7 can receive the write.
static const struct test probes[] = {
	{ "probe", pixel, 8, UINT_MAX, 1 },
	{ "masked", pixel, 8, 128, 1 },
	{ "sample", per_sample, 8, UINT_MAX, 8 },
	{ "coverage", coverage, 8, UINT_MAX, 8 },
	{ "early", early, 8, UINT_MAX, 1 },
};

// A diagonal from (0, 64) to (64, 0) cuts the 64 edge pixels in
// half. Samples with x + y < 0 are inside. Choose unequal lane masks.
static const char positions[] = COUNTER
	"float4 main(float4 p:SV_Position,uint m:SV_Coverage):SV_Target {"
	"InterlockedOr(counts[uint(p.y)*64+uint(p.x)],m); return 1;}";
static const struct test patterns[] = {
	{ "positions", positions, 2, UINT_MAX, 2 },
	{ "positions", positions, 4, UINT_MAX, 5 },
	{ "positions", positions, 8, UINT_MAX, 201 },
};

static int check_positions(const struct test *t, const UINT *pixels)
{
	unsigned errors = 0;
	for (unsigned y = 0; y < SIDE; ++y) {
		for (unsigned x = 0; x < SIDE; ++x) {
			unsigned expected = x + y < SIDE - 1 ? (1u << t->samples) - 1 :
					    x + y == SIDE - 1 ? t->expected : 0;
			errors += pixels[y * SIDE + x] != expected;
		}
	}
	printf("sample positions %ux edge mask %u expected %u, errors=%u\n",
	       t->samples, pixels[SIDE - 1], t->expected, errors);
	return errors != 0;
}

static int compile(const char *text, const char *profile, ID3DBlob **out)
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

static int check(const struct test *t, const UINT *pixels)
{
	if (t->source == positions)
		return check_positions(t, pixels);
	UINT hist[10] = {0};
	for (unsigned i = 0; i < SIDE * SIDE; ++i)
		++hist[pixels[i] < 9 ? pixels[i] : 9];
	UINT errors = SIDE * SIDE - hist[t->expected];
	printf("%s %ux expected %u, histogram 0..8,other =", t->name, t->samples, t->expected);
	for (unsigned i = 0; i < ARRAYSIZE(hist); ++i)
		printf(" %u", hist[i]);
	printf(", errors=%u\n", errors);
	return errors != 0;
}

static int draw11(const char *mode, const struct test *t, ID3DBlob *vb, ID3DBlob *pb, ID3DBlob *db)
{
	ID3D11Device *d = NULL;
	ID3D11DeviceContext *c = NULL;
	D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0;
	PFN_D3D11_CREATE_DEVICE create = D3D11CreateDevice;
	D3D_DRIVER_TYPE type = !strcmp(mode, "warp") ? D3D_DRIVER_TYPE_WARP : D3D_DRIVER_TYPE_HARDWARE;
	IDXGIAdapter1 *adapter = NULL;
	if (!strcmp(mode, "dxmt")) {
		if (!util_load_dxmt())
			return 1;
#ifdef _WIN64
		HMODULE dxmt = LoadLibraryW(L"ruxnd3d11.dll");
#else
		HMODULE dxmt = LoadLibraryW(L"ruxnd3d11_32.dll");
#endif
		if (!dxmt || !(create = (PFN_D3D11_CREATE_DEVICE)(void *)GetProcAddress(dxmt, "D3D11CreateDevice")))
			return 1;
	} else if (!strcmp(mode, "system")) {
		util_create_factory = CreateDXGIFactory1;
		adapter = util_our_adapter();
		if (!adapter)
			return 1;
		type = D3D_DRIVER_TYPE_UNKNOWN;
	}
	CHECK("D3D11CreateDevice", create((IDXGIAdapter *)adapter, type, NULL, 0, &level, 1,
						   D3D11_SDK_VERSION, &d, NULL, &c));
	if (adapter)
		IDXGIAdapter1_Release(adapter);
	ID3D11VertexShader *v = NULL;
	ID3D11PixelShader *p = NULL, *pre = NULL;
	CHECK("VS", ID3D11Device_CreateVertexShader(d, DATA(vb), SIZE(vb), NULL, &v));
	CHECK("PS", ID3D11Device_CreatePixelShader(d, DATA(pb), SIZE(pb), NULL, &p));
	ID3D11Texture2D *rt = NULL, *z = NULL;
	ID3D11RenderTargetView *rtv = NULL;
	ID3D11DepthStencilView *dsv = NULL;
	D3D11_TEXTURE2D_DESC td = {SIDE, SIDE, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM, {t->samples, 0},
				    D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET, 0, 0};
	CHECK("RT", ID3D11Device_CreateTexture2D(d, &td, NULL, &rt));
	CHECK("RTV", ID3D11Device_CreateRenderTargetView(d, (ID3D11Resource *)rt, NULL, &rtv));
	if (db) {
		td.Format = DXGI_FORMAT_D32_FLOAT;
		td.BindFlags = D3D11_BIND_DEPTH_STENCIL;
		CHECK("depth", ID3D11Device_CreateTexture2D(d, &td, NULL, &z));
		CHECK("DSV", ID3D11Device_CreateDepthStencilView(d, (ID3D11Resource *)z, NULL, &dsv));
		CHECK("prepass", ID3D11Device_CreatePixelShader(d, DATA(db), SIZE(db), NULL, &pre));
	}
	ID3D11Buffer *u = NULL, *read = NULL;
	ID3D11UnorderedAccessView *view = NULL;
	D3D11_BUFFER_DESC bd = {BYTES, D3D11_USAGE_DEFAULT, D3D11_BIND_UNORDERED_ACCESS, 0,
				D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, 4};
	CHECK("counts", ID3D11Device_CreateBuffer(d, &bd, NULL, &u));
	CHECK("UAV", ID3D11Device_CreateUnorderedAccessView(d, (ID3D11Resource *)u, NULL, &view));
	bd = (D3D11_BUFFER_DESC){BYTES, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ, 0, 0};
	CHECK("readback", ID3D11Device_CreateBuffer(d, &bd, NULL, &read));
	D3D11_RASTERIZER_DESC raster = {.FillMode = D3D11_FILL_SOLID, .CullMode = D3D11_CULL_NONE,
					  .DepthClipEnable = TRUE, .MultisampleEnable = TRUE};
	ID3D11RasterizerState *state = NULL;
	CHECK("raster", ID3D11Device_CreateRasterizerState(d, &raster, &state));
	const UINT zero[4] = {0};
	D3D11_VIEWPORT vp = {0, 0, 3 * SIDE, 3 * SIDE, 0, 1};
	ID3D11DeviceContext_ClearUnorderedAccessViewUint(c, view, zero);
	ID3D11DeviceContext_IASetPrimitiveTopology(c, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D11DeviceContext_RSSetViewports(c, 1, &vp);
	ID3D11DeviceContext_RSSetState(c, state);
	ID3D11DeviceContext_VSSetShader(c, v, NULL, 0);
	if (db) {
		ID3D11DeviceContext_ClearDepthStencilView(c, dsv, D3D11_CLEAR_DEPTH, 1, 0);
		ID3D11DeviceContext_OMSetRenderTargets(c, 1, &rtv, dsv);
		ID3D11DeviceContext_OMSetBlendState(c, NULL, NULL, 1);
		ID3D11DeviceContext_PSSetShader(c, pre, NULL, 0);
		ID3D11DeviceContext_Draw(c, 3, 0);
	}
	ID3D11DeviceContext_OMSetRenderTargetsAndUnorderedAccessViews(c, 1, &rtv, dsv, 1, 1, &view, NULL);
	ID3D11DeviceContext_OMSetBlendState(c, NULL, NULL, t->mask);
	ID3D11DeviceContext_PSSetShader(c, p, NULL, 0);
	ID3D11DeviceContext_Draw(c, 3, 0);
	ID3D11DeviceContext_ClearState(c);
	ID3D11DeviceContext_CopyResource(c, (ID3D11Resource *)read, (ID3D11Resource *)u);
	D3D11_MAPPED_SUBRESOURCE map;
	CHECK("map", ID3D11DeviceContext_Map(c, (ID3D11Resource *)read, 0, D3D11_MAP_READ, 0, &map));
	int status = check(t, map.pData);
	ID3D11DeviceContext_Unmap(c, (ID3D11Resource *)read, 0);
	ID3D11RasterizerState_Release(state);
	ID3D11Buffer_Release(read);
	ID3D11UnorderedAccessView_Release(view);
	ID3D11Buffer_Release(u);
	if (db) {
		ID3D11DepthStencilView_Release(dsv);
		ID3D11Texture2D_Release(z);
		ID3D11PixelShader_Release(pre);
	}
	ID3D11RenderTargetView_Release(rtv);
	ID3D11Texture2D_Release(rt);
	ID3D11PixelShader_Release(p);
	ID3D11VertexShader_Release(v);
	ID3D11DeviceContext_Release(c);
	ID3D11Device_Release(d);
	return status;
}

static DXGI_FORMAT format12(UINT samples, BOOL z)
{
	if (samples == 8)
		return z ? DXGI_FORMAT_D16_UNORM : DXGI_FORMAT_R11G11B10_FLOAT;
	return z ? DXGI_FORMAT_D32_FLOAT : DXGI_FORMAT_R8G8B8A8_UNORM;
}

static int target(struct ctx *c, UINT samples, BOOL z, ID3D12Resource **resource,
		  ID3D12DescriptorHeap **heap, D3D12_CPU_DESCRIPTOR_HANDLE *handle)
{
	D3D12_RESOURCE_DESC rd = {
		.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D, .Width = SIDE, .Height = SIDE,
		.DepthOrArraySize = samples == 8 ? 6 : 1, .MipLevels = 1, .SampleDesc = {samples, 0},
		.Format = format12(samples, z),
		.Flags = z ? D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL : D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
	};
	D3D12_RESOURCE_STATES state = z ? D3D12_RESOURCE_STATE_DEPTH_WRITE : D3D12_RESOURCE_STATE_RENDER_TARGET;
	D3D12_DESCRIPTOR_HEAP_DESC hd = {.Type = z ? D3D12_DESCRIPTOR_HEAP_TYPE_DSV : D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
					 .NumDescriptors = 1};
	if (samples == 8) {
		D3D12_FEATURE_DATA_MULTISAMPLE_QUALITY_LEVELS q = {rd.Format, samples, 0, 0};
		CHECK("sample count", ID3D12Device_CheckFeatureSupport(c->dev,
						      D3D12_FEATURE_MULTISAMPLE_QUALITY_LEVELS, &q, sizeof(q)));
		if (!q.NumQualityLevels) {
			fprintf(stderr, "8x unavailable on format %d\n", rd.Format);
			return 1;
		}
	}
	CHECK("attachment", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, 0, &rd, state, NULL,
								 &IID_ID3D12Resource, (void **)resource));
	CHECK("view heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)heap));
	*handle = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(*heap);
	if (z)
		ID3D12Device_CreateDepthStencilView(c->dev, *resource, NULL, *handle);
	else
		ID3D12Device_CreateRenderTargetView(c->dev, *resource, NULL, *handle);
	return 0;
}

static int resolve_probe(struct ctx *c, ID3D12GraphicsCommandList *cl, ID3D12Resource *rt,
			 ID3D12Resource **one, ID3D12Resource **result)
{
	D3D12_RESOURCE_DESC rd = {
		.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D, .Width = SIDE, .Height = SIDE,
		.DepthOrArraySize = 1, .MipLevels = 1, .SampleDesc = {1, 0}, .Format = DXGI_FORMAT_R11G11B10_FLOAT,
	};
	CHECK("resolve target", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, 0, &rd,
				   D3D12_RESOURCE_STATE_RESOLVE_DEST, NULL, &IID_ID3D12Resource, (void **)one));
	if (util_buffer(c, &util_readback_heap, BYTES, 0, D3D12_RESOURCE_STATE_COPY_DEST, result))
		return 1;
	util_transition(cl, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_RESOLVE_SOURCE);
	ID3D12GraphicsCommandList_ResolveSubresource(cl, *one, 0, rt, 0, rd.Format);
	util_transition(cl, *one, D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	D3D12_TEXTURE_COPY_LOCATION src = {.pResource = *one, .Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
	D3D12_TEXTURE_COPY_LOCATION dst = {
		.pResource = *result, .Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
		.PlacedFootprint = {0, {rd.Format, SIDE, SIDE, 1, SIDE * 4}},
	};
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	return 0;
}

static int draw12(const char *mode, const struct test *t, ID3DBlob *vb, ID3DBlob *pb, ID3DBlob *db)
{
	struct ctx c;
	ID3D12RootSignature *rs = NULL;
	ID3D12PipelineState *pso = NULL, *pre = NULL;
	ID3D12GraphicsCommandList *cl = NULL;
	ID3D12CommandAllocator *alloc = NULL;
	ID3D12Resource *zero = NULL, *buf = NULL, *read = NULL, *rt = NULL, *z = NULL;
	ID3D12DescriptorHeap *rh = NULL, *zh = NULL;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv, dsv;
	D3D12_ROOT_PARAMETER param = {.ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV,
				       .Descriptor = {1, 0}, .ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL};
	if (util_open(mode, D3D_FEATURE_LEVEL_11_0, &c) || util_root_sig(&c, &param, 1, &rs) ||
	    util_list(&c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl) ||
	    util_buffer(&c, &util_default_heap, BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_COPY_DEST, &buf) ||
	    util_buffer(&c, &util_readback_heap, BYTES, 0, D3D12_RESOURCE_STATE_COPY_DEST, &read) ||
	    util_buffer(&c, &util_upload_heap, BYTES, 0, D3D12_RESOURCE_STATE_GENERIC_READ, &zero) ||
	    target(&c, t->samples, FALSE, &rt, &rh, &rtv) ||
	    (db && target(&c, t->samples, TRUE, &z, &zh, &dsv)))
		return 1;
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd = {
		.pRootSignature = rs, .VS = {DATA(vb), SIZE(vb)}, .PS = {DATA(pb), SIZE(pb)},
		.SampleMask = t->mask, .SampleDesc = {t->samples, 0},
		.RasterizerState = {.FillMode = D3D12_FILL_MODE_SOLID, .CullMode = D3D12_CULL_MODE_NONE,
				    .DepthClipEnable = TRUE, .MultisampleEnable = TRUE},
		.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
		.NumRenderTargets = 1, .RTVFormats = {format12(t->samples, FALSE)},
		.DSVFormat = db ? format12(t->samples, TRUE) : DXGI_FORMAT_UNKNOWN,
		.DepthStencilState = {.DepthEnable = db != NULL, .DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL,
				      .DepthFunc = D3D12_COMPARISON_FUNC_LESS},
	};
	pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	CHECK("PSO", ID3D12Device_CreateGraphicsPipelineState(c.dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));
	void *map;
	CHECK("upload", ID3D12Resource_Map(zero, 0, NULL, &map));
	memset(map, 0, BYTES);
	ID3D12Resource_Unmap(zero, 0, NULL);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, buf, 0, zero, 0, BYTES);
	util_transition(cl, buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
	D3D12_VIEWPORT vp = {0, 0, 3 * SIDE, 3 * SIDE, 0, 1};
	D3D12_RECT rect = {0, 0, SIDE, SIDE};
	if (t->source == positions) {
		ID3D12GraphicsCommandList1 *list;
		D3D12_SAMPLE_POSITION pattern[8];
		CHECK("positions list", ID3D12GraphicsCommandList_QueryInterface(
			cl, &IID_ID3D12GraphicsCommandList1, (void **)&list));
		for (UINT i = 0; i < t->samples; ++i) {
			pattern[i].X = (t->expected & (1u << i)) ? -6 : 6;
			pattern[i].Y = (INT8)((int)i - 4);
		}
		ID3D12GraphicsCommandList1_SetSamplePositions(list, t->samples, 1, pattern);
		ID3D12GraphicsCommandList1_Release(list);
		vp.Width = vp.Height = SIDE;
	}
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_SetGraphicsRootUnorderedAccessView(cl, 0, ID3D12Resource_GetGPUVirtualAddress(buf));
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, db ? &dsv : NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &rect);
	if (db) {
		pd.SampleMask = 1;
		pd.PS = (D3D12_SHADER_BYTECODE){DATA(db), SIZE(db)};
		CHECK("prepass", ID3D12Device_CreateGraphicsPipelineState(c.dev, &pd, &IID_ID3D12PipelineState, (void **)&pre));
		ID3D12GraphicsCommandList_ClearDepthStencilView(cl, dsv, D3D12_CLEAR_FLAG_DEPTH, 1, 0, 0, NULL);
		ID3D12GraphicsCommandList_SetPipelineState(cl, pre);
		ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, 0, 0);
	}
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, 0, 0);
	util_transition(cl, buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, read, 0, buf, 0, BYTES);
	ID3D12Resource *one = NULL, *result = NULL;
	if (t == &probes[0] && resolve_probe(&c, cl, rt, &one, &result))
		return 1;
	if (util_run(&c, cl))
		return 1;
	CHECK("readback", ID3D12Resource_Map(read, 0, NULL, &map));
	int status = check(t, map);
	ID3D12Resource_Unmap(read, 0, NULL);
	if (result) {
		UINT errors = 0;
		CHECK("resolve readback", ID3D12Resource_Map(result, 0, NULL, &map));
		// In R11G11B10_FLOAT, 1.0 in each color has exponent 15 and zero mantissa.
		const UINT white = (15u << 6) | (15u << 17) | (15u << 27);
		for (UINT i = 0; i < SIDE * SIDE; ++i)
			errors += ((const UINT *)map)[i] != white;
		ID3D12Resource_Unmap(result, 0, NULL);
		ID3D12Resource_Release(result);
		ID3D12Resource_Release(one);
		printf("probe resolve, slice 0 of 6, errors=%u\n", errors);
		status |= errors != 0;
	}
	if (db) {
		ID3D12PipelineState_Release(pre);
		ID3D12DescriptorHeap_Release(zh);
		ID3D12Resource_Release(z);
	}
	ID3D12DescriptorHeap_Release(rh);
	ID3D12Resource_Release(rt);
	ID3D12Resource_Release(read);
	ID3D12Resource_Release(buf);
	ID3D12Resource_Release(zero);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12PipelineState_Release(pso);
	ID3D12RootSignature_Release(rs);
	ID3D12Fence_Release(c.fence);
	CloseHandle(c.event);
	ID3D12CommandQueue_Release(c.queue);
	if (c.info)
		ID3D12InfoQueue_Release(c.info);
	ID3D12Device_Release(c.dev);
	return status;
}

int main(int argc, char **argv)
{
	BOOL probe = argc == 4 && !strcmp(argv[2], "12") && !strcmp(argv[3], "probe");
	BOOL custom = argc == 4 && !strcmp(argv[2], "12") && !strcmp(argv[3], "positions");
	if ((!probe && !custom && argc != 3) || (strcmp(argv[1], "dxmt") && strcmp(argv[1], "system") && strcmp(argv[1], "warp")) ||
	    (strcmp(argv[2], "11") && strcmp(argv[2], "12"))) {
		puts("usage: ps_uav [dxmt|system|warp] [11|12] [probe|positions (12 only)]");
		return 2;
	}
	ID3DBlob *v = NULL, *d = NULL;
	if (compile(vs, "vs_5_0", &v) || compile(depth, "ps_5_0", &d))
		return 1;
	int failed = 0;
	unsigned count = custom ? ARRAYSIZE(patterns) : probe ? ARRAYSIZE(probes) : ARRAYSIZE(tests);
	for (unsigned i = 0; i < count; ++i) {
		const struct test *t = custom ? &patterns[i] : probe ? &probes[i] : &tests[i];
		ID3DBlob *p = NULL;
		if (compile(t->source, "ps_5_0", &p))
			return 1;
		failed += (!strcmp(argv[2], "11") ? draw11 : draw12)(argv[1], t, v, p, t->source == early ? d : NULL);
		ID3D10Blob_Release(p);
		fflush(stdout);
	}
	ID3D10Blob_Release(d);
	ID3D10Blob_Release(v);
	printf("D3D%s %s %u/%u passed\n", argv[2], argv[1], count - failed, count);
	return failed != 0;
}
