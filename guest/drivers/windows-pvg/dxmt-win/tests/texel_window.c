// SPDX-License-Identifier: MIT
// One R8 view straddles the Metal texel limit. The other lies above it.
// Check the actual offsets in the backing as well as an SRV read after UAV writes.
#include "../d3d12util.h"
#include <d3dcompiler.h>

#define BOUNDARY (1u << 28)
static const UINT first[] = {BOUNDARY - 17, BOUNDARY + 85};
static const UINT count[] = {65, 31};
static const char writer[] =
	"RWBuffer<uint> a:register(u0); RWBuffer<uint> b:register(u1);"
	"[numthreads(1,1,1)] void main() { a[0]=19; a[50]=237; b[0]=42; b[1]=115; }";
static const char reader[] =
	"Buffer<uint> a:register(t0); Buffer<uint> b:register(t1); RWBuffer<uint> result:register(u0);"
	"[numthreads(1,1,1)] void main() { uint n,m; a.GetDimensions(n); b.GetDimensions(m);"
	"result[0]=a[0]; result[1]=a[50]; result[2]=b[0]; result[3]=b[1]; result[4]=n; result[5]=m; }";

static int pipeline(struct ctx *c, ID3D12RootSignature *sig, const char *shader, ID3D12PipelineState **out)
{
	ID3DBlob *code = NULL, *error = NULL;
	HRESULT hr = D3DCompile(shader, strlen(shader), NULL, NULL, NULL, "main", "cs_5_0", 0, 0, &code, &error);
	if (error) {
		fprintf(stderr, "%s\n", (char *)ID3D10Blob_GetBufferPointer(error));
		ID3D10Blob_Release(error);
	}
	CHECK("compile", hr);
	D3D12_COMPUTE_PIPELINE_STATE_DESC desc = {
		.pRootSignature = sig, .CS = {ID3D10Blob_GetBufferPointer(code), ID3D10Blob_GetBufferSize(code)}};
	hr = ID3D12Device_CreateComputePipelineState(c->dev, &desc, &IID_ID3D12PipelineState, (void **)out);
	ID3D10Blob_Release(code);
	CHECK("pipeline", hr);
	return 0;
}

int main(int argc, char **argv)
{
	struct ctx c;
	if (argc != 2 || util_open(argv[1], D3D_FEATURE_LEVEL_11_0, &c))
		return 1;
	D3D12_DESCRIPTOR_RANGE ranges[] = {{D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 0, 0, 0},
					   {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 2, 0, 0, 2}};
	D3D12_ROOT_PARAMETER param = {.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
				       .DescriptorTable = {2, ranges}};
	ID3D12RootSignature *sig;
	ID3D12PipelineState *write, *read;
	ID3D12Resource *big, *result, *back;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *list;
	if (util_root_sig(&c, &param, 1, &sig) || pipeline(&c, sig, writer, &write) || pipeline(&c, sig, reader, &read) ||
	    util_buffer(&c, &util_default_heap, BOUNDARY + 65536, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &big) ||
	    util_buffer(&c, &util_default_heap, 24, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &result) ||
	    util_buffer(&c, &util_readback_heap, 160, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back) ||
	    util_list(&c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &list))
		return 1;

	D3D12_DESCRIPTOR_HEAP_DESC hd = {.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, .NumDescriptors = 8,
					 .Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE};
	ID3D12DescriptorHeap *heap;
	CHECK("heap", ID3D12Device_CreateDescriptorHeap(c.dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	UINT step = ID3D12Device_GetDescriptorHandleIncrementSize(c.dev, hd.Type);
	D3D12_CPU_DESCRIPTOR_HANDLE cpu = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	D3D12_GPU_DESCRIPTOR_HANDLE gpu = ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap);
	for (UINT i = 0; i != 8; ++i, cpu.ptr += step) {
		UINT k = i & 1;
		if (i & 2) {
			D3D12_SHADER_RESOURCE_VIEW_DESC d = {
				.Format = DXGI_FORMAT_R8_UINT, .ViewDimension = D3D12_SRV_DIMENSION_BUFFER,
				.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
				.Buffer = {.FirstElement = first[k], .NumElements = count[k]}};
			ID3D12Device_CreateShaderResourceView(c.dev, i < 4 ? NULL : big, &d, cpu);
		} else {
			D3D12_UNORDERED_ACCESS_VIEW_DESC d = {
				.Format = i < 4 ? DXGI_FORMAT_R8_UINT : DXGI_FORMAT_R32_UINT,
				.ViewDimension = D3D12_UAV_DIMENSION_BUFFER,
				.Buffer = {.FirstElement = i < 4 ? first[k] : 0, .NumElements = i < 4 ? count[k] : 6}};
			ID3D12Device_CreateUnorderedAccessView(c.dev, i < 4 ? big : (k ? NULL : result), NULL, &d, cpu);
		}
	}
	ID3D12GraphicsCommandList_SetDescriptorHeaps(list, 1, &heap);
	ID3D12GraphicsCommandList_SetComputeRootSignature(list, sig);
	ID3D12GraphicsCommandList_SetPipelineState(list, write);
	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(list, 0, gpu);
	ID3D12GraphicsCommandList_Dispatch(list, 1, 1, 1);
	util_transition(list, big, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
	gpu.ptr += 4 * step;
	ID3D12GraphicsCommandList_SetPipelineState(list, read);
	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(list, 0, gpu);
	ID3D12GraphicsCommandList_Dispatch(list, 1, 1, 1);
	util_transition(list, big, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_SOURCE);
	util_transition(list, result, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(list, back, 0, result, 0, 24);
	ID3D12GraphicsCommandList_CopyBufferRegion(list, back, 32, big, BOUNDARY - 32, 128);
	if (util_run(&c, list))
		return 1;
	const UINT expected[] = {19, 237, 42, 115, 65, 31};
	UINT *p;
	CHECK("map", ID3D12Resource_Map(back, 0, NULL, (void **)&p));
	const BYTE *bytes = (const BYTE *)p + 32;
	int ok = !memcmp(p, expected, sizeof(expected)) && bytes[15] == 19 && bytes[65] == 237 &&
		 bytes[117] == 42 && bytes[118] == 115;
	printf("UAV backing %u %u %u %u, SRV %u %u %u %u, counts %u %u: %s\n", bytes[15], bytes[65],
	       bytes[117], bytes[118], p[0], p[1], p[2], p[3], p[4], p[5], ok ? "PASS" : "FAIL");
	ID3D12Resource_Unmap(back, 0, NULL);
	ID3D12GraphicsCommandList_Release(list);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12DescriptorHeap_Release(heap);
	ID3D12Resource_Release(back);
	ID3D12Resource_Release(result);
	ID3D12Resource_Release(big);
	ID3D12PipelineState_Release(read);
	ID3D12PipelineState_Release(write);
	ID3D12RootSignature_Release(sig);
	return !ok;
}
