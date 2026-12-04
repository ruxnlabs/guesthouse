// SPDX-License-Identifier: MIT
//
// d3d12sm6: shader model 6.0 (DXIL, compiled by DXC: sm6/) on a feature
// level 12_0 device.
//   1. the triangle of d3d12tri, its pixels read back and counted;
//   2. a compute dispatch that writes each thread's number;
//   3. a compute dispatch with wave operations: lane count and active lanes;
//   4. the same dispatch as 2 into a reserved (tiled) buffer with its first
//      tile mapped to a heap (the driver backs reserved resources fully);
//   5. with shader model 6.6 reported: dispatch 2 built for 6.6 (its
//      resource handles), and the same through ResourceDescriptorHeap[0]
//      with a directly indexed heap;
//   6. 64-bit atomics: InterlockedMax from 256 threads on a 64-bit typed UAV
//      (R32G32_UINT), and InterlockedAdd64 with result on a buffer. Run
//      under "system" only when the runtime reports them (it refuses such
//      shaders otherwise); with RUXN_TEXTURE_ATOMIC=1 for the texture.
//
//   d3d12sm6 system   Windows' d3d12.dll on ruxnwddm's adapter (the driver)
//   d3d12sm6 dxmt     ruxnd3d12[_32].dll from this folder (DXMT alone)

#include "d3d12sm6.h"

#define W 256
#define H 256
#define TILE_BYTES 65536

BOOL sm6_dxmt_mode;

// A root signature with these parameters, or (params NULL) none and the
// flags, as version 1.1 so the heap-indexing flags are allowed.
int sm6_root_sig(struct ctx *c, const D3D12_ROOT_PARAMETER *params, UINT count,
		 D3D12_ROOT_SIGNATURE_FLAGS flags, ID3D12RootSignature **out)
{
	D3D12_VERSIONED_ROOT_SIGNATURE_DESC desc;
	ID3DBlob *blob = NULL, *err = NULL;

	memset(&desc, 0, sizeof(desc));
	if (params) {
		desc.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
		desc.Desc_1_0.NumParameters = count;
		desc.Desc_1_0.pParameters = params;
		desc.Desc_1_0.Flags = flags;
	} else {
		desc.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
		desc.Desc_1_1.Flags = flags;
	}
	CHECK("SerializeRootSignature", util_serialize_rs(&desc, &blob, &err));
	CHECK("CreateRootSignature",
	      ID3D12Device_CreateRootSignature(c->dev, 0, ID3D10Blob_GetBufferPointer(blob),
					       ID3D10Blob_GetBufferSize(blob), &IID_ID3D12RootSignature,
					       (void **)out));
	ID3D10Blob_Release(blob);
	if (err)
		ID3D10Blob_Release(err);
	return 0;
}

