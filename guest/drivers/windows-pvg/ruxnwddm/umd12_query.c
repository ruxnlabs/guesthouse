// SPDX-License-Identifier: MIT
//
// Queries and the smaller command-list calls of the newer tables.
//
// Queries are stand-ins written by ResolveQueryData here with a GPU copy
// from a buffer of fixed answers made once per device: occlusion queries
// answer visible (many samples, binary 1), so occlusion culling draws
// everything; pipeline and stream-output statistics are zeros. With
// RUXNUMD_OCCLUSION=real occlusion queries go to the inner DXMT device,
// which counts samples into visibility result buffers (parked: not right
// yet). Timestamps are the
// guest's performance counter when the command list recorded EndQuery,
// written by WriteBufferImmediate at the resolve: they increase, so an
// engine dividing by their differences is safe, but they time recording,
// not the GPU (the wire carries no GPU time).
//
// WriteBufferImmediate goes to DXMT's own (a blit of the values; markers
// are written like plain values). ResolveSubresourceRegion of a whole
// subresource becomes ResolveSubresource; a part of one is logged and left
// out. Depth bounds are not reported and ignored.

#include "umd12.h"

#define REGION_BYTES		65536	// one region of fixed answers
#define ANSWER_REGIONS		3
#define REGION_OCCLUSION	0	// UINT64 OCCLUSION_SAMPLES each
#define REGION_BINARY		1	// UINT64 1 each
#define REGION_ZERO		2
#define OCCLUSION_SAMPLES	0x10000ull

static UMD12_COMMAND_LIST *cl_of(D3D12DDI_HCOMMANDLIST h)
{
	return h.pDrvPrivate;
}

