// SPDX-License-Identifier: MIT
//
// d3d12more: what a game needs past the first triangle, with the DXBC
// shaders of d3d12tri (make_dxbc.py), each result read back on the CPU:
//   indirect     ExecuteIndirect of a dispatch, a draw and an indexed draw;
//                a dispatch limited by a count buffer; and a dispatch with a
//                root constant per command (an SM 6.0 shader, sm6/)
//   queries      occlusion and timestamp queries resolved to a buffer
//   immediate    WriteBufferImmediate of two values
//   resolve      ResolveSubresource and ResolveSubresourceRegion of 4x MSAA
//   queues       a compute queue writes, a copy queue waits on its fence
//                and copies, into placed buffers on default and readback heaps
//   bigheap      a 1,000,000-descriptor heap used through its last descriptor
//   library      a pipeline library: store, load, serialize, a foreign blob
//   occlusion    exact sample counts of rectangles behind and in front of an
//                occluder (d3d12more_occlusion.c)
//   layered      slice 2 of a 4-slice array and of a 3D target, the index
//                from the vertex shader (d3d12more_layered.c)
//   baseinstance, cubecopy, noattach, depthcopy: d3d12more_draws.c
//   textures     BC1/3/7, a level view, a slice view, a cube: d3d12more_textures.c
//   fenceorder, fencerefused, fencemany: fences without a drain, d3d12more_fence.c
//
//   d3d12more system|warp|dxmt [test ...]   (all tests when none is named;
//   warp: Microsoft's software adapter, to compare; RUXN_D3D12_DEBUG=1:
//   the debug layer's messages after each group)

#include "d3d12more.h"
#include "triangle_dxbc.h"
#include "sm6/sm6_shaders.h"

#define RT_SIZE 64
#define CLEAR_GREY 0x40

ID3D12RootSignature *uav_rs;	// one table of one UAV, for the compute shader

static int make_uav_rs(struct ctx *c)
{
	static const D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 0, 0 };
	D3D12_ROOT_PARAMETER param;

	memset(&param, 0, sizeof(param));
	param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
	param.DescriptorTable.NumDescriptorRanges = 1;
	param.DescriptorTable.pDescriptorRanges = &range;
	return util_root_sig(c, &param, 1, &uav_rs);
}

// The compute pipeline with buf as its raw u0, ready to dispatch in cl.
int bind_compute(struct ctx *c, ID3D12GraphicsCommandList *cl, ID3D12Resource *buf,
			ID3D12DescriptorHeap **heap, ID3D12PipelineState **pso)
{
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_COMPUTE_PIPELINE_STATE_DESC pd;
	D3D12_UNORDERED_ACCESS_VIEW_DESC uav;

	CHECK("UAV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)heap));
	memset(&uav, 0, sizeof(uav));
	uav.Format = DXGI_FORMAT_R32_TYPELESS;
	uav.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
	uav.Buffer.NumElements = WORDS;
	uav.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
	ID3D12Device_CreateUnorderedAccessView(c->dev, buf, NULL, &uav,
					       ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(*heap));
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = uav_rs;
	pd.CS.pShaderBytecode = compute_cs_dxbc;
	pd.CS.BytecodeLength = sizeof(compute_cs_dxbc);
	CHECK("compute PSO", ID3D12Device_CreateComputePipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)pso));
	ID3D12GraphicsCommandList_SetPipelineState(cl, *pso);
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, 1, heap);
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, uav_rs);
	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(cl, 0, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(*heap));
	return 0;
}

int read_words(ID3D12Resource *rb, UINT *words, UINT count)
{
	void *p;

	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, &p));
	memcpy(words, p, count * sizeof(UINT));
	ID3D12Resource_Unmap(rb, 0, NULL);
	return 0;
}

int wrong_indices(const UINT *words)
{
	int i, wrong = 0;

	for (i = 0; i < WORDS; i++)
		wrong += words[i] != (UINT)i;
	return wrong;
}

