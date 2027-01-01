// SPDX-License-Identifier: MIT
// slices.exe warp|system|dxmt   copies of whole textures, copies between depth
// and colour, and views of some of a volume's depth slices. What to expect is
// worked out here, so each driver is held against Direct3D's rules.
#include "../d3d12util.h"
#include <d3dcompiler.h>

static int failed;
static UINT told; // wrong values printed since the last result

// Whether a value is wrong. The first of them are printed with their place.
static UINT wrong(const char *value, UINT level, UINT z, UINT y, UINT x, UINT want, UINT got)
{
	if (got != want && told++ < 48)
		printf("     %s, level or part %u, slice %u, y %u, x %u: wanted %u, got %u\n", value, level, z, y, x, want, got);
	return got != want;
}

static void result(const char *what, UINT bad, UINT all)
{
	printf("%s %s", bad ? "FAIL" : "ok  ", what);
	printf(bad ? ": %u of %u wrong\n" : "\n", bad, all);
	failed += !!bad;
	told = 0;
}

static int texture(struct ctx *c, D3D12_RESOURCE_DIMENSION dim, DXGI_FORMAT f, UINT side, UINT layers, UINT levels,
		   D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state, ID3D12Resource **out)
{
	D3D12_RESOURCE_DESC d = {.Dimension = dim, .Width = side, .Height = side, .DepthOrArraySize = (UINT16)layers,
				 .MipLevels = (UINT16)levels, .Format = f, .SampleDesc = {1, 0}, .Flags = flags};

	CHECK("texture", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, 0, &d, state, NULL,
							      &IID_ID3D12Resource, (void **)out));
	return 0;
}

#define PARTS 64
struct layout { D3D12_PLACED_SUBRESOURCE_FOOTPRINT at[PARTS]; UINT rows[PARTS], count; UINT64 width[PARTS], size; };

static struct layout layout(struct ctx *c, ID3D12Resource *r, UINT planes)
{
	struct layout l;
	D3D12_RESOURCE_DESC d = ID3D12Resource_GetDesc(r);

	l.count = d.MipLevels * planes * (d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? 1 : d.DepthOrArraySize);
	ID3D12Device_GetCopyableFootprints(c->dev, &d, 0, l.count, 0, l.at, l.rows, l.width, &l.size);
	return l;
}

static void between(ID3D12GraphicsCommandList *list, ID3D12Resource *tex, ID3D12Resource *buf, const struct layout *l, BOOL up)
{
	for (UINT i = 0; i < l->count; i++) {
		D3D12_TEXTURE_COPY_LOCATION t = {.pResource = tex, .Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, .SubresourceIndex = i};
		D3D12_TEXTURE_COPY_LOCATION b = {.pResource = buf, .Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, .PlacedFootprint = l->at[i]};

		ID3D12GraphicsCommandList_CopyTextureRegion(list, up ? &t : &b, 0, 0, 0, up ? &b : &t, NULL);
	}
}

// Low bytes only, so that every pattern is an ordinary number as a float, too.
static BYTE pattern(UINT part, UINT z, UINT y, UINT x) { return (BYTE)((part * 53 + z * 29 + y * 7 + x * 3) % 61 + 1); }