static int test_triangle(struct ctx *c)
{
	D3D12_DESCRIPTOR_HEAP_DESC rtv_hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;
	D3D12_RESOURCE_DESC rd;
	D3D12_TEXTURE_COPY_LOCATION src, dst;
	D3D12_VIEWPORT vp = { 0, 0, W, H, 0, 1 };
	D3D12_RECT scissor = { 0, 0, W, H };
	const float clear[4] = { 0.25f, 0.25f, 0.25f, 1.0f };
	const UINT pitch = W * 4;	// already a multiple of 256
	ID3D12DescriptorHeap *rtv_heap;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12Resource *rt, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	const UCHAR *px, *centre;
	ULONG lit = 0, cleared = 0, i;

	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &rtv_hd, &IID_ID3D12DescriptorHeap, (void **)&rtv_heap));
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(rtv_heap);
	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = W;
	rd.Height = H;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
	rd.SampleDesc.Count = 1;
	rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
	CHECK("RT", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
							 D3D12_RESOURCE_STATE_RENDER_TARGET, NULL,
							 &IID_ID3D12Resource, (void **)&rt));
	ID3D12Device_CreateRenderTargetView(c->dev, rt, NULL, rtv);
	util_buffer_desc(&rd, (UINT64)pitch * H, D3D12_RESOURCE_FLAG_NONE);
	CHECK("readback", ID3D12Device_CreateCommittedResource(c->dev, &util_readback_heap, D3D12_HEAP_FLAG_NONE, &rd,
							       D3D12_RESOURCE_STATE_COPY_DEST, NULL,
							       &IID_ID3D12Resource, (void **)&rb));
	if (sm6_root_sig(c, NULL, 0, D3D12_ROOT_SIGNATURE_FLAG_NONE, &rs))
		return 1;

	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.VS.pShaderBytecode = sm6_vs;
	pd.VS.BytecodeLength = sizeof(sm6_vs);
	pd.PS.pShaderBytecode = sm6_ps;
	pd.PS.BytecodeLength = sizeof(sm6_ps);
	pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	pd.SampleMask = UINT_MAX;
	pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	pd.NumRenderTargets = 1;
	pd.RTVFormats[0] = DXGI_FORMAT_B8G8R8A8_UNORM;
	pd.SampleDesc.Count = 1;
	CHECK("graphics PSO (DXIL)", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));

	CHECK("allocator", ID3D12Device_CreateCommandAllocator(c->dev, D3D12_COMMAND_LIST_TYPE_DIRECT, &IID_ID3D12CommandAllocator, (void **)&alloc));
	CHECK("list", ID3D12Device_CreateCommandList(c->dev, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, &IID_ID3D12GraphicsCommandList, (void **)&cl));
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &scissor);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, clear, 0, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, 0, 0);
	util_transition(cl, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
	memset(&src, 0, sizeof(src));
	src.pResource = rt;
	src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	memset(&dst, 0, sizeof(dst));
	dst.pResource = rb;
	dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst.PlacedFootprint.Footprint.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
	dst.PlacedFootprint.Footprint.Width = W;
	dst.PlacedFootprint.Footprint.Height = H;
	dst.PlacedFootprint.Footprint.Depth = 1;
	dst.PlacedFootprint.Footprint.RowPitch = pitch;
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	if (util_run(c, cl))
		return 1;

	CHECK("map readback", ID3D12Resource_Map(rb, 0, NULL, (void **)&px));
	for (i = 0; i < W * H; i++) {
		if (px[4 * i] == 0x40 && px[4 * i + 1] == 0x40 && px[4 * i + 2] == 0x40)
			cleared++;
		else
			lit++;
	}
	centre = px + (H / 2) * pitch + (W / 2) * 4;
	printf("triangle (DXIL): %lu lit, %lu clear; centre BGRA %u %u %u %u\n", lit, cleared,
	       centre[0], centre[1], centre[2], centre[3]);
	ID3D12Resource_Unmap(rb, 0, NULL);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12PipelineState_Release(pso);
	ID3D12RootSignature_Release(rs);
	ID3D12Resource_Release(rb);
	ID3D12Resource_Release(rt);
	ID3D12DescriptorHeap_Release(rtv_heap);
	return lit > 0 && cleared > 0 ? 0 : 1;
}

// Runs a compute shader over u0 = target (raw, WORDS words) and copies
// target into words[]. With heap_indexed the shader finds target as
// descriptor 0 of the heap itself, and the root signature has no tables.
int run_compute(struct ctx *c, const void *code, SIZE_T bytes, ID3D12Resource *target, UINT *words,
		       BOOL heap_indexed)
{
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 0, 0 };
	D3D12_ROOT_PARAMETER param;
	D3D12_COMPUTE_PIPELINE_STATE_DESC pd;
	D3D12_UNORDERED_ACCESS_VIEW_DESC uav;
	D3D12_RESOURCE_DESC rd;
	ID3D12DescriptorHeap *heap;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12Resource *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	const UINT *mapped;

	CHECK("UAV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	memset(&uav, 0, sizeof(uav));
	uav.Format = DXGI_FORMAT_R32_TYPELESS;
	uav.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
	uav.Buffer.NumElements = WORDS;
	uav.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
	ID3D12Device_CreateUnorderedAccessView(c->dev, target, NULL, &uav,
					       ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap));
	util_buffer_desc(&rd, WORDS * 4, D3D12_RESOURCE_FLAG_NONE);
	CHECK("readback", ID3D12Device_CreateCommittedResource(c->dev, &util_readback_heap, D3D12_HEAP_FLAG_NONE, &rd,
							       D3D12_RESOURCE_STATE_COPY_DEST, NULL,
							       &IID_ID3D12Resource, (void **)&rb));
	memset(&param, 0, sizeof(param));
	param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
	param.DescriptorTable.NumDescriptorRanges = 1;
	param.DescriptorTable.pDescriptorRanges = &range;
	if (heap_indexed ? sm6_root_sig(c, NULL, 0, D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED, &rs)
			 : sm6_root_sig(c, &param, 1, D3D12_ROOT_SIGNATURE_FLAG_NONE, &rs))
		return 1;
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.CS.pShaderBytecode = code;
	pd.CS.BytecodeLength = bytes;
	CHECK("compute PSO (DXIL)", ID3D12Device_CreateComputePipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));
	CHECK("allocator", ID3D12Device_CreateCommandAllocator(c->dev, D3D12_COMMAND_LIST_TYPE_DIRECT, &IID_ID3D12CommandAllocator, (void **)&alloc));
	CHECK("list", ID3D12Device_CreateCommandList(c->dev, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, &IID_ID3D12GraphicsCommandList, (void **)&cl));
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, 1, &heap);
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, rs);
	if (!heap_indexed)
		ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(cl, 0, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap));
	ID3D12GraphicsCommandList_Dispatch(cl, GROUPS, 1, 1);
	util_transition(cl, target, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, target, 0, WORDS * 4);
	util_transition(cl, target, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
	if (util_run(c, cl))
		return 1;
	CHECK("map readback", ID3D12Resource_Map(rb, 0, NULL, (void **)&mapped));
	memcpy(words, mapped, WORDS * 4);
	ID3D12Resource_Unmap(rb, 0, NULL);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12PipelineState_Release(pso);
	ID3D12RootSignature_Release(rs);
	ID3D12Resource_Release(rb);
	ID3D12DescriptorHeap_Release(heap);
	return 0;
}