int upload(struct ctx *c, const void *data, UINT bytes, ID3D12Resource **out)
{
	void *p;

	if (util_buffer(c, &util_upload_heap, bytes, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ, out))
		return 1;
	CHECK("map upload", ID3D12Resource_Map(*out, 0, NULL, &p));
	memcpy(p, data, bytes);
	ID3D12Resource_Unmap(*out, 0, NULL);
	return 0;
}

// Runs cl after a dispatch through ExecuteIndirect into buf and reads buf.
static int finish_dispatch(struct ctx *c, ID3D12GraphicsCommandList *cl, ID3D12Resource *buf, UINT *words)
{
	ID3D12Resource *rb;

	if (util_buffer(c, &util_readback_heap, WORDS * 4, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb))
		return 1;
	util_transition(cl, buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, buf, 0, WORDS * 4);
	return util_run(c, cl) || read_words(rb, words, WORDS);
}

static int signature(struct ctx *c, D3D12_INDIRECT_ARGUMENT_TYPE type, UINT stride, ID3D12CommandSignature **out)
{
	D3D12_INDIRECT_ARGUMENT_DESC arg;
	D3D12_COMMAND_SIGNATURE_DESC desc = { stride, 1, &arg, 0 };

	memset(&arg, 0, sizeof(arg));
	arg.Type = type;

	CHECK("CreateCommandSignature", ID3D12Device_CreateCommandSignature(c->dev, &desc, NULL, &IID_ID3D12CommandSignature, (void **)out));
	return 0;
}

static int indirect_dispatch(struct ctx *c)
{
	static const UINT args[3] = { GROUPS, 1, 1 };
	ID3D12Resource *buf, *rb, *argbuf;
	ID3D12CommandSignature *sig;
	ID3D12DescriptorHeap *heap;
	ID3D12PipelineState *pso;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	UINT words[WORDS];
	int wrong;

	if (util_buffer(c, &util_default_heap, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &buf) ||
	    util_buffer(c, &util_readback_heap, WORDS * 4, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    upload(c, args, sizeof(args), &argbuf) ||
	    signature(c, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, sizeof(args), &sig) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl) || bind_compute(c, cl, buf, &heap, &pso))
		return 1;
	ID3D12GraphicsCommandList_ExecuteIndirect(cl, sig, 1, argbuf, 0, NULL, 0);
	util_transition(cl, buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, buf, 0, WORDS * 4);
	if (util_run(c, cl) || read_words(rb, words, WORDS))
		return 1;
	wrong = wrong_indices(words);
	printf("indirect dispatch: %d of %d words wrong\n", wrong, WORDS);
	return wrong != 0;
}

// Two dispatch commands, the count buffer saying one: only the first
// command's 128 words are written.
static int indirect_count(struct ctx *c)
{
	static const UINT args[6] = { 2, 1, 1, GROUPS, 1, 1 };
	static const UINT one = 1;
	ID3D12Resource *buf, *argbuf, *countbuf;
	ID3D12CommandSignature *sig;
	ID3D12DescriptorHeap *heap;
	ID3D12PipelineState *pso;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	UINT words[WORDS];
	int i, wrong = 0;

	if (util_buffer(c, &util_default_heap, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &buf) ||
	    upload(c, args, sizeof(args), &argbuf) || upload(c, &one, sizeof(one), &countbuf) ||
	    signature(c, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, 3 * sizeof(UINT), &sig) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl) || bind_compute(c, cl, buf, &heap, &pso))
		return 1;
	ID3D12GraphicsCommandList_ExecuteIndirect(cl, sig, 2, argbuf, 0, countbuf, 0);
	if (finish_dispatch(c, cl, buf, words))
		return 1;
	for (i = 0; i < WORDS; i++)
		wrong += words[i] != (i < 128 ? (UINT)i : 0u);
	printf("indirect dispatch with a count buffer: %d of %d words wrong\n", wrong, WORDS);
	return wrong != 0;
}