// The buffer of fixed answers, in an upload heap, written once.
HRESULT umd12_query_init(UMD12_DEVICE *dev)
{
	D3D12_HEAP_PROPERTIES hp = { D3D12_HEAP_TYPE_UPLOAD, D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
				     D3D12_MEMORY_POOL_UNKNOWN, 1, 1 };
	D3D12_RESOURCE_DESC rd;
	UINT64 *words;
	UINT i, per_region = REGION_BYTES / sizeof(UINT64);
	HRESULT hr;

	umd_zero(&rd, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
	rd.Width = (UINT64)REGION_BYTES * ANSWER_REGIONS;
	rd.Height = 1;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.SampleDesc.Count = 1;
	rd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
	hr = ID3D12Device_CreateCommittedResource(dev->inner, &hp, D3D12_HEAP_FLAG_NONE, &rd,
						  D3D12_RESOURCE_STATE_GENERIC_READ, NULL, &IID_ID3D12Resource,
						  (void **)&dev->query_answers);
	if (FAILED(hr))
		return umd12_ret("query answers buffer", hr);
	hr = ID3D12Resource_Map(dev->query_answers, 0, NULL, (void **)&words);
	if (FAILED(hr))
		return umd12_ret("query answers map", hr);
	for (i = 0; i < per_region; i++) {
		words[REGION_OCCLUSION * per_region + i] = OCCLUSION_SAMPLES;
		words[REGION_BINARY * per_region + i] = 1;
		words[REGION_ZERO * per_region + i] = 0;
	}
	ID3D12Resource_Unmap(dev->query_answers, 0, NULL);
	return S_OK;
}

void umd12_query_destroy(UMD12_DEVICE *dev)
{
	if (dev->query_answers) {
		ID3D12Resource_Release(dev->query_answers);
		dev->query_answers = NULL;
	}
}

static UINT element_bytes(D3D12DDI_QUERY_TYPE type, UINT *region)
{
	*region = REGION_ZERO;
	switch (type) {
	case D3D12DDI_QUERY_TYPE_OCCLUSION:
		*region = REGION_OCCLUSION;
		return sizeof(UINT64);
	case D3D12DDI_QUERY_TYPE_BINARY_OCCLUSION:
		*region = REGION_BINARY;
		return sizeof(UINT64);
	case D3D12DDI_QUERY_TYPE_TIMESTAMP:
		return sizeof(UINT64);
	case D3D12DDI_QUERY_TYPE_PIPELINE_STATISTICS:
		return sizeof(D3D12_QUERY_DATA_PIPELINE_STATISTICS);
	case D3D12DDI_QUERY_TYPE_PIPELINE_STATISTICS1:
		return sizeof(D3D12_QUERY_DATA_PIPELINE_STATISTICS1);
	case D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM0:
	case D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM1:
	case D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM2:
	case D3D12DDI_QUERY_TYPE_SO_STATISTICS_STREAM3:
		return sizeof(D3D12_QUERY_DATA_SO_STATISTICS);
	default:
		return 0;
	}
}

// Occlusion queries answer "visible" (many samples, binary 1) by default,
// the stand-in. RUXNUMD_OCCLUSION=real (or =raw) counts them through DXMT
// instead: parked, it is not yet right (pkg126 and pkg127 runs).
static BOOL is_occlusion(D3D12DDI_QUERY_TYPE type)
{
	static int real = -1;

	if (real < 0) {
		char value[16];
		DWORD n = GetEnvironmentVariableA("RUXNUMD_OCCLUSION", value, sizeof(value));

		real = (n == 4 && !lstrcmpiA(value, "real")) || (n == 3 && !lstrcmpiA(value, "raw"));
		umd_logf("umd12 occlusion queries: %s", UMD_S(real ? "counted (DXMT)" : "always visible (stand-in)"));
	}
	return real && (type == D3D12DDI_QUERY_TYPE_OCCLUSION || type == D3D12DDI_QUERY_TYPE_BINARY_OCCLUSION);
}

static void APIENTRY begin_query(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HQUERYHEAP hqh, D3D12DDI_QUERY_TYPE type,
				 UINT index)
{
	UMD12_COMMAND_LIST *cl = cl_of(hcl);
	UMD12_QUERY_HEAP *qh = hqh.pDrvPrivate;

	if (is_occlusion(type) && cl && cl->inner && qh && qh->inner)
		ID3D12GraphicsCommandList_BeginQuery(cl->inner, qh->inner, (D3D12_QUERY_TYPE)type, index);
}

static void APIENTRY end_query(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HQUERYHEAP hqh, D3D12DDI_QUERY_TYPE type,
			       UINT index)
{
	UMD12_QUERY_HEAP *qh = hqh.pDrvPrivate;
	LARGE_INTEGER now;

	if (is_occlusion(type) && cl_of(hcl) && cl_of(hcl)->inner && qh && qh->inner) {
		ID3D12GraphicsCommandList_EndQuery(cl_of(hcl)->inner, qh->inner, (D3D12_QUERY_TYPE)type, index);
		return;
	}
	if (!qh || !qh->stamps || index >= qh->count)
		return;
	QueryPerformanceCounter(&now);
	qh->stamps[index] = (UINT64)now.QuadPart;
}

// Timestamps: two 32-bit immediate writes per query, through DXMT's
// WriteBufferImmediate.
static void resolve_stamps(UMD12_COMMAND_LIST *cl, UMD12_QUERY_HEAP *qh, UINT start, UINT count,
			   UMD12_RESOURCE *dst, UINT64 offset)
{
	D3D12_WRITEBUFFERIMMEDIATE_PARAMETER *params;
	ID3D12GraphicsCommandList2 *cl2 = NULL;
	D3D12_GPU_VIRTUAL_ADDRESS va;
	UINT i;

	if (start >= qh->count)
		return;
	if (count > qh->count - start)
		count = qh->count - start;
	params = umd_alloc((SIZE_T)count * 2 * sizeof(*params));
	if (!params)
		return;
	va = ID3D12Resource_GetGPUVirtualAddress(dst->inner) + offset;
	for (i = 0; i < count; i++) {
		UINT64 v = qh->stamps[start + i];

		params[2 * i].Dest = va + (UINT64)i * 8;
		params[2 * i].Value = (UINT)v;
		params[2 * i + 1].Dest = va + (UINT64)i * 8 + 4;
		params[2 * i + 1].Value = (UINT)(v >> 32);
	}
	if (SUCCEEDED(ID3D12GraphicsCommandList_QueryInterface(cl->inner, &IID_ID3D12GraphicsCommandList2,
							       (void **)&cl2))) {
		ID3D12GraphicsCommandList2_WriteBufferImmediate(cl2, count * 2, params, NULL);
		ID3D12GraphicsCommandList2_Release(cl2);
	}
	umd_free(params);
}

static void APIENTRY resolve_query(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HQUERYHEAP hqh, D3D12DDI_QUERY_TYPE type,
				   UINT start, UINT count, D3D12DDI_HRESOURCE hdst, UINT64 offset)
{
	UMD12_COMMAND_LIST *cl = cl_of(hcl);
	UMD12_QUERY_HEAP *qh = hqh.pDrvPrivate;
	UMD12_RESOURCE *dst = hdst.pDrvPrivate;
	UINT region, bytes = element_bytes(type, &region);
	UINT64 left = (UINT64)bytes * count;

	if (!cl || !cl->inner || !dst || !dst->inner || !cl->dev->query_answers)
		return;
	if (!bytes) {
		umd_logf("umd12 ResolveQueryData: query type %u not answered", (ULONG64)type);
		return;
	}
	if (is_occlusion(type) && qh && qh->inner) {
		ID3D12GraphicsCommandList_ResolveQueryData(cl->inner, qh->inner, (D3D12_QUERY_TYPE)type, start, count,
							   dst->inner, offset);
		return;
	}
	if (type == D3D12DDI_QUERY_TYPE_TIMESTAMP && qh && qh->stamps) {
		resolve_stamps(cl, qh, start, count, dst, offset);
		return;
	}
	while (left) {
		UINT64 chunk = left < REGION_BYTES ? left : REGION_BYTES;

		ID3D12GraphicsCommandList_CopyBufferRegion(cl->inner, dst->inner, offset, cl->dev->query_answers,
							   (UINT64)region * REGION_BYTES, chunk);
		offset += chunk;
		left -= chunk;
	}
}

static void APIENTRY write_buffer_immediate(D3D12DDI_HCOMMANDLIST hcl, UINT count,
					    const D3D12DDI_WRITEBUFFERIMMEDIATE_PARAMETER_0032 *params,
					    const D3D12DDI_WRITEBUFFERIMMEDIATE_MODE_0032 *modes)
{
	UMD12_COMMAND_LIST *cl = cl_of(hcl);
	ID3D12GraphicsCommandList2 *cl2 = NULL;

	_Static_assert(sizeof(D3D12DDI_WRITEBUFFERIMMEDIATE_PARAMETER_0032) ==
		       sizeof(D3D12_WRITEBUFFERIMMEDIATE_PARAMETER), "write-immediate layout");
	if (!cl || !cl->inner || !params)
		return;
	if (FAILED(ID3D12GraphicsCommandList_QueryInterface(cl->inner, &IID_ID3D12GraphicsCommandList2,
							     (void **)&cl2))) {
		umd_logf("umd12 WriteBufferImmediate: inner list has no ID3D12GraphicsCommandList2");
		return;
	}
	ID3D12GraphicsCommandList2_WriteBufferImmediate(cl2, count,
							(const D3D12_WRITEBUFFERIMMEDIATE_PARAMETER *)params,
							(const D3D12_WRITEBUFFERIMMEDIATE_MODE *)modes);
	ID3D12GraphicsCommandList2_Release(cl2);
}

static void APIENTRY resolve_region(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HRESOURCE hdst, UINT dst_sub,
				    UINT dst_x, UINT dst_y, D3D12DDI_HRESOURCE hsrc, UINT src_sub,
				    D3D12DDI_RECT *src_rect, DXGI_FORMAT format, D3D12DDI_RESOLVE_MODE mode)
{
	UMD12_COMMAND_LIST *cl = cl_of(hcl);
	UMD12_RESOURCE *dst = hdst.pDrvPrivate, *src = hsrc.pDrvPrivate;
	BOOL whole;

	if (!cl || !cl->inner || !dst || !dst->inner || !src || !src->inner)
		return;
	whole = !dst_x && !dst_y &&
		(!src_rect || (!src_rect->left && !src_rect->top && (UINT64)src_rect->right >= src->desc.Width &&
			       (UINT)src_rect->bottom >= src->desc.Height));
	if (whole && (mode == D3D12DDI_RESOLVE_MODE_AVERAGE || mode == D3D12DDI_RESOLVE_MODE_DECOMPRESS)) {
		ID3D12GraphicsCommandList_ResolveSubresource(cl->inner, dst->inner, dst_sub, src->inner, src_sub,
							     format);
		return;
	}
	umd_logf("umd12 ResolveSubresourceRegion: part of a subresource or mode %u, left out", (ULONG64)mode);
}

static void APIENTRY set_depth_bounds(D3D12DDI_HCOMMANDLIST hcl, FLOAT min, FLOAT max)
{
	UNREFERENCED_PARAMETER(hcl);
	UNREFERENCED_PARAMETER(min);
	UNREFERENCED_PARAMETER(max);
}

void umd12_fill_queries(D3D12DDI_COMMAND_LIST_FUNCS_3D_0022 *f)
{
	f->pfnBeginQuery = begin_query;
	f->pfnEndQuery = end_query;
	f->pfnResolveQueryData = resolve_query;
}

void umd12_fill_cmdlist_extras_0074(D3D12DDI_COMMAND_LIST_FUNCS_3D_0074 *f)
{
	f->pfnWriteBufferImmediate = write_buffer_immediate;
	f->pfnResourceResolveSubresourceRegion = resolve_region;
	f->pfnOMSetDepthBounds = set_depth_bounds;
}
