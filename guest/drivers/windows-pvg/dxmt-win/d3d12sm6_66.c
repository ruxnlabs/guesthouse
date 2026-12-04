// SPDX-License-Identifier: MIT
//
// d3d12sm6's shader model 6.6 tests (see d3d12sm6.c for the program):
// resource handles and a directly indexed heap, and 64-bit atomics.

#include "d3d12sm6.h"

// Shader model 6.6: bound resources through 6.6's handles, then the heap.
int test_sm66(struct ctx *c, ID3D12Resource *buf)
{
	D3D12_FEATURE_DATA_SHADER_MODEL sm = { D3D_SHADER_MODEL_6_6 };
	D3D12_RESOURCE_DESC rd;
	ID3D12Resource *fresh;
	UINT words[WORDS];
	int bound, heap;

	if (FAILED(ID3D12Device_CheckFeatureSupport(c->dev, D3D12_FEATURE_SHADER_MODEL, &sm, sizeof(sm))) ||
	    sm.HighestShaderModel < D3D_SHADER_MODEL_6_6) {
		printf("shader model 6.6: not reported, skipped\n");
		return 0;
	}
	if (run_compute(c, sm66_cs_index, sizeof(sm66_cs_index), buf, words, FALSE))
		return 1;
	bound = count_wrong_index(words);
	// A fresh buffer, so words left by the dispatch above cannot pass.
	util_buffer_desc(&rd, WORDS * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
	CHECK("UAV buffer", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
								 D3D12_RESOURCE_STATE_UNORDERED_ACCESS, NULL,
								 &IID_ID3D12Resource, (void **)&fresh));
	if (run_compute(c, sm66_cs_heap, sizeof(sm66_cs_heap), fresh, words, TRUE))
		return 1;
	ID3D12Resource_Release(fresh);
	heap = count_wrong_index(words);
	printf("shader model 6.6: bound %d, heap-indexed %d of %d words wrong\n", bound, heap, WORDS);
	return bound || heap;
}

#define ADD64_STEP 0x80000001ull	// as atomic64.hlsl
#define ADD64_BYTES (8 + WORDS * 8)

// One dispatch of code over a UAV of res described by uav, then res copied
// whole into the readback buffer rb (a texture through a footprint).
static int dispatch_uav(struct ctx *c, const void *code, SIZE_T bytes, ID3D12Resource *res,
			const D3D12_UNORDERED_ACCESS_VIEW_DESC *uav, ID3D12Resource *rb, BOOL texture)
{
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 0, 0 };
	D3D12_ROOT_PARAMETER param;
	D3D12_COMPUTE_PIPELINE_STATE_DESC pd;
	ID3D12DescriptorHeap *heap;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;

	CHECK("UAV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	ID3D12Device_CreateUnorderedAccessView(c->dev, res, NULL, uav, ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap));
	memset(&param, 0, sizeof(param));
	param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
	param.DescriptorTable.NumDescriptorRanges = 1;
	param.DescriptorTable.pDescriptorRanges = &range;
	if (sm6_root_sig(c, &param, 1, D3D12_ROOT_SIGNATURE_FLAG_NONE, &rs))
		return 1;
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.CS.pShaderBytecode = code;
	pd.CS.BytecodeLength = bytes;
	CHECK("compute PSO (64-bit atomics)", ID3D12Device_CreateComputePipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));
	CHECK("allocator", ID3D12Device_CreateCommandAllocator(c->dev, D3D12_COMMAND_LIST_TYPE_DIRECT, &IID_ID3D12CommandAllocator, (void **)&alloc));
	CHECK("list", ID3D12Device_CreateCommandList(c->dev, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, &IID_ID3D12GraphicsCommandList, (void **)&cl));
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, 1, &heap);
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, rs);
	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(cl, 0, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap));
	ID3D12GraphicsCommandList_Dispatch(cl, GROUPS, 1, 1);
	util_transition(cl, res, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	if (texture) {
		D3D12_TEXTURE_COPY_LOCATION src, dst;

		memset(&src, 0, sizeof(src));
		src.pResource = res;
		src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
		memset(&dst, 0, sizeof(dst));
		dst.pResource = rb;
		dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
		dst.PlacedFootprint.Footprint.Format = DXGI_FORMAT_R32G32_UINT;
		dst.PlacedFootprint.Footprint.Width = 1;
		dst.PlacedFootprint.Footprint.Height = 1;
		dst.PlacedFootprint.Footprint.Depth = 1;
		dst.PlacedFootprint.Footprint.RowPitch = D3D12_TEXTURE_DATA_PITCH_ALIGNMENT;
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	} else {
		ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, res, 0, ADD64_BYTES);
	}
	return util_run(c, cl);
}

