// SPDX-License-Identifier: MIT
//
// d3d12cs system|warp|dxmt SHADER.dxbc SPEC.txt OUTPREFIX|- [REPEAT [GX]]
//
// Runs one compute shader as it is (a program's own container, kept with
// RUXN_SHADER_DUMP) over buffers whose contents come from files, on our
// adapter (dxmt: with the DXMT beside the program, so a changed translator
// needs no driver installed) or on Microsoft's software adapter, and writes what each
// writable buffer holds afterwards to OUTPREFIX-uN.bin (unless OUTPREFIX is -).
// Optional REPEAT runs the dispatch REPEAT times (resetting UAVs from staging
// between passes); optional GX overrides dispatch[0]. Two runs over the
// same files, one on each adapter, and a byte comparison of the outputs
// say whether our translation of that shader computes what Direct3D does.
//
// SPEC.txt, one line each:
//   dispatch X Y Z
//   cbv REG FILE                    a constant buffer, bound as a root view
//   srv REG raw|struct STRIDE FILE  a read-only buffer (b for raw is 0)
//   uav REG raw|struct|typed STRIDE FILE  a writable buffer, FILE is what it holds first
//                                   (typed: of 32-bit unsigned values)
//   tex REG                         a 2D texture of one black texel (a depth pyramid that hides nothing)
//   smp REG                         a sampler (nearest, clamped)
// The buffers are as large as their files. Views are bound through one
// descriptor table of read-only and one of writable buffers, as Unreal does.

#include "d3d12util.h"

#define MOST 32

struct res {
	char kind;	// 'c', 's', 'u', 't' (texture), 'm' (sampler)
	UINT reg, stride;
	BOOL raw, typed;
	UINT bytes;
	void *data;
	ID3D12Resource *buf, *staging;
};

static struct res res[MOST];
static UINT res_count, dispatch[3] = { 1, 1, 1 };

static void *read_file(const char *path, UINT *bytes)
{
	FILE *f = fopen(path, "rb");
	long n;
	void *data;

	if (!f)
		return NULL;
	fseek(f, 0, SEEK_END);
	n = ftell(f);
	fseek(f, 0, SEEK_SET);
	data = calloc(1, (size_t)n + 256);
	if (data && fread(data, 1, (size_t)n, f) != (size_t)n) {
		free(data);
		data = NULL;
	}
	fclose(f);
	*bytes = (UINT)n;
	return data;
}

static int read_spec(const char *path)
{
	char line[1024], kind[16], form[16], file[512];
	FILE *f = fopen(path, "r");

	if (!f) {
		printf("the spec could not be opened\n");
		return 1;
	}
	while (fgets(line, sizeof(line), f)) {
		struct res *r = &res[res_count];

		if (sscanf(line, "dispatch %u %u %u", &dispatch[0], &dispatch[1], &dispatch[2]) == 3)
			continue;
		if (res_count == MOST)
			break;
		if (sscanf(line, "tex %u", &r->reg) == 1 || sscanf(line, "smp %u", &r->reg) == 1) {
			r->kind = line[0] == 't' ? 't' : 'm';
			res_count++;
			continue;
		}
		if (sscanf(line, "cbv %u %511s", &r->reg, file) == 2) {
			r->kind = 'c';
		} else if (sscanf(line, "%15s %u %15s %u %511s", kind, &r->reg, form, &r->stride, file) == 5 &&
			   (!strcmp(kind, "srv") || !strcmp(kind, "uav"))) {
			r->kind = kind[0];
			r->raw = !strcmp(form, "raw");
			r->typed = !strcmp(form, "typed");
		} else {
			continue;
		}
		r->data = read_file(file, &r->bytes);
		if (!r->data) {
			printf("%s could not be read\n", file);
			fclose(f);
			return 1;
		}
		res_count++;
	}
	fclose(f);
	return 0;
}