int count_wrong_index(const UINT *words)
{
	int i, wrong = 0;

	for (i = 0; i < WORDS; i++)
		wrong += words[i] != (UINT)i;
	return wrong;
}

static int test_compute(struct ctx *c, ID3D12Resource *buf)
{
	UINT words[WORDS];
	int wrong;

	if (run_compute(c, sm6_cs_index, sizeof(sm6_cs_index), buf, words, FALSE))
		return 1;
	wrong = count_wrong_index(words);
	printf("compute (DXIL): %d of %d words wrong\n", wrong, WORDS);
	return wrong != 0;
}

static int test_wave(struct ctx *c, ID3D12Resource *buf)
{
	UINT words[WORDS], lanes = 0;
	int i, wrong = 0;

	if (run_compute(c, sm6_cs_wave, sizeof(sm6_cs_wave), buf, words, FALSE))
		return 1;
	lanes = words[0] & 0xffff;
	for (i = 0; i < WORDS; i++)
		wrong += (words[i] & 0xffff) != lanes || (words[i] >> 16) != lanes;
	printf("waves (DXIL): lane count %u, %d of %d words disagree\n", lanes, wrong, WORDS);
	return wrong != 0 || lanes == 0;
}

// Slots handed out through wave operations (cs_alloc): the counter must be
// the number of threads that took one, and the slots below it hold each
// taker's mark exactly once.
static int test_alloc(struct ctx *c)
{
	static UCHAR seen[2 * 1000 + WORDS + 1];
	D3D12_RESOURCE_DESC rd;
	ID3D12Resource *buf;
	UINT words[WORDS], want = 0, twice = 0, strange = 0, empty = 0, i, round;

	util_buffer_desc(&rd, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
	CHECK("alloc buffer", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
								   D3D12_RESOURCE_STATE_UNORDERED_ACCESS, NULL,
								   &IID_ID3D12Resource, (void **)&buf));
	if (run_compute(c, sm6_cs_alloc, sizeof(sm6_cs_alloc), buf, words, FALSE)) {
		ID3D12Resource_Release(buf);
		return 1;
	}
	ID3D12Resource_Release(buf);
	memset(seen, 0, sizeof(seen));
	for (round = 0; round < 2; round++)
		for (i = 0; i < WORDS; i++)
			if (((i >> round) & 3) == 1) {
				seen[1 + i + 1000 * round] = 1;	// wanted
				want++;
			}
	for (i = 0; i < 255; i++) {
		UINT mark = words[i];

		if (!mark)
			empty += i < want;
		else if (mark >= sizeof(seen) || !seen[mark])
			strange++;
		else if (seen[mark]++ > 1)
			twice++;
	}
	printf("wave slots (DXIL): counter %u (want %u); of the first %u slots %u empty; %u marks twice, %u marks of no "
	       "thread\n", words[255], want, want, empty, twice, strange);
	return words[255] != want || empty || twice || strange;
}