static int copy(struct ctx *c, const char *what, D3D12_RESOURCE_DIMENSION dim, DXGI_FORMAT sf, DXGI_FORMAT df, UINT side,
		UINT layers, UINT levels)
{
	ID3D12Resource *src, *dst, *up, *back;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *list;
	BYTE *p;
	UINT bad = 0, all = 0;

	if (texture(c, dim, sf, side, layers, levels, 0, D3D12_RESOURCE_STATE_COPY_DEST, &src) ||
	    texture(c, dim, df, side, layers, levels, 0, D3D12_RESOURCE_STATE_COPY_DEST, &dst))
		return 1;
	struct layout l = layout(c, src, 1), k = layout(c, dst, 1);	// each in its own format
	if (util_buffer(c, &util_upload_heap, l.size, 0, D3D12_RESOURCE_STATE_GENERIC_READ, &up) ||
	    util_buffer(c, &util_readback_heap, l.size, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &list))
		return 1;
	for (int check = 0; check < 2; check++) {
		CHECK("map", ID3D12Resource_Map(check ? back : up, 0, NULL, (void **)&p));
		for (UINT i = 0; i < l.count; i++)
			for (UINT z = 0; z < l.at[i].Footprint.Depth; z++)
				for (UINT y = 0; y < l.rows[i]; y++)
					for (UINT x = 0; x < l.width[i]; x++) {
						BYTE *b = p + l.at[i].Offset + (UINT64)l.at[i].Footprint.RowPitch * (z * l.rows[i] + y) + x;

						if (!check)
							*b = pattern(i, z, y, x);
						else
							all++, bad += wrong("byte", i, z, y, x, pattern(i, z, y, x), *b);
					}
		ID3D12Resource_Unmap(check ? back : up, 0, NULL);
		if (check)
			break;
		between(list, src, up, &l, TRUE);
		util_transition(list, src, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
		ID3D12GraphicsCommandList_CopyResource(list, dst, src);
		util_transition(list, dst, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
		between(list, dst, back, &k, FALSE);
		if (util_run(c, list))
			return 1;
	}
	result(what, bad, all);
	ID3D12GraphicsCommandList_Release(list);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12Resource_Release(back);
	ID3D12Resource_Release(up);
	ID3D12Resource_Release(dst);
	ID3D12Resource_Release(src);
	return 0;
}

// Three slices, each cleared to a depth of its own. bytes: of a texel of depth.
static int depth(struct ctx *c, const char *what, DXGI_FORMAT f, DXGI_FORMAT view, UINT bytes, BOOL stencil, BOOL round_trip)
{
	static const float value[] = {0.25f, 0.5f, 0.75f};
	const D3D12_RESOURCE_FLAGS ds = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
	ID3D12Resource *src, *dst, *again = NULL, *back, *last;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *list;
	ID3D12DescriptorHeap *heap;
	D3D12_DESCRIPTOR_HEAP_DESC hd = {.Type = D3D12_DESCRIPTOR_HEAP_TYPE_DSV, .NumDescriptors = 3};
	BYTE *p;
	UINT bad = 0, all = 0;

	if (texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE2D, f, 32, 3, 1, ds, D3D12_RESOURCE_STATE_DEPTH_WRITE, &src) ||
	    texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE2D, f, 32, 3, 1, stencil ? ds : 0, D3D12_RESOURCE_STATE_COPY_DEST, &dst) ||
	    (round_trip && texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE2D, f, 32, 3, 1, ds, D3D12_RESOURCE_STATE_COPY_DEST, &again)))
		return 1;
	last = again ? again : dst;
	struct layout l = layout(c, last, stencil ? 2 : 1);
	if (util_buffer(c, &util_readback_heap, l.size, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &list))
		return 1;
	CHECK("heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	D3D12_CPU_DESCRIPTOR_HANDLE cpu = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	for (UINT i = 0; i < 3; i++, cpu.ptr += ID3D12Device_GetDescriptorHandleIncrementSize(c->dev, hd.Type)) {
		D3D12_DEPTH_STENCIL_VIEW_DESC d = {.Format = view, .ViewDimension = D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
						   .Texture2DArray = {.FirstArraySlice = i, .ArraySize = 1}};

		ID3D12Device_CreateDepthStencilView(c->dev, src, &d, cpu);
		ID3D12GraphicsCommandList_ClearDepthStencilView(list, cpu, stencil ? D3D12_CLEAR_FLAG_DEPTH | D3D12_CLEAR_FLAG_STENCIL :
								D3D12_CLEAR_FLAG_DEPTH, value[i], (UINT8)(40 + i), 0, NULL);
	}
	util_transition(list, src, D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyResource(list, dst, src);
	util_transition(list, dst, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	if (again) {
		ID3D12GraphicsCommandList_CopyResource(list, again, dst);
		util_transition(list, again, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	}
	between(list, last, back, &l, FALSE);
	if (util_run(c, list))
		return 1;
	CHECK("map", ID3D12Resource_Map(back, 0, NULL, (void **)&p));
	for (UINT i = 0; i < l.count; i++)
		for (UINT y = 0; y < 32; y++)
			for (UINT x = 0; x < 32; x++, all++) {
				const BYTE *row = p + l.at[i].Offset + (UINT64)l.at[i].Footprint.RowPitch * y;

				if (i >= 3)
					bad += row[x] != 40 + i - 3;
				else if (bytes == 4)
					bad += ((const float *)row)[x] != value[i];
				else
					bad += abs((int)((const UINT16 *)row)[x] - (int)(value[i] * 65535)) > 1;
			}
	ID3D12Resource_Unmap(back, 0, NULL);
	result(what, bad, all);
	ID3D12GraphicsCommandList_Release(list);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12DescriptorHeap_Release(heap);
	ID3D12Resource_Release(back);
	if (again)
		ID3D12Resource_Release(again);
	ID3D12Resource_Release(dst);
	ID3D12Resource_Release(src);
	return 0;
}

// One operation a shader, two slices further than the view goes.
static const char *const bodies[] = {
	"uint w,h,d; v.GetDimensions(w,h,d); o.Store4(id.z*16,uint4(v[id],w,h,d));",
	"v[id]=500+id.z;",
	"uint a; InterlockedAdd(v[id],7,a); o.Store(id.z*16,a);",
	"uint a; InterlockedCompareExchange(v[id],507+id.z,60+id.z,a); o.Store(id.z*16,a);",
};
#define VIEW 4
#define THREADS (VIEW + 2)

static int volume(struct ctx *c, const char *what, UINT level, UINT first, UINT count)
{
	enum { SIDE = 8, DEEP = 12 };
	const D3D12_RESOURCE_FLAGS ua = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
	const D3D12_RESOURCE_STATES us = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
	D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 0, 0, 0};
	D3D12_ROOT_PARAMETER param = {.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE, .DescriptorTable = {1, &range}};
	ID3D12RootSignature *sig;
	ID3D12Resource *vol, *out[4], *back;
	ID3D12DescriptorHeap *heap[2]; // the shaders', and one a clear reads
	ID3D12PipelineState *pso[4];
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *list;
	UINT bad = 0, all = 0, *p;

	if (util_root_sig(c, &param, 1, &sig) ||
	    texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE3D, DXGI_FORMAT_R32_UINT, SIDE, DEEP, 2, ua, us, &vol) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &list))
		return 1;
	struct layout l = layout(c, vol, 1);
	const UINT64 tail = (l.size + 255) & ~255ull;
	if (util_buffer(c, &util_readback_heap, tail + 4 * 256, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back))
		return 1;
	for (UINT i = 0; i < 2; i++) {
		D3D12_DESCRIPTOR_HEAP_DESC hd = {.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, .NumDescriptors = 12,
						 .Flags = i ? 0 : D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE};
		CHECK("heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap[i]));
	}
	const UINT step = ID3D12Device_GetDescriptorHandleIncrementSize(c->dev, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
	D3D12_CPU_DESCRIPTOR_HANDLE cpu[2] = {ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap[0]),
					      ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap[1])};
	D3D12_GPU_DESCRIPTOR_HANDLE gpu = ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap[0]);
	// 0 to 7: the view with each shader's buffer. 8 and 9: both levels whole. 10: the view's second slice.
	for (UINT i = 0; i < 11; i++) {
		D3D12_UNORDERED_ACCESS_VIEW_DESC d = {.Format = DXGI_FORMAT_R32_UINT, .ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D,
						      .Texture3D = {level, first, count}};
		D3D12_UNORDERED_ACCESS_VIEW_DESC b = {.Format = DXGI_FORMAT_R32_TYPELESS, .ViewDimension = D3D12_UAV_DIMENSION_BUFFER,
						      .Buffer = {.NumElements = 64, .Flags = D3D12_BUFFER_UAV_FLAG_RAW}};
		const BOOL raw = i < 8 && (i & 1);

		if (raw && util_buffer(c, &util_default_heap, 256, ua, us, &out[i / 2]))
			return 1;
		if (i == 8 || i == 9)
			d.Texture3D.MipSlice = i - 8, d.Texture3D.FirstWSlice = 0, d.Texture3D.WSize = ~0u;
		if (i == 10)
			d.Texture3D.FirstWSlice++, d.Texture3D.WSize = 1;
		for (UINT k = 0; k < 2; k++) {
			D3D12_CPU_DESCRIPTOR_HANDLE h = {cpu[k].ptr + i * step};

			ID3D12Device_CreateUnorderedAccessView(c->dev, raw ? out[i / 2] : vol, NULL, raw ? &b : &d, h);
		}
	}
	D3D12_RESOURCE_BARRIER order = {.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV};