static int run_list(struct ctx *c, ID3D12GraphicsCommandList *cl, DWORD wait_ms)
{
	ID3D12CommandList *lists[1] = { (ID3D12CommandList *)cl };

	CHECK("Close", ID3D12GraphicsCommandList_Close(cl));
	ID3D12CommandQueue_ExecuteCommandLists(c->queue, 1, lists);
	CHECK("Signal", ID3D12CommandQueue_Signal(c->queue, c->fence, ++c->fence_value));
	if (ID3D12Fence_GetCompletedValue(c->fence) >= c->fence_value)
		return 0;
	CHECK("SetEventOnCompletion", ID3D12Fence_SetEventOnCompletion(c->fence, c->fence_value, c->event));
	if (WaitForSingleObject(c->event, wait_ms) != WAIT_OBJECT_0) {
		printf("the queue did not finish in %lu ms\n", (unsigned long)wait_ms);
		return 1;
	}
	return 0;
}

// Every buffer made and filled from its file.
static int make_buffers(struct ctx *c, ID3D12CommandAllocator *alloc, ID3D12GraphicsCommandList *cl)
{
	UINT i;

	for (i = 0; i < res_count; i++) {
		struct res *r = &res[i];
		D3D12_RESOURCE_DESC rd;
		UINT size = r->kind == 'c' ? (r->bytes + 255) & ~255u : (r->bytes + 3) & ~3u;
		void *mapped;

		if (r->kind == 'm')
			continue;
		if (size < 256)
			size = 256;
		util_buffer_desc(&rd, size, D3D12_RESOURCE_FLAG_NONE);
		CHECK("upload buffer", ID3D12Device_CreateCommittedResource(c->dev, &util_upload_heap, D3D12_HEAP_FLAG_NONE,
									    &rd, D3D12_RESOURCE_STATE_GENERIC_READ, NULL,
									    &IID_ID3D12Resource, (void **)&r->staging));
		CHECK("map", ID3D12Resource_Map(r->staging, 0, NULL, &mapped));
		memset(mapped, 0, size);
		memcpy(mapped, r->data, r->bytes);
		ID3D12Resource_Unmap(r->staging, 0, NULL);
		if (r->kind == 'c') {
			r->buf = r->staging;
			continue;
		}
		if (r->kind == 't') {	// one texel, zero, copied from the staging buffer
			D3D12_TEXTURE_COPY_LOCATION to, from;

			memset(&rd, 0, sizeof(rd));
			rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
			rd.Width = rd.Height = 1;
			rd.DepthOrArraySize = rd.MipLevels = 1;
			rd.Format = DXGI_FORMAT_R32_FLOAT;
			rd.SampleDesc.Count = 1;
			CHECK("texture", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
									      D3D12_RESOURCE_STATE_COPY_DEST, NULL,
									      &IID_ID3D12Resource, (void **)&r->buf));
			memset(&to, 0, sizeof(to));
			memset(&from, 0, sizeof(from));
			to.pResource = r->buf;
			to.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
			from.pResource = r->staging;
			from.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
			from.PlacedFootprint.Footprint.Format = DXGI_FORMAT_R32_FLOAT;
			from.PlacedFootprint.Footprint.Width = from.PlacedFootprint.Footprint.Height = 1;
			from.PlacedFootprint.Footprint.Depth = 1;
			from.PlacedFootprint.Footprint.RowPitch = 256;
			ID3D12GraphicsCommandList_CopyTextureRegion(cl, &to, 0, 0, 0, &from, NULL);
			util_transition(cl, r->buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
			continue;
		}
		util_buffer_desc(&rd, size, r->kind == 'u' ? D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS : D3D12_RESOURCE_FLAG_NONE);
		CHECK("buffer", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
								     D3D12_RESOURCE_STATE_COPY_DEST, NULL,
								     &IID_ID3D12Resource, (void **)&r->buf));
		ID3D12GraphicsCommandList_CopyBufferRegion(cl, r->buf, 0, r->staging, 0, size);
		util_transition(cl, r->buf, D3D12_RESOURCE_STATE_COPY_DEST,
				r->kind == 'u' ? D3D12_RESOURCE_STATE_UNORDERED_ACCESS
					       : D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
	}
	if (run_list(c, cl, 60000))
		return 1;
	CHECK("reset allocator", ID3D12CommandAllocator_Reset(alloc));
	CHECK("reset list", ID3D12GraphicsCommandList_Reset(cl, alloc, NULL));
	return 0;
}