// Two dispatch commands, each with its own root constant `base` (0, then
// 128), each writing 128 words from its base: all 256 words are written.
static int indirect_roots(struct ctx *c)
{
	static const UINT args[8] = { 0, 2, 1, 1, 128, 2, 1, 1 };
	static const D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 0, 0 };
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_ROOT_PARAMETER params[2];
	D3D12_INDIRECT_ARGUMENT_DESC arg_descs[2];
	D3D12_COMMAND_SIGNATURE_DESC sd;
	D3D12_COMPUTE_PIPELINE_STATE_DESC pd;
	D3D12_UNORDERED_ACCESS_VIEW_DESC uav;
	ID3D12RootSignature *rs;
	ID3D12Resource *buf, *argbuf;
	ID3D12CommandSignature *sig;
	ID3D12DescriptorHeap *heap;
	ID3D12PipelineState *pso;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	UINT words[WORDS];
	int wrong;

	memset(params, 0, sizeof(params));
	params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
	params[0].DescriptorTable.NumDescriptorRanges = 1;
	params[0].DescriptorTable.pDescriptorRanges = &range;
	params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
	params[1].Constants.Num32BitValues = 1;
	memset(arg_descs, 0, sizeof(arg_descs));
	arg_descs[0].Type = D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT;
	arg_descs[0].Constant.RootParameterIndex = 1;
	arg_descs[0].Constant.Num32BitValuesToSet = 1;
	arg_descs[1].Type = D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH;
	sd.ByteStride = 4 * sizeof(UINT);
	sd.NumArgumentDescs = 2;
	sd.pArgumentDescs = arg_descs;
	sd.NodeMask = 0;
	if (util_root_sig(c, params, 2, &rs) ||
	    util_buffer(c, &util_default_heap, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &buf) ||
	    upload(c, args, sizeof(args), &argbuf) || util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	CHECK("CreateCommandSignature (constant + dispatch)",
	      ID3D12Device_CreateCommandSignature(c->dev, &sd, rs, &IID_ID3D12CommandSignature, (void **)&sig));
	CHECK("UAV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	memset(&uav, 0, sizeof(uav));
	uav.Format = DXGI_FORMAT_R32_TYPELESS;
	uav.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
	uav.Buffer.NumElements = WORDS;
	uav.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
	ID3D12Device_CreateUnorderedAccessView(c->dev, buf, NULL, &uav, ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap));
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.CS.pShaderBytecode = sm6_cs_base;
	pd.CS.BytecodeLength = sizeof(sm6_cs_base);
	CHECK("compute PSO (cs_base)", ID3D12Device_CreateComputePipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, 1, &heap);
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, rs);
	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(cl, 0, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap));
	ID3D12GraphicsCommandList_SetComputeRoot32BitConstant(cl, 1, 9999, 0);
	ID3D12GraphicsCommandList_ExecuteIndirect(cl, sig, 2, argbuf, 0, NULL, 0);
	if (finish_dispatch(c, cl, buf, words))
		return 1;
	wrong = wrong_indices(words);
	printf("indirect dispatch with a root constant per command: %d of %d words wrong\n", wrong, WORDS);
	return wrong != 0;
}