#define CLEAR(i, ...) do { \
		D3D12_CPU_DESCRIPTOR_HANDLE h = {cpu[1].ptr + (i) * step}; \
		D3D12_GPU_DESCRIPTOR_HANDLE g = {gpu.ptr + (i) * step}; \
		ID3D12GraphicsCommandList_ClearUnorderedAccessViewUint(list, g, h, vol, (const UINT[4]){__VA_ARGS__}, 0, NULL); \
		ID3D12GraphicsCommandList_ResourceBarrier(list, 1, &order); \
	} while (0)
	ID3D12GraphicsCommandList_SetDescriptorHeaps(list, 1, heap);
	CLEAR(8, 3);
	CLEAR(9, 4);
	CLEAR(0, 9);
	ID3D12GraphicsCommandList_SetComputeRootSignature(list, sig);
	for (UINT i = 0; i < 4; i++) {
		char text[512];
		ID3DBlob *code = NULL;

		snprintf(text, sizeof(text), "RWTexture3D<uint> v:register(u0); RWByteAddressBuffer o:register(u1);"
			 "[numthreads(1,1,1)] void main(uint3 id:SV_DispatchThreadID) { %s }", bodies[i]);
		CHECK("compile", D3DCompile(text, strlen(text), NULL, NULL, NULL, "main", "cs_5_0", 0, 0, &code, NULL));
		D3D12_COMPUTE_PIPELINE_STATE_DESC d = {
			.pRootSignature = sig, .CS = {ID3D10Blob_GetBufferPointer(code), ID3D10Blob_GetBufferSize(code)}};
		CHECK("pipeline", ID3D12Device_CreateComputePipelineState(c->dev, &d, &IID_ID3D12PipelineState, (void **)&pso[i]));
		ID3D10Blob_Release(code);
		D3D12_GPU_DESCRIPTOR_HANDLE g = {gpu.ptr + 2 * i * step};
		ID3D12GraphicsCommandList_SetPipelineState(list, pso[i]);
		ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(list, 0, g);
		ID3D12GraphicsCommandList_Dispatch(list, 1, 1, THREADS);
		ID3D12GraphicsCommandList_ResourceBarrier(list, 1, &order);
		util_transition(list, out[i], us, D3D12_RESOURCE_STATE_COPY_SOURCE);
		ID3D12GraphicsCommandList_CopyBufferRegion(list, back, tail + 256 * i, out[i], 0, 256);
	}
	CLEAR(10, 77);
	util_transition(list, vol, us, D3D12_RESOURCE_STATE_COPY_SOURCE);
	between(list, vol, back, &l, FALSE);
	if (util_run(c, list))
		return 1;
	CHECK("map", ID3D12Resource_Map(back, 0, NULL, (void **)&p));
	const UINT side = SIDE >> level;
	for (UINT z = 0; z < THREADS; z++) {
		const BOOL in = z < VIEW;
		const UINT *r[4];

		for (UINT i = 0; i < 4; i++)
			r[i] = p + (tail + 256 * i + 16 * z) / 4;
		// The old value of an atomic outside the view is not defined.
		const UINT want[] = {in ? 9 : 0, side, side, VIEW, 500 + z, 507 + z};
		const UINT got[] = {r[0][0], r[0][1], r[0][2], r[0][3], in ? r[2][0] : want[4], in ? r[3][0] : want[5]};
		static const char *const value[] = {"read", "width", "height", "slices", "old value of add",
						    "old value of compare and exchange"};
		for (UINT i = 0; i < 6; i++, all++)
			bad += wrong(value[i], level, z, 0, 0, want[i], got[i]);
	}
	for (UINT i = 0; i < 2; i++)
		for (UINT z = 0; z < DEEP >> i; z++)
			for (UINT y = 0; y < SIDE >> i; y++)
				for (UINT x = 0; x < SIDE >> i; x++, all++) {
					const UINT *row = p + (l.at[i].Offset + (UINT64)l.at[i].Footprint.RowPitch * (z * l.rows[i] + y)) / 4;
					UINT want = 3 + i;

					if (i == level && z >= first && z < first + VIEW)
						want = z == first + 1 ? 77 : x || y ? 9 : 60 + z - first;
					bad += wrong("texel at the end", i, z, y, x, want, row[x]);
				}
	ID3D12Resource_Unmap(back, 0, NULL);
	result(what, bad, all);
	for (UINT i = 0; i < 4; i++) {
		ID3D12PipelineState_Release(pso[i]);
		ID3D12Resource_Release(out[i]);
	}
	ID3D12GraphicsCommandList_Release(list);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12DescriptorHeap_Release(heap[0]);
	ID3D12DescriptorHeap_Release(heap[1]);
	ID3D12Resource_Release(back);
	ID3D12Resource_Release(vol);
	ID3D12RootSignature_Release(sig);
	return 0;
}