static void make_view(struct ctx *c, const struct res *r, D3D12_CPU_DESCRIPTOR_HANDLE at)
{
	UINT unit = r->raw || r->typed ? 4 : r->stride;
	DXGI_FORMAT format = r->raw ? DXGI_FORMAT_R32_TYPELESS : r->typed ? DXGI_FORMAT_R32_UINT : DXGI_FORMAT_UNKNOWN;
	UINT stride = r->raw || r->typed ? 0 : r->stride;

	if (r->kind == 't') {
		ID3D12Device_CreateShaderResourceView(c->dev, r->buf, NULL, at);
	} else if (r->kind == 's') {
		D3D12_SHADER_RESOURCE_VIEW_DESC d;

		memset(&d, 0, sizeof(d));
		d.Format = format;
		d.ViewDimension = D3D12_SRV_DIMENSION_BUFFER;
		d.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
		d.Buffer.NumElements = r->bytes / unit;
		d.Buffer.StructureByteStride = stride;
		d.Buffer.Flags = r->raw ? D3D12_BUFFER_SRV_FLAG_RAW : D3D12_BUFFER_SRV_FLAG_NONE;
		ID3D12Device_CreateShaderResourceView(c->dev, r->buf, &d, at);
	} else {
		D3D12_UNORDERED_ACCESS_VIEW_DESC d;

		memset(&d, 0, sizeof(d));
		d.Format = format;
		d.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
		d.Buffer.NumElements = r->bytes / unit;
		d.Buffer.StructureByteStride = stride;
		d.Buffer.Flags = r->raw ? D3D12_BUFFER_UAV_FLAG_RAW : D3D12_BUFFER_UAV_FLAG_NONE;
		ID3D12Device_CreateUnorderedAccessView(c->dev, r->buf, NULL, &d, at);
	}
}

static int reset_uavs(struct ctx *c, ID3D12CommandAllocator *alloc, ID3D12GraphicsCommandList *cl)
{
	UINT i;

	for (i = 0; i < res_count; i++) {
		UINT size;

		if (res[i].kind != 'u')
			continue;
		size = (res[i].bytes + 3) & ~3u;
		if (size < 256)
			size = 256;
		util_transition(cl, res[i].buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
		ID3D12GraphicsCommandList_CopyBufferRegion(cl, res[i].buf, 0, res[i].staging, 0, size);
		util_transition(cl, res[i].buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
	}
	if (run_list(c, cl, 60000))
		return 1;
	CHECK("reset allocator", ID3D12CommandAllocator_Reset(alloc));
	CHECK("reset list", ID3D12GraphicsCommandList_Reset(cl, alloc, NULL));
	return 0;
}

static void encode_dispatch(ID3D12GraphicsCommandList *cl, ID3D12PipelineState *pso, ID3D12RootSignature *rs,
			    ID3D12DescriptorHeap *const *heaps, UINT heap_count,
			    D3D12_GPU_DESCRIPTOR_HANDLE gpu, UINT step,
			    const UINT table_param[2], const UINT first_slot[2],
			    ID3D12DescriptorHeap *sampler_heap, UINT sampler_param)
{
	UINT i;
	int t;

	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, heap_count, heaps);
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, rs);
	for (i = 0; i < res_count; i++) {
		if (res[i].kind == 'c')
			ID3D12GraphicsCommandList_SetComputeRootConstantBufferView(
				cl, res[i].stride, ID3D12Resource_GetGPUVirtualAddress(res[i].buf));
	}
	for (t = 0; t < 2; t++) {
		D3D12_GPU_DESCRIPTOR_HANDLE at = gpu;

		if (table_param[t] == ~0u)
			continue;
		at.ptr += (UINT64)first_slot[t] * step;
		ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(cl, table_param[t], at);
	}
	if (sampler_heap)
		ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(
			cl, sampler_param, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(sampler_heap));
	ID3D12GraphicsCommandList_Dispatch(cl, dispatch[0], dispatch[1], dispatch[2]);
}