// The same with a count of slots for each thread (cs_alloc_sum): 64 threads
// only, so that the slots fit the buffer; every taker's mark must be there
// as often as it took, and the counter must be their sum.
static int test_alloc_sum(struct ctx *c)
{
	D3D12_RESOURCE_DESC rd;
	ID3D12Resource *buf;
	UINT words[WORDS], found[WORDS + 1], want = 0, wrong = 0, strange = 0, i;

	util_buffer_desc(&rd, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
	CHECK("alloc buffer", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
								   D3D12_RESOURCE_STATE_UNORDERED_ACCESS, NULL,
								   &IID_ID3D12Resource, (void **)&buf));
	if (run_compute(c, sm6_cs_alloc_sum, sizeof(sm6_cs_alloc_sum), buf, words, FALSE)) {
		ID3D12Resource_Release(buf);
		return 1;
	}
	ID3D12Resource_Release(buf);
	memset(found, 0, sizeof(found));
	for (i = 0; i < 255; i++) {
		if (words[i] > WORDS)
			strange++;
		else
			found[words[i]]++;
	}
	// 256 threads would take about 384 slots; the shader stores only below
	// 255, so the marks are counted for the slots that exist and the
	// counter for all.
	for (i = 0; i < WORDS; i++)
		if ((i & 3) != 2)
			want += 1 + i % 3;
	for (i = 0; i < WORDS; i++)
		wrong += found[1 + i] > ((i & 3) != 2 ? 1 + i % 3 : 0);
	printf("wave slots by sum (DXIL): counter %u (want %u); %u threads with more marks than they took, %u marks of no "
	       "thread, %u of the first 255 slots empty\n", words[255], want, wrong, strange, found[0]);
	return words[255] != want || wrong || strange || found[0];
}

// A reserved buffer of two tiles, the first mapped to a heap's first tile.
static int test_reserved(struct ctx *c)
{
	D3D12_HEAP_DESC hd;
	D3D12_RESOURCE_DESC rd;
	D3D12_TILED_RESOURCE_COORDINATE start = { 0, 0, 0, 0 };
	D3D12_TILE_REGION_SIZE size = { 1, FALSE, 0, 0, 0 };
	D3D12_TILE_RANGE_FLAGS flags = D3D12_TILE_RANGE_FLAG_NONE;
	UINT offset = 0, tiles = 1, total = 0, words[WORDS];
	ID3D12Heap *heap;
	ID3D12Resource *buf;
	int wrong;

	util_buffer_desc(&rd, 2 * TILE_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
	CHECK("CreateReservedResource", ID3D12Device_CreateReservedResource(c->dev, &rd, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
									  NULL, &IID_ID3D12Resource, (void **)&buf));
	ID3D12Device_GetResourceTiling(c->dev, buf, &total, NULL, NULL, NULL, 0, NULL);
	memset(&hd, 0, sizeof(hd));
	hd.SizeInBytes = TILE_BYTES;
	hd.Properties = util_default_heap;
	hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
	CHECK("CreateHeap", ID3D12Device_CreateHeap(c->dev, &hd, &IID_ID3D12Heap, (void **)&heap));
	ID3D12CommandQueue_UpdateTileMappings(c->queue, buf, 1, &start, &size, heap, 1, &flags, &offset, &tiles,
					      D3D12_TILE_MAPPING_FLAG_NONE);
	if (run_compute(c, sm6_cs_index, sizeof(sm6_cs_index), buf, words, FALSE))
		return 1;
	wrong = count_wrong_index(words);
	printf("reserved buffer: %u tiles, %d of %d words wrong\n", total, wrong, WORDS);
	ID3D12Resource_Release(buf);
	ID3D12Heap_Release(heap);
	return wrong != 0 || total != 2;
}

int main(int argc, char **argv)
{
	D3D12_RESOURCE_DESC rd;
	ID3D12Resource *buf;
	struct ctx c;
	int failed = 0;

	if (argc < 2 || (strcmp(argv[1], "system") && strcmp(argv[1], "dxmt"))) {
		printf("usage: d3d12sm6 system|dxmt\n");
		return 2;
	}
	sm6_dxmt_mode = !strcmp(argv[1], "dxmt");
	if (util_open(argv[1], D3D_FEATURE_LEVEL_12_0, &c))
		return 1;
	util_buffer_desc(&rd, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
	CHECK("UAV buffer", ID3D12Device_CreateCommittedResource(c.dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
								 D3D12_RESOURCE_STATE_UNORDERED_ACCESS, NULL,
								 &IID_ID3D12Resource, (void **)&buf));

	failed += test_triangle(&c);
	failed += test_compute(&c, buf);
	failed += test_wave(&c, buf);
	failed += test_alloc(&c);
	failed += test_alloc_sum(&c);
	failed += test_reserved(&c);
	failed += test_sm66(&c, buf);
	failed += test_atomic64(&c);

	ID3D12Resource_Release(buf);
	CloseHandle(c.event);
	ID3D12Fence_Release(c.fence);
	ID3D12CommandQueue_Release(c.queue);
	ID3D12Device_Release(c.dev);
	printf("d3d12sm6: %d of 8 tests failed\n", failed);
	return failed ? 1 : 0;
}