// When a read finds what was written, slice by slice: right after a clear, again
// once a copy has run in between, right after a shader's writes, and through a
// shader resource view. Wrong only the first time: the write was not visible yet.
// Wrong each time: the read itself goes to the wrong place.
static int reads(struct ctx *c, const char *what, UINT first, UINT count)
{
	enum { SIDE = 8, DEEP = 12, STEPS = 5 };
	static const char *const step[STEPS] = {"after the clear", "after the clear and a copy", "after a shader's writes",
						"after its writes and a copy", "shader resource view"};
	static const char *const text[3] = {
		"RWTexture3D<uint> v:register(u0); RWByteAddressBuffer o:register(u1);"
		"[numthreads(1,1,1)] void main(uint3 id:SV_DispatchThreadID) { o.Store(id.z*4,v[id]+1); }",
		"RWTexture3D<uint> v:register(u0); RWByteAddressBuffer o:register(u1);"
		"[numthreads(1,1,1)] void main(uint3 id:SV_DispatchThreadID) { v[id]=100+id.z; }",
		"Texture3D<uint> v:register(t0); RWByteAddressBuffer o:register(u1);"
		"[numthreads(1,1,1)] void main(uint3 id:SV_DispatchThreadID) { o.Store(id.z*4,v[id]+1); }"};
	const D3D12_RESOURCE_FLAGS ua = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
	const D3D12_RESOURCE_STATES us = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
	D3D12_DESCRIPTOR_RANGE range[2] = {{D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 0, 0, 0}, {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, 2}};
	D3D12_ROOT_PARAMETER param = {.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE, .DescriptorTable = {2, range}};
	const UINT slices = count == ~0u ? DEEP - first : count;
	ID3D12RootSignature *sig;
	ID3D12Resource *vol, *out[STEPS], *back;
	ID3D12DescriptorHeap *heap[2];
	ID3D12PipelineState *pso[3];
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *list;
	UINT bad = 0, all = 0, *p;

	if (util_root_sig(c, &param, 1, &sig) || util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &list) ||
	    texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE3D, DXGI_FORMAT_R32_UINT, SIDE, DEEP, 1, ua, us, &vol) ||
	    util_buffer(c, &util_readback_heap, 256 * STEPS, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back))
		return 1;
	for (UINT i = 0; i < 2; i++) {
		D3D12_DESCRIPTOR_HEAP_DESC hd = {.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, .NumDescriptors = 3 * STEPS,
						 .Flags = i ? 0 : D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE};
		CHECK("heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap[i]));
	}
	for (UINT i = 0; i < 3; i++) {
		ID3DBlob *code = NULL;

		CHECK("compile", D3DCompile(text[i], strlen(text[i]), NULL, NULL, NULL, "main", "cs_5_0", 0, 0, &code, NULL));
		D3D12_COMPUTE_PIPELINE_STATE_DESC d = {
			.pRootSignature = sig, .CS = {ID3D10Blob_GetBufferPointer(code), ID3D10Blob_GetBufferSize(code)}};
		CHECK("pipeline", ID3D12Device_CreateComputePipelineState(c->dev, &d, &IID_ID3D12PipelineState, (void **)&pso[i]));
		ID3D10Blob_Release(code);
	}
	const UINT size = ID3D12Device_GetDescriptorHandleIncrementSize(c->dev, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
	const D3D12_CPU_DESCRIPTOR_HANDLE cpu[2] = {ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap[0]),
						    ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap[1])};
	const D3D12_GPU_DESCRIPTOR_HANDLE gpu = ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap[0]);
	for (UINT i = 0; i < STEPS; i++) {
		D3D12_UNORDERED_ACCESS_VIEW_DESC v = {.Format = DXGI_FORMAT_R32_UINT, .ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D,
						      .Texture3D = {0, first, count}};
		D3D12_UNORDERED_ACCESS_VIEW_DESC b = {.Format = DXGI_FORMAT_R32_TYPELESS, .ViewDimension = D3D12_UAV_DIMENSION_BUFFER,
						      .Buffer = {.NumElements = 64, .Flags = D3D12_BUFFER_UAV_FLAG_RAW}};
		D3D12_SHADER_RESOURCE_VIEW_DESC s = {.Format = DXGI_FORMAT_R32_UINT, .ViewDimension = D3D12_SRV_DIMENSION_TEXTURE3D,
						     .Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
						     .Texture3D = {.MipLevels = 1}};

		if (util_buffer(c, &util_default_heap, 256, ua, us, &out[i]))
			return 1;
		for (UINT k = 0; k < 2; k++) {
			const D3D12_CPU_DESCRIPTOR_HANDLE h[3] = {
				{cpu[k].ptr + 3 * i * size}, {cpu[k].ptr + (3 * i + 1) * size}, {cpu[k].ptr + (3 * i + 2) * size}};

			ID3D12Device_CreateUnorderedAccessView(c->dev, vol, NULL, &v, h[0]);
			ID3D12Device_CreateUnorderedAccessView(c->dev, out[i], NULL, &b, h[1]);
			ID3D12Device_CreateShaderResourceView(c->dev, vol, &s, h[2]);
		}
	}
	D3D12_RESOURCE_BARRIER order = {.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV};
	ID3D12GraphicsCommandList_SetDescriptorHeaps(list, 1, heap);
	ID3D12GraphicsCommandList_SetComputeRootSignature(list, sig);
	ID3D12GraphicsCommandList_ClearUnorderedAccessViewUint(list, gpu, cpu[1], vol, (const UINT[4]){9}, 0, NULL);
	for (UINT i = 0; i < STEPS; i++) {
		const D3D12_GPU_DESCRIPTOR_HANDLE g = {gpu.ptr + 3 * i * size};

		ID3D12GraphicsCommandList_ResourceBarrier(list, 1, &order);
		ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(list, 0, g);
		if (i == 2) {
			ID3D12GraphicsCommandList_SetPipelineState(list, pso[1]);
			ID3D12GraphicsCommandList_Dispatch(list, 1, 1, slices);
			ID3D12GraphicsCommandList_ResourceBarrier(list, 1, &order);
		}
		if (i == 4)
			util_transition(list, vol, us, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
		ID3D12GraphicsCommandList_SetPipelineState(list, pso[i == 4 ? 2 : 0]);
		// A shader resource view shows the volume from its first slice on.
		ID3D12GraphicsCommandList_Dispatch(list, 1, 1, i == 4 ? first + slices : slices);
		util_transition(list, out[i], us, D3D12_RESOURCE_STATE_COPY_SOURCE);
		ID3D12GraphicsCommandList_CopyBufferRegion(list, back, 256 * i, out[i], 0, 256);
	}
	if (util_run(c, list))
		return 1;
	CHECK("map", ID3D12Resource_Map(back, 0, NULL, (void **)&p));
	// One more than the texel, so that 0 is a group that wrote nothing.
	for (UINT i = 0; i < STEPS; i++)
		for (UINT z = 0; z < slices; z++, all++)
			bad += wrong(step[i], 0, z, 0, 0, i < 2 ? 10 : 101 + z, p[64 * i + z + (i == 4 ? first : 0)]);
	ID3D12Resource_Unmap(back, 0, NULL);
	result(what, bad, all);
	for (UINT i = 0; i < STEPS; i++)
		ID3D12Resource_Release(out[i]);
	for (UINT i = 0; i < 3; i++)
		ID3D12PipelineState_Release(pso[i]);
	ID3D12GraphicsCommandList_Release(list);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12DescriptorHeap_Release(heap[0]);
	ID3D12DescriptorHeap_Release(heap[1]);
	ID3D12Resource_Release(back);
	ID3D12Resource_Release(vol);
	ID3D12RootSignature_Release(sig);
	return 0;
}