static BOOL atomics64_reported(struct ctx *c)
{
	D3D12_FEATURE_DATA_D3D12_OPTIONS1 o1;
	D3D12_FEATURE_DATA_D3D12_OPTIONS9 o9;

	memset(&o1, 0, sizeof(o1));
	memset(&o9, 0, sizeof(o9));
	ID3D12Device_CheckFeatureSupport(c->dev, D3D12_FEATURE_D3D12_OPTIONS1, &o1, sizeof(o1));
	ID3D12Device_CheckFeatureSupport(c->dev, D3D12_FEATURE_D3D12_OPTIONS9, &o9, sizeof(o9));
	return o1.Int64ShaderOps && o9.AtomicInt64OnTypedResourceSupported;
}

int test_atomic64(struct ctx *c)
{
	D3D12_RESOURCE_DESC rd;
	D3D12_UNORDERED_ACCESS_VIEW_DESC uav;
	ID3D12Resource *tex, *buf, *rb;
	const UINT64 *found;
	UINT64 max_seen, sum = 0, total;
	int i, odd = 0;

	if (!sm6_dxmt_mode && !atomics64_reported(c)) {
		printf("64-bit atomics: not reported, skipped\n");
		return 0;
	}
	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = 1;
	rd.Height = 1;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.Format = DXGI_FORMAT_R32G32_UINT;
	rd.SampleDesc.Count = 1;
	rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
	CHECK("R32G32_UINT UAV texture", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
									     D3D12_RESOURCE_STATE_UNORDERED_ACCESS, NULL,
									     &IID_ID3D12Resource, (void **)&tex));
	util_buffer_desc(&rd, D3D12_TEXTURE_DATA_PITCH_ALIGNMENT, D3D12_RESOURCE_FLAG_NONE);
	CHECK("readback", ID3D12Device_CreateCommittedResource(c->dev, &util_readback_heap, D3D12_HEAP_FLAG_NONE, &rd,
							       D3D12_RESOURCE_STATE_COPY_DEST, NULL, &IID_ID3D12Resource, (void **)&rb));
	memset(&uav, 0, sizeof(uav));
	uav.Format = DXGI_FORMAT_R32G32_UINT;
	uav.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
	if (dispatch_uav(c, sm66_cs_max64, sizeof(sm66_cs_max64), tex, &uav, rb, TRUE))
		return 1;
	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, (void **)&found));
	max_seen = found[0];
	ID3D12Resource_Unmap(rb, 0, NULL);
	ID3D12Resource_Release(rb);

	util_buffer_desc(&rd, ADD64_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
	CHECK("add64 buffer", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
								   D3D12_RESOURCE_STATE_UNORDERED_ACCESS, NULL,
								   &IID_ID3D12Resource, (void **)&buf));
	util_buffer_desc(&rd, ADD64_BYTES, D3D12_RESOURCE_FLAG_NONE);
	CHECK("readback", ID3D12Device_CreateCommittedResource(c->dev, &util_readback_heap, D3D12_HEAP_FLAG_NONE, &rd,
							       D3D12_RESOURCE_STATE_COPY_DEST, NULL, &IID_ID3D12Resource, (void **)&rb));
	memset(&uav, 0, sizeof(uav));
	uav.Format = DXGI_FORMAT_R32_TYPELESS;
	uav.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
	uav.Buffer.NumElements = ADD64_BYTES / 4;
	uav.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
	if (dispatch_uav(c, sm66_cs_add64, sizeof(sm66_cs_add64), buf, &uav, rb, FALSE))
		return 1;
	CHECK("map", ID3D12Resource_Map(rb, 0, NULL, (void **)&found));
	total = found[0];
	// Each thread found a different multiple of the step below the total;
	// their sum is step * (0 + 1 + ... + 255).
	for (i = 0; i < WORDS; i++) {
		odd += found[1 + i] % ADD64_STEP != 0 || found[1 + i] >= total;
		sum += found[1 + i] / ADD64_STEP;
	}
	ID3D12Resource_Unmap(rb, 0, NULL);
	printf("64-bit atomics: max %016llx (want %016llx); add total %016llx (want %016llx), %d odd results, "
	       "sum of steps %llu (want %u)\n", (unsigned long long)max_seen, (unsigned long long)((WORDS - 1) * 0x100000001ull),
	       (unsigned long long)total, (unsigned long long)(WORDS * ADD64_STEP), odd, (unsigned long long)sum,
	       WORDS * (WORDS - 1) / 2);
	ID3D12Resource_Release(rb);
	ID3D12Resource_Release(buf);
	ID3D12Resource_Release(tex);
	return max_seen != (WORDS - 1) * 0x100000001ull || total != WORDS * ADD64_STEP || odd ||
	       sum != WORDS * (WORDS - 1) / 2;
}
