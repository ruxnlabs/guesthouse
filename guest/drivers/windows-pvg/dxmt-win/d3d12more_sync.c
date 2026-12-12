// SPDX-License-Identifier: MIT
//
// d3d12more's queries, immediate writes, MSAA resolves and queues (see
// d3d12more.c for the program).

#include <stdlib.h>
#include "d3d12more.h"
#include "triangle_dxbc.h"

#define MSAA_SIZE 64

// Exercise the timestamp-only path before creating a fixed-answer heap.
// The subrange spans two full batches of CPU timestamps and a tail.
static int timestamp_range(struct ctx *c)
{
	enum { first = 3, count = 65 };
	D3D12_QUERY_HEAP_DESC desc = { D3D12_QUERY_HEAP_TYPE_TIMESTAMP, first + count, 0 };
	ID3D12QueryHeap *ts;
	ID3D12Resource *seed, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	UINT64 values[count + 2] = { 0 };
	UINT i, wrong = 0;
	void *p;

	values[0] = 0x13572468abcdef01ull;
	values[count + 1] = 0xfedcba9876543210ull;
	CHECK("range heap", ID3D12Device_CreateQueryHeap(c->dev, &desc, &IID_ID3D12QueryHeap, (void **)&ts));
	if (upload(c, values, sizeof(values), &seed) ||
	    util_buffer(c, &util_readback_heap, sizeof(values), D3D12_RESOURCE_FLAG_NONE,
			D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, seed, 0, sizeof(values));
	for (i = 0; i < count; i++)
		ID3D12GraphicsCommandList_EndQuery(cl, ts, D3D12_QUERY_TYPE_TIMESTAMP, first + i);
	ID3D12GraphicsCommandList_ResolveQueryData(cl, ts, D3D12_QUERY_TYPE_TIMESTAMP, first, count, rb, sizeof(UINT64));
	if (util_run(c, cl))
		return 1;
	CHECK("range map", ID3D12Resource_Map(rb, 0, NULL, &p));
	memcpy(values, p, sizeof(values));
	ID3D12Resource_Unmap(rb, 0, NULL);
	wrong += values[0] != 0x13572468abcdef01ull;
	wrong += values[count + 1] != 0xfedcba9876543210ull;
	for (i = 1; i <= count; i++)
		wrong += !values[i] || (i > 1 && values[i] < values[i - 1]);
	printf("timestamp range: %u wrong among %u timestamps and two guards\n", wrong, (UINT)count);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12Resource_Release(rb);
	ID3D12Resource_Release(seed);
	ID3D12QueryHeap_Release(ts);
	return wrong != 0;
}

// Occlusion and timestamp queries with nothing drawn between Begin and End:
// occlusion counts 0 when counted (RUXNUMD_OCCLUSION=real), else the
// stand-in's "visible" (non-zero, binary 1); timestamps are increasing,
// non-zero values.
int test_queries(struct ctx *c)
{
	D3D12_QUERY_HEAP_DESC occ_desc = { D3D12_QUERY_HEAP_TYPE_OCCLUSION, 2, 0 };
	D3D12_QUERY_HEAP_DESC ts_desc = { D3D12_QUERY_HEAP_TYPE_TIMESTAMP, 2, 0 };
	ID3D12QueryHeap *occ, *ts;
	ID3D12Resource *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	UINT64 values[4];
	void *p;

	if (timestamp_range(c))
		return 1;
	CHECK("occlusion heap", ID3D12Device_CreateQueryHeap(c->dev, &occ_desc, &IID_ID3D12QueryHeap, (void **)&occ));
	CHECK("timestamp heap", ID3D12Device_CreateQueryHeap(c->dev, &ts_desc, &IID_ID3D12QueryHeap, (void **)&ts));
	if (util_buffer(c, &util_readback_heap, sizeof(values), D3D12_RESOURCE_FLAG_NONE,
			D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	ID3D12GraphicsCommandList_BeginQuery(cl, occ, D3D12_QUERY_TYPE_OCCLUSION, 0);
	ID3D12GraphicsCommandList_EndQuery(cl, occ, D3D12_QUERY_TYPE_OCCLUSION, 0);
	ID3D12GraphicsCommandList_BeginQuery(cl, occ, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 1);
	ID3D12GraphicsCommandList_EndQuery(cl, occ, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 1);
	ID3D12GraphicsCommandList_EndQuery(cl, ts, D3D12_QUERY_TYPE_TIMESTAMP, 0);
	ID3D12GraphicsCommandList_EndQuery(cl, ts, D3D12_QUERY_TYPE_TIMESTAMP, 1);
	ID3D12GraphicsCommandList_ResolveQueryData(cl, occ, D3D12_QUERY_TYPE_OCCLUSION, 0, 1, rb, 0);
	ID3D12GraphicsCommandList_ResolveQueryData(cl, occ, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 1, 1, rb, 8);
	ID3D12GraphicsCommandList_ResolveQueryData(cl, ts, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, rb, 16);
	if (util_run(c, cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, &p));
	memcpy(values, p, sizeof(values));
	ID3D12Resource_Unmap(rb, 0, NULL);
	printf("queries: occlusion %llu, binary %llu, timestamps %llu %llu\n", (unsigned long long)values[0],
	       (unsigned long long)values[1], (unsigned long long)values[2], (unsigned long long)values[3]);
	if (util_occlusion_counted())
		return values[0] != 0 || values[1] != 0 || values[2] == 0 || values[3] < values[2];
	return values[0] == 0 || values[1] != 1 || values[2] == 0 || values[3] < values[2];
}

// Two values written by WriteBufferImmediate, read back.
int test_immediate(struct ctx *c)
{
	static const UINT expect[2] = { 0xCAFEF00Du, 0x12345678u };
	D3D12_WRITEBUFFERIMMEDIATE_PARAMETER params[2];
	ID3D12Resource *buf, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	ID3D12GraphicsCommandList2 *cl2;
	UINT words[2];

	if (util_buffer(c, &util_default_heap, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &buf) ||
	    util_buffer(c, &util_readback_heap, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	CHECK("ID3D12GraphicsCommandList2", ID3D12GraphicsCommandList_QueryInterface(cl, &IID_ID3D12GraphicsCommandList2, (void **)&cl2));
	params[0].Dest = ID3D12Resource_GetGPUVirtualAddress(buf);
	params[0].Value = expect[0];
	params[1].Dest = params[0].Dest + 4;
	params[1].Value = expect[1];
	ID3D12GraphicsCommandList2_WriteBufferImmediate(cl2, 2, params, NULL);
	ID3D12GraphicsCommandList2_Release(cl2);
	util_transition(cl, buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, buf, 0, 8);
	if (util_run(c, cl) || read_words(rb, words, 2))
		return 1;
	printf("WriteBufferImmediate: %08x %08x\n", words[0], words[1]);
	return words[0] != expect[0] || words[1] != expect[1];
}

static int texture(struct ctx *c, UINT samples, D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state,
		   ID3D12Resource **out)
{
	D3D12_RESOURCE_DESC rd;

	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = MSAA_SIZE;
	rd.Height = MSAA_SIZE;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	rd.SampleDesc.Count = samples;
	rd.Flags = flags;
	CHECK("texture", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
							      state, NULL, &IID_ID3D12Resource, (void **)out));
	return 0;
}

static void copy_to_buffer(ID3D12GraphicsCommandList *cl, ID3D12Resource *tex, ID3D12Resource *rb)
{
	D3D12_TEXTURE_COPY_LOCATION src, dst;

	memset(&src, 0, sizeof(src));
	src.pResource = tex;
	src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	memset(&dst, 0, sizeof(dst));
	dst.pResource = rb;
	dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst.PlacedFootprint.Footprint.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	dst.PlacedFootprint.Footprint.Width = MSAA_SIZE;
	dst.PlacedFootprint.Footprint.Height = MSAA_SIZE;
	dst.PlacedFootprint.Footprint.Depth = 1;
	dst.PlacedFootprint.Footprint.RowPitch = MSAA_SIZE * 4;
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
}

// A 4x target cleared red, resolved whole with ResolveSubresource and with
// ResolveSubresourceRegion; the middle texel of each result must be red.
int test_resolve(struct ctx *c)
{
	D3D12_DESCRIPTOR_HEAP_DESC rtv_hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	const float red[4] = { 1.0f, 0.0f, 0.0f, 1.0f };
	ID3D12DescriptorHeap *rtv_heap;
	ID3D12Resource *msaa, *one, *two, *rb1, *rb2;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	ID3D12GraphicsCommandList1 *cl1;
	D3D12_FEATURE_DATA_D3D12_OPTIONS2 o2;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	UINT a[MSAA_SIZE * MSAA_SIZE], b[MSAA_SIZE * MSAA_SIZE], mid = (MSAA_SIZE / 2) * MSAA_SIZE + MSAA_SIZE / 2;

	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &rtv_hd, &IID_ID3D12DescriptorHeap, (void **)&rtv_heap));
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(rtv_heap);
	if (texture(c, 4, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET, &msaa) ||
	    texture(c, 1, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_RESOLVE_DEST, &one) ||
	    texture(c, 1, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_RESOLVE_DEST, &two) ||
	    util_buffer(c, &util_readback_heap, sizeof(a), D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb1) ||
	    util_buffer(c, &util_readback_heap, sizeof(b), D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb2) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	ID3D12Device_CreateRenderTargetView(c->dev, msaa, NULL, rtv);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, red, 0, NULL);
	util_transition(cl, msaa, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_RESOLVE_SOURCE);
	ID3D12GraphicsCommandList_ResolveSubresource(cl, one, 0, msaa, 0, DXGI_FORMAT_R8G8B8A8_UNORM);
	// The runtime takes ResolveSubresourceRegion only with programmable
	// sample positions (a list using it without them fails to close);
	// without them the second target gets the plain resolve as well.
	memset(&o2, 0, sizeof(o2));
	ID3D12Device_CheckFeatureSupport(c->dev, D3D12_FEATURE_D3D12_OPTIONS2, &o2, sizeof(o2));
	if (o2.ProgrammableSamplePositionsTier) {
		CHECK("ID3D12GraphicsCommandList1",
		      ID3D12GraphicsCommandList_QueryInterface(cl, &IID_ID3D12GraphicsCommandList1, (void **)&cl1));
		ID3D12GraphicsCommandList1_ResolveSubresourceRegion(cl1, two, 0, 0, 0, msaa, 0, NULL,
								    DXGI_FORMAT_R8G8B8A8_UNORM,
								    D3D12_RESOLVE_MODE_AVERAGE);
		ID3D12GraphicsCommandList1_Release(cl1);
	} else {
		ID3D12GraphicsCommandList_ResolveSubresource(cl, two, 0, msaa, 0, DXGI_FORMAT_R8G8B8A8_UNORM);
	}
	util_transition(cl, one, D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	util_transition(cl, two, D3D12_RESOURCE_STATE_RESOLVE_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	copy_to_buffer(cl, one, rb1);
	copy_to_buffer(cl, two, rb2);
	if (util_run(c, cl) || read_words(rb1, a, MSAA_SIZE * MSAA_SIZE) || read_words(rb2, b, MSAA_SIZE * MSAA_SIZE))
		return 1;
	printf("resolve: ResolveSubresource %08x, %s %08x (want ff0000ff)\n", a[mid],
	       o2.ProgrammableSamplePositionsTier ? "ResolveSubresourceRegion" : "ResolveSubresource again", b[mid]);
	return a[mid] != 0xff0000ffu || b[mid] != 0xff0000ffu;
}

// A placed buffer on a default heap, written by a compute queue; a copy
// queue waits on the compute queue's fence and copies it into a placed
// buffer on a readback heap; the CPU waits on the copy queue's fence.
int test_queues(struct ctx *c)
{
	D3D12_COMMAND_QUEUE_DESC cqd = { D3D12_COMMAND_LIST_TYPE_COMPUTE, 0, 0, 0 };
	D3D12_COMMAND_QUEUE_DESC xqd = { D3D12_COMMAND_LIST_TYPE_COPY, 0, 0, 0 };
	D3D12_HEAP_DESC hd;
	D3D12_RESOURCE_DESC rd;
	ID3D12CommandQueue *cq, *xq;
	ID3D12Fence *f;
	ID3D12Heap *def_heap, *rb_heap;
	ID3D12Resource *buf, *rb;
	ID3D12CommandAllocator *ca, *xa;
	ID3D12GraphicsCommandList *ccl, *xcl;
	ID3D12DescriptorHeap *heap;
	ID3D12PipelineState *pso;
	ID3D12CommandList *list;
	UINT words[WORDS];
	int wrong;

	CHECK("compute queue", ID3D12Device_CreateCommandQueue(c->dev, &cqd, &IID_ID3D12CommandQueue, (void **)&cq));
	CHECK("copy queue", ID3D12Device_CreateCommandQueue(c->dev, &xqd, &IID_ID3D12CommandQueue, (void **)&xq));
	CHECK("fence", ID3D12Device_CreateFence(c->dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12Fence, (void **)&f));
	memset(&hd, 0, sizeof(hd));
	hd.SizeInBytes = 65536;
	hd.Properties = util_default_heap;
	hd.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
	CHECK("default heap", ID3D12Device_CreateHeap(c->dev, &hd, &IID_ID3D12Heap, (void **)&def_heap));
	hd.Properties = util_readback_heap;
	CHECK("readback heap", ID3D12Device_CreateHeap(c->dev, &hd, &IID_ID3D12Heap, (void **)&rb_heap));
	util_buffer_desc(&rd, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
	CHECK("placed UAV buffer", ID3D12Device_CreatePlacedResource(c->dev, def_heap, 0, &rd, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
								    NULL, &IID_ID3D12Resource, (void **)&buf));
	util_buffer_desc(&rd, WORDS * 4, D3D12_RESOURCE_FLAG_NONE);
	CHECK("placed readback buffer", ID3D12Device_CreatePlacedResource(c->dev, rb_heap, 0, &rd, D3D12_RESOURCE_STATE_COPY_DEST,
									 NULL, &IID_ID3D12Resource, (void **)&rb));
	if (util_list(c, D3D12_COMMAND_LIST_TYPE_COMPUTE, &ca, &ccl) || bind_compute(c, ccl, buf, &heap, &pso) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_COPY, &xa, &xcl))
		return 1;
	ID3D12GraphicsCommandList_Dispatch(ccl, GROUPS, 1, 1);
	CHECK("compute Close", ID3D12GraphicsCommandList_Close(ccl));
	ID3D12GraphicsCommandList_CopyBufferRegion(xcl, rb, 0, buf, 0, WORDS * 4);
	CHECK("copy Close", ID3D12GraphicsCommandList_Close(xcl));

	list = (ID3D12CommandList *)ccl;
	ID3D12CommandQueue_ExecuteCommandLists(cq, 1, &list);
	CHECK("compute Signal", ID3D12CommandQueue_Signal(cq, f, 1));
	CHECK("copy Wait", ID3D12CommandQueue_Wait(xq, f, 1));
	list = (ID3D12CommandList *)xcl;
	ID3D12CommandQueue_ExecuteCommandLists(xq, 1, &list);
	CHECK("copy Signal", ID3D12CommandQueue_Signal(xq, f, 2));
	if (util_wait(f, 2, c->event) || read_words(rb, words, WORDS))
		return 1;
	wrong = wrong_indices(words);
	printf("queues: compute then copy across a fence, placed buffers: %d of %d words wrong\n", wrong, WORDS);
	return wrong != 0;
}

// A pipeline library: made empty, a compute pipeline stored and found
// again, serialized and made again from its own blob; a blob that is not
// one is refused (version mismatch or not found), never taken.
int test_pipeline_library(struct ctx *c)
{
	static const UCHAR garbage[64] = { 1, 2, 3, 4 };
	D3D12_COMPUTE_PIPELINE_STATE_DESC pd;
	ID3D12Device1 *dev1;
	ID3D12PipelineLibrary *lib, *again, *bad = NULL;
	ID3D12PipelineState *pso, *loaded = NULL, *missing = NULL;
	SIZE_T size;
	void *blob;
	HRESULT hr, found, absent, from_blob, from_garbage;

	CHECK("ID3D12Device1", ID3D12Device_QueryInterface(c->dev, &IID_ID3D12Device1, (void **)&dev1));
	hr = ID3D12Device1_CreatePipelineLibrary(dev1, NULL, 0, &IID_ID3D12PipelineLibrary, (void **)&lib);
	if (hr == E_NOTIMPL || hr == DXGI_ERROR_UNSUPPORTED) {
		// DXMT on its own (no driver) has no pipeline libraries.
		printf("pipeline library: not offered by this device (%08lx), skipped\n", (unsigned long)hr);
		ID3D12Device1_Release(dev1);
		return 0;
	}
	CHECK("CreatePipelineLibrary (empty)", hr);
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = uav_rs;
	pd.CS.pShaderBytecode = compute_cs_dxbc;
	pd.CS.BytecodeLength = sizeof(compute_cs_dxbc);
	CHECK("compute PSO", ID3D12Device_CreateComputePipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));
	CHECK("StorePipeline", ID3D12PipelineLibrary_StorePipeline(lib, L"index", pso));
	found = ID3D12PipelineLibrary_LoadComputePipeline(lib, L"index", &pd, &IID_ID3D12PipelineState, (void **)&loaded);
	absent = ID3D12PipelineLibrary_LoadComputePipeline(lib, L"absent", &pd, &IID_ID3D12PipelineState, (void **)&missing);
	size = ID3D12PipelineLibrary_GetSerializedSize(lib);
	blob = malloc(size ? size : 1);
	CHECK("Serialize", ID3D12PipelineLibrary_Serialize(lib, blob, size));
	from_blob = ID3D12Device1_CreatePipelineLibrary(dev1, blob, size, &IID_ID3D12PipelineLibrary, (void **)&again);
	from_garbage = ID3D12Device1_CreatePipelineLibrary(dev1, garbage, sizeof(garbage), &IID_ID3D12PipelineLibrary,
							   (void **)&bad);
	printf("pipeline library: load stored %08lx, load absent %08lx, %lu bytes serialized, made again %08lx, "
	       "from a foreign blob %08lx\n", (unsigned long)found, (unsigned long)absent, (unsigned long)size,
	       (unsigned long)from_blob, (unsigned long)from_garbage);
	free(blob);
	if (loaded)
		ID3D12PipelineState_Release(loaded);
	if (SUCCEEDED(from_blob))
		ID3D12PipelineLibrary_Release(again);
	if (bad)
		ID3D12PipelineLibrary_Release(bad);
	ID3D12PipelineLibrary_Release(lib);
	ID3D12Device1_Release(dev1);
	return FAILED(found) || absent != E_INVALIDARG || FAILED(from_blob) || SUCCEEDED(from_garbage);
}