int main(int argc, char **argv)
{
	const D3D12_RESOURCE_DIMENSION flat = D3D12_RESOURCE_DIMENSION_TEXTURE2D, deep = D3D12_RESOURCE_DIMENSION_TEXTURE3D;
	const DXGI_FORMAT rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
	struct ctx c;

	if (argc != 2 || util_open(argv[1], D3D_FEATURE_LEVEL_11_0, &c))
		return 1;
	if (copy(&c, "one slice, 5 levels", flat, rgba, rgba, 64, 1, 5) ||
	    copy(&c, "5 slices, 4 levels", flat, rgba, rgba, 64, 5, 4) ||
	    copy(&c, "a cube, 6 levels", flat, rgba, rgba, 32, 6, 6) ||
	    copy(&c, "a volume, 4 levels", deep, rgba, rgba, 16, 12, 4) ||
	    copy(&c, "BC1, 3 slices, 5 levels", flat, DXGI_FORMAT_BC1_UNORM, DXGI_FORMAT_BC1_UNORM, 64, 3, 5) ||
	    copy(&c, "R32_UINT to R32_FLOAT, 3 slices", flat, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32_FLOAT, 32, 3, 3) ||
	    copy(&c, "RGBA8 to its sRGB form, a volume", deep, rgba, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, 16, 8, 3) ||
	    depth(&c, "depth of 32 bits to colour, 3 slices", DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_D32_FLOAT, 4, FALSE, FALSE) ||
	    depth(&c, "depth of 32 bits to colour and back", DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_D32_FLOAT, 4, FALSE, TRUE) ||
	    depth(&c, "depth of 16 bits to colour, 3 slices", DXGI_FORMAT_R16_TYPELESS, DXGI_FORMAT_D16_UNORM, 2, FALSE, FALSE) ||
	    depth(&c, "depth with stencil, 3 slices", DXGI_FORMAT_R32G8X24_TYPELESS, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, 4, TRUE, FALSE) ||
	    volume(&c, "slices 0 to 3 of a volume", 0, 0, VIEW) || volume(&c, "slices 5 to 8 of a volume", 0, 5, VIEW) ||
	    volume(&c, "slice 2 to the end of level 1", 1, 2, ~0u) ||
	    reads(&c, "reads of a whole volume", 0, ~0u) || reads(&c, "reads of its slices 5 to 8", 5, 4)) {
		puts("slices: FAIL, a step did not run");
		return 1;
	}
	printf("slices: %s\n", failed ? "FAIL" : "PASS");
	return failed != 0;
}