// Draws the triangle with ExecuteIndirect of the given type and counts the
// pixels it changed.
static int indirect_draw(struct ctx *c, BOOL indexed)
{
	static const UINT draw_args[4] = { 3, 1, 0, 0 };
	static const UINT indexed_args[5] = { 3, 1, 0, 0, 0 };
	static const UINT indices[3] = { 0, 1, 2 };
	D3D12_DESCRIPTOR_HEAP_DESC rtv_hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;
	D3D12_RESOURCE_DESC rd;
	D3D12_TEXTURE_COPY_LOCATION src, dst;
	D3D12_VIEWPORT vp = { 0, 0, RT_SIZE, RT_SIZE, 0, 1 };
	D3D12_RECT sc = { 0, 0, RT_SIZE, RT_SIZE };
	D3D12_INDEX_BUFFER_VIEW ibv;
	const float grey[4] = { 0.25f, 0.25f, 0.25f, 1.0f };
	ID3D12DescriptorHeap *rtv_heap;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12Resource *rt, *rb, *argbuf, *ib;
	ID3D12CommandSignature *sig;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	const UCHAR *px;
	UINT i, lit = 0;

	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &rtv_hd, &IID_ID3D12DescriptorHeap, (void **)&rtv_heap));
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(rtv_heap);
	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = RT_SIZE;
	rd.Height = RT_SIZE;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
	rd.SampleDesc.Count = 1;
	rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
	CHECK("RT", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
							 D3D12_RESOURCE_STATE_RENDER_TARGET, NULL, &IID_ID3D12Resource, (void **)&rt));
	ID3D12Device_CreateRenderTargetView(c->dev, rt, NULL, rtv);
	if (util_buffer(c, &util_readback_heap, RT_SIZE * RT_SIZE * 4, D3D12_RESOURCE_FLAG_NONE,
			D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    (indexed ? upload(c, indexed_args, sizeof(indexed_args), &argbuf) : upload(c, draw_args, sizeof(draw_args), &argbuf)) ||
	    upload(c, indices, sizeof(indices), &ib) ||
	    signature(c, indexed ? D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED : D3D12_INDIRECT_ARGUMENT_TYPE_DRAW,
		      indexed ? sizeof(indexed_args) : sizeof(draw_args), &sig) ||
	    util_root_sig(c, NULL, 0, &rs))
		return 1;
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.VS.pShaderBytecode = triangle_vs_dxbc;
	pd.VS.BytecodeLength = sizeof(triangle_vs_dxbc);
	pd.PS.pShaderBytecode = triangle_ps_dxbc;
	pd.PS.BytecodeLength = sizeof(triangle_ps_dxbc);
	pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	pd.SampleMask = UINT_MAX;
	pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	pd.NumRenderTargets = 1;
	pd.RTVFormats[0] = DXGI_FORMAT_B8G8R8A8_UNORM;
	pd.SampleDesc.Count = 1;
	CHECK("graphics PSO", ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));
	if (util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, grey, 0, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ibv.BufferLocation = ID3D12Resource_GetGPUVirtualAddress(ib);
	ibv.SizeInBytes = sizeof(indices);
	ibv.Format = DXGI_FORMAT_R32_UINT;
	ID3D12GraphicsCommandList_IASetIndexBuffer(cl, &ibv);
	ID3D12GraphicsCommandList_ExecuteIndirect(cl, sig, 1, argbuf, 0, NULL, 0);
	util_transition(cl, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
	memset(&src, 0, sizeof(src));
	src.pResource = rt;
	src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	memset(&dst, 0, sizeof(dst));
	dst.pResource = rb;
	dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst.PlacedFootprint.Footprint.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
	dst.PlacedFootprint.Footprint.Width = RT_SIZE;
	dst.PlacedFootprint.Footprint.Height = RT_SIZE;
	dst.PlacedFootprint.Footprint.Depth = 1;
	dst.PlacedFootprint.Footprint.RowPitch = RT_SIZE * 4;	// 256, the required alignment
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	if (util_run(c, cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, (void **)&px));
	for (i = 0; i < RT_SIZE * RT_SIZE; i++)
		lit += px[4 * i] != CLEAR_GREY || px[4 * i + 1] != CLEAR_GREY || px[4 * i + 2] != CLEAR_GREY;
	ID3D12Resource_Unmap(rb, 0, NULL);
	printf("indirect %s: %u of %u pixels drawn\n", indexed ? "indexed draw" : "draw", lit, RT_SIZE * RT_SIZE);
	return lit == 0 || lit == RT_SIZE * RT_SIZE;
}

// A shader-visible heap of 1,000,000 descriptors (as 9on12 makes): the
// compute shader's UAV written into its last descriptor and the dispatch
// pointed at it there, so the index travels through a CPU handle's full
// range on every architecture.
static int big_heap(struct ctx *c)
{
	enum { DESCRIPTORS = 1000000 };
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, DESCRIPTORS,
					  D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_COMPUTE_PIPELINE_STATE_DESC pd;
	D3D12_UNORDERED_ACCESS_VIEW_DESC uav;
	D3D12_CPU_DESCRIPTOR_HANDLE cpu;
	D3D12_GPU_DESCRIPTOR_HANDLE gpu;
	ID3D12DescriptorHeap *heap;
	ID3D12Resource *buf, *rb;
	ID3D12PipelineState *pso;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	UINT words[WORDS], step;
	int wrong;

	CHECK("1,000,000-descriptor heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	if (util_buffer(c, &util_default_heap, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &buf) ||
	    util_buffer(c, &util_readback_heap, WORDS * 4, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	step = ID3D12Device_GetDescriptorHandleIncrementSize(c->dev, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
	cpu = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	gpu = ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap);
	cpu.ptr += (SIZE_T)step * (DESCRIPTORS - 1);
	gpu.ptr += (UINT64)step * (DESCRIPTORS - 1);
	memset(&uav, 0, sizeof(uav));
	uav.Format = DXGI_FORMAT_R32_TYPELESS;
	uav.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
	uav.Buffer.NumElements = WORDS;
	uav.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
	ID3D12Device_CreateUnorderedAccessView(c->dev, buf, NULL, &uav, cpu);
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = uav_rs;
	pd.CS.pShaderBytecode = compute_cs_dxbc;
	pd.CS.BytecodeLength = sizeof(compute_cs_dxbc);
	CHECK("compute PSO", ID3D12Device_CreateComputePipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, 1, &heap);
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, uav_rs);
	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(cl, 0, gpu);
	ID3D12GraphicsCommandList_Dispatch(cl, GROUPS, 1, 1);
	util_transition(cl, buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, buf, 0, WORDS * 4);
	if (util_run(c, cl) || read_words(rb, words, WORDS))
		return 1;
	wrong = wrong_indices(words);
	printf("1,000,000-descriptor heap, last descriptor: %d of %d words wrong\n", wrong, WORDS);
	ID3D12DescriptorHeap_Release(heap);
	return wrong != 0;
}

int more_root_sig(struct ctx *c, const D3D12_ROOT_PARAMETER *params, UINT count, ID3D12RootSignature **out)
{
	return util_root_sig(c, params, count, out);
}

HRESULT more_serialize_rs(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC *desc, ID3DBlob **blob, ID3DBlob **err)
{
	return util_serialize_rs(desc, blob, err);
}

// The DXGI factory of the mode util_open chose (d3d12more_present.c).
HRESULT more_create_factory(REFIID riid, void **out)
{
	return util_create_factory(riid, out);
}

// No parameters, an input layout allowed (d3d12more_draws.c).
int more_root_sig_ia(struct ctx *c, ID3D12RootSignature **out)
{
	D3D12_VERSIONED_ROOT_SIGNATURE_DESC desc;
	ID3DBlob *blob = NULL, *err = NULL;

	memset(&desc, 0, sizeof(desc));
	desc.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
	desc.Desc_1_0.Flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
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

// The mode named on the command line (system, warp, dxmt).
static const char *more_mode = "system";

static int run_named(struct ctx *c, const char *name)
{
	if (!strcmp(name, "indirect"))
		return indirect_dispatch(c) + indirect_draw(c, FALSE) + indirect_draw(c, TRUE) + indirect_count(c) +
		       indirect_roots(c);
	if (!strcmp(name, "queries"))
		return test_queries(c);
	if (!strcmp(name, "immediate"))
		return test_immediate(c);
	if (!strcmp(name, "resolve"))
		return test_resolve(c);
	if (!strcmp(name, "queues"))
		return test_queues(c);
	if (!strcmp(name, "occlusion"))
		return test_occlusion(c);
	if (!strcmp(name, "bigheap"))
		return big_heap(c);
	if (!strcmp(name, "library"))
		return test_pipeline_library(c);
	if (!strcmp(name, "layered"))
		return test_layered(c);
	if (!strcmp(name, "baseinstance") || !strcmp(name, "cubecopy") || !strcmp(name, "noattach") ||
	    !strcmp(name, "depthcopy") || !strcmp(name, "gssprite") || !strcmp(name, "gsrows") ||
	    !strcmp(name, "gsbig"))
		return test_draws(c, name);
	if (!strcmp(name, "textures"))
		return test_textures(c);
	if (!strcmp(name, "tessquad") || !strcmp(name, "tessedge") || !strcmp(name, "tessinst"))
		return test_tessellation(c, name);
	if (!strcmp(name, "placedtex"))
		return test_placed_textures(c);
	if (!strcmp(name, "foldindirect") || !strcmp(name, "gsindirect") || !strcmp(name, "tessindirect"))
		return test_indirect_routes(c, name);
	if (!strcmp(name, "zerofresh"))
		return test_zero_fresh(c);
	if (!strcmp(name, "fnchurn"))
		return test_function_churn(c);
	if (!strcmp(name, "pipechurn"))
		return test_pipeline_churn(c);
	if (!strcmp(name, "tracepresent") || !strcmp(name, "present10") || !strcmp(name, "present8") ||
	    !strcmp(name, "present16f"))
		return test_present(c, more_mode, name);
	if (!strcmp(name, "bufva"))
		return test_buffer_addresses(c);
	if (!strcmp(name, "fenceorder") || !strcmp(name, "fencerefused") || !strcmp(name, "fencemany"))
		return test_fences(c, more_mode, name);
	printf("unknown test %s\n", name);
	return 1;
}

// One group, ending with its verdict (a group that stops early has printed
// why), then the debug layer's messages.
static int run_group(struct ctx *c, const char *name)
{
	int failed = run_named(c, name) != 0;

	printf("group %s: %s\n", name, failed ? "FAIL" : "pass");
	util_debug_print(c);
	return failed;
}

int main(int argc, char **argv)
{
	static const char *const all[] = { "indirect", "queries", "immediate", "resolve", "queues", "occlusion", "bigheap", "library", "layered",
					   "baseinstance", "cubecopy", "noattach", "depthcopy", "textures",
					   "placedtex", "bufva", "zerofresh", "gssprite", "gsrows", "gsbig",
					   "tessquad", "tessedge", "tessinst", "foldindirect", "gsindirect", "tessindirect",
					   "fenceorder", "fencerefused", "fencemany" };
	struct ctx c;
	int i, failed = 0;

	if (argc < 2 || (strcmp(argv[1], "system") && strcmp(argv[1], "dxmt") && strcmp(argv[1], "warp"))) {
		printf("usage: d3d12more system|warp|dxmt [indirect queries immediate resolve queues occlusion bigheap library layered baseinstance cubecopy noattach depthcopy textures placedtex bufva zerofresh gssprite gsrows gsbig tessquad tessedge tessinst foldindirect gsindirect tessindirect fenceorder fencerefused fencemany; fnchurn, pipechurn, present10, present8, present16f and tracepresent only when named]\n");
		return 2;
	}
	// A line for dbwin.exe, to see that debug output is captured.
	OutputDebugStringA("ruxn dbwin check: d3d12more started\n");
	more_mode = argv[1];
	if (util_open(argv[1], D3D_FEATURE_LEVEL_11_0, &c) || make_uav_rs(&c))
		return 1;
	if (argc > 2) {
		for (i = 2; i < argc; i++) {
			failed += run_group(&c, argv[i]);
		}
	} else {
		for (i = 0; i < (int)ARRAYSIZE(all); i++) {
			failed += run_group(&c, all[i]);
		}
	}
	printf("d3d12more: %d test group(s) failed\n", failed);
	return failed != 0;
}