int main(int argc, char **argv)
{
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, MOST, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_DESCRIPTOR_HEAP_DESC shd = { D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_DESCRIPTOR_RANGE sampler_range = { D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER, 1, 0, 0, 0 };
	D3D12_SAMPLER_DESC sd;
	ID3D12DescriptorHeap *sampler_heap = NULL, *heaps[2];
	UINT sampler_param = ~0u, heap_count = 1;
	D3D12_DESCRIPTOR_RANGE ranges[2][MOST];
	D3D12_ROOT_PARAMETER params[MOST + 2];
	D3D12_COMPUTE_PIPELINE_STATE_DESC pd;
	D3D12_CPU_DESCRIPTOR_HANDLE cpu;
	D3D12_GPU_DESCRIPTOR_HANDLE gpu;
	ID3D12DescriptorHeap *heap;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	ID3D12Resource *back[MOST];
	struct ctx c;
	UINT code_bytes, i, step, param_count = 0, range_count[2] = { 0, 0 }, table_param[2] = { ~0u, ~0u }, slot = 0;
	UINT first_slot[2] = { 0, 0 }, repeat = 1, pass;
	BOOL write_out;
	LARGE_INTEGER freq, t0, t1;
	void *code;

	if (argc < 5 || (strcmp(argv[1], "system") && strcmp(argv[1], "warp") && strcmp(argv[1], "dxmt"))) {
		printf("usage: d3d12cs system|warp|dxmt SHADER.dxbc SPEC.txt OUTPREFIX|- [REPEAT [GX]]\n");
		return 2;
	}
	write_out = strcmp(argv[4], "-") != 0;
	if (argc >= 6) {
		int r = atoi(argv[5]);

		if (r >= 1)
			repeat = (UINT)r;
	}
	setvbuf(stdout, NULL, _IONBF, 0);
	code = read_file(argv[2], &code_bytes);
	if (!code || read_spec(argv[3])) {
		printf("the shader or the spec could not be read\n");
		return 1;
	}
	if (argc >= 7) {
		int gx = atoi(argv[6]);

		if (gx > 0)
			dispatch[0] = (UINT)gx;
	}
	if (util_open(argv[1], D3D_FEATURE_LEVEL_12_0, &c))
		return 1;
	if (util_list(&c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl) || make_buffers(&c, alloc, cl))
		return 1;
	printf("%s: buffers made\n", argv[1]);
	CHECK("heap", ID3D12Device_CreateDescriptorHeap(c.dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	cpu = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	gpu = ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap);
	step = ID3D12Device_GetDescriptorHandleIncrementSize(c.dev, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);

	// Root views for constant buffers, then one table of each kind.
	memset(params, 0, sizeof(params));
	for (i = 0; i < res_count; i++) {
		if (res[i].kind != 'c')
			continue;
		params[param_count].ParameterType = D3D12_ROOT_PARAMETER_TYPE_CBV;
		params[param_count].Descriptor.ShaderRegister = res[i].reg;
		res[i].stride = param_count++;	// its root parameter
	}
	for (int t = 0; t < 2; t++) {
		char kind = t ? 'u' : 's';

		first_slot[t] = slot;
		for (i = 0; i < res_count; i++) {
			D3D12_DESCRIPTOR_RANGE *range;
			D3D12_CPU_DESCRIPTOR_HANDLE at = cpu;

			if (res[i].kind != kind && !(kind == 's' && res[i].kind == 't'))
				continue;
			range = &ranges[t][range_count[t]];
			range->RangeType = t ? D3D12_DESCRIPTOR_RANGE_TYPE_UAV : D3D12_DESCRIPTOR_RANGE_TYPE_SRV;
			range->NumDescriptors = 1;
			range->BaseShaderRegister = res[i].reg;
			range->RegisterSpace = 0;
			range->OffsetInDescriptorsFromTableStart = range_count[t]++;
			at.ptr += (SIZE_T)slot++ * step;
			make_view(&c, &res[i], at);
		}
		if (!range_count[t])
			continue;
		table_param[t] = param_count;
		params[param_count].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
		params[param_count].DescriptorTable.NumDescriptorRanges = range_count[t];
		params[param_count].DescriptorTable.pDescriptorRanges = ranges[t];
		param_count++;
	}
	for (i = 0; i < res_count; i++) {
		if (res[i].kind != 'm')
			continue;
		CHECK("sampler heap", ID3D12Device_CreateDescriptorHeap(c.dev, &shd, &IID_ID3D12DescriptorHeap, (void **)&sampler_heap));
		memset(&sd, 0, sizeof(sd));
		sd.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
		sd.AddressU = sd.AddressV = sd.AddressW = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
		sd.MaxLOD = D3D12_FLOAT32_MAX;
		ID3D12Device_CreateSampler(c.dev, &sd, ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(sampler_heap));
		sampler_range.BaseShaderRegister = res[i].reg;
		sampler_param = param_count;
		params[param_count].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
		params[param_count].DescriptorTable.NumDescriptorRanges = 1;
		params[param_count].DescriptorTable.pDescriptorRanges = &sampler_range;
		param_count++;
		break;
	}
	if (util_root_sig(&c, params, param_count, &rs))
		return 1;
	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.CS.pShaderBytecode = code;
	pd.CS.BytecodeLength = code_bytes;
	CHECK("compute pipeline", ID3D12Device_CreateComputePipelineState(c.dev, &pd, &IID_ID3D12PipelineState, (void **)&pso));

	printf("%s: pipeline made\n", argv[1]);
	heaps[0] = heap;
	if (sampler_heap)
		heaps[heap_count++] = sampler_heap;
	QueryPerformanceFrequency(&freq);
	for (pass = 0; pass < repeat; pass++) {
		double ms;

		if (pass > 0) {
			CHECK("reset allocator", ID3D12CommandAllocator_Reset(alloc));
			CHECK("reset list", ID3D12GraphicsCommandList_Reset(cl, alloc, NULL));
			if (reset_uavs(&c, alloc, cl))
				return 1;
		}
		encode_dispatch(cl, pso, rs, heaps, heap_count, gpu, step, table_param, first_slot,
				sampler_heap, sampler_param);
		QueryPerformanceCounter(&t0);
		if (run_list(&c, cl, 300000))
			return 1;
		QueryPerformanceCounter(&t1);
		ms = (double)(t1.QuadPart - t0.QuadPart) * 1000.0 / (double)freq.QuadPart;
		printf("%s: pass %u dispatch %u %u %u in %.2f ms\n",
		       argv[1], pass + 1, dispatch[0], dispatch[1], dispatch[2], ms);
	}
	if (!write_out)
		return 0;
	CHECK("reset allocator", ID3D12CommandAllocator_Reset(alloc));
	CHECK("reset list", ID3D12GraphicsCommandList_Reset(cl, alloc, NULL));
	for (i = 0; i < res_count; i++) {
		D3D12_RESOURCE_DESC rd;
		UINT size = (res[i].bytes + 3) & ~3u;

		if (res[i].kind != 'u')
			continue;
		if (size < 256)
			size = 256;
		util_buffer_desc(&rd, size, D3D12_RESOURCE_FLAG_NONE);
		CHECK("readback", ID3D12Device_CreateCommittedResource(c.dev, &util_readback_heap, D3D12_HEAP_FLAG_NONE, &rd,
								       D3D12_RESOURCE_STATE_COPY_DEST, NULL,
								       &IID_ID3D12Resource, (void **)&back[i]));
		util_transition(cl, res[i].buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
		ID3D12GraphicsCommandList_CopyBufferRegion(cl, back[i], 0, res[i].buf, 0, size);
	}
	if (run_list(&c, cl, 60000))
		return 1;
	for (i = 0; i < res_count; i++) {
		char path[600];
		void *mapped;
		FILE *out;

		if (res[i].kind != 'u')
			continue;
		CHECK("map readback", ID3D12Resource_Map(back[i], 0, NULL, &mapped));
		snprintf(path, sizeof(path), "%s-u%u.bin", argv[4], res[i].reg);
		out = fopen(path, "wb");
		if (!out) {
			printf("%s could not be written\n", path);
			return 1;
		}
		fwrite(mapped, 1, res[i].bytes, out);
		fclose(out);
		ID3D12Resource_Unmap(back[i], 0, NULL);
	}
	return 0;
}
