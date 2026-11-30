// SPDX-License-Identifier: MIT
//
// WDDM Direct3D 12 heaps, committed/placed/opened resources, MapHeap, and
// kernel allocations (surface-backed for primary/shared swapchain buffers).

#include "umd12.h"

#define BYTES_PER_PIXEL 4

static UMD12_DEVICE *dev_of(D3D12DDI_HDEVICE h)
{
	return h.pDrvPrivate;
}

static UINT64 align_up64(UINT64 v, UINT64 a)
{
	return a > 1 ? (v + a - 1) & ~(a - 1) : v;
}

static D3D12_RESOURCE_FLAGS translate_res_flags(D3D12DDI_RESOURCE_FLAGS_0003 f,
						D3D12DDI_RESOURCE_TYPE rt)
{
	D3D12_RESOURCE_FLAGS out = D3D12_RESOURCE_FLAG_NONE;

	if (f & D3D12DDI_RESOURCE_FLAG_0003_RENDER_TARGET)
		out |= D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
	if (f & D3D12DDI_RESOURCE_FLAG_0003_DEPTH_STENCIL)
		out |= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
	if (f & D3D12DDI_RESOURCE_FLAG_0003_CROSS_ADAPTER)
		out |= D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER;
	// D3D12Core sets SIMULTANEOUS_ACCESS on DDI buffer descs, which the API rejects.
	if ((f & D3D12DDI_RESOURCE_FLAG_0003_SIMULTANEOUS_ACCESS) && rt != D3D12DDI_RT_BUFFER)
		out |= D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS;
	if (f & D3D12DDI_RESOURCE_FLAG_0022_UNORDERED_ACCESS)
		out |= D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
	if ((f & D3D12DDI_RESOURCE_FLAG_0003_DEPTH_STENCIL) &&
	    !(f & D3D12DDI_RESOURCE_FLAG_0003_SHADER_RESOURCE))
		out |= D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE;
	return out;
}

static void translate_res_desc(const D3D12DDIARG_CREATERESOURCE_0003 *ddi, D3D12_RESOURCE_DESC *out)
{
	umd_zero(out, sizeof(*out));
	switch (ddi->ResourceType) {
	case D3D12DDI_RT_BUFFER:
		out->Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
		out->Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
		break;
	case D3D12DDI_RT_TEXTURE1D:
		out->Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE1D;
		break;
	case D3D12DDI_RT_TEXTURE2D:
		out->Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
		break;
	case D3D12DDI_RT_TEXTURE3D:
		out->Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D;
		break;
	default:
		out->Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
		break;
	}
	out->Alignment = 0;
	out->Width = ddi->Width;
	out->Height = ddi->Height ? ddi->Height : 1;
	out->DepthOrArraySize = ddi->DepthOrArraySize ? ddi->DepthOrArraySize : 1;
	out->MipLevels = ddi->MipLevels ? ddi->MipLevels : 1;
	out->Format = ddi->Format;
	out->SampleDesc = ddi->SampleDesc;
	if (!out->SampleDesc.Count)
		out->SampleDesc.Count = 1;
	if (out->Dimension != D3D12_RESOURCE_DIMENSION_BUFFER)
		out->Layout = (ddi->Layout == D3D12DDI_TL_ROW_MAJOR)
			      ? D3D12_TEXTURE_LAYOUT_ROW_MAJOR : D3D12_TEXTURE_LAYOUT_UNKNOWN;
	out->Flags = translate_res_flags(ddi->Flags, ddi->ResourceType);
}

static void translate_heap_desc(const D3D12DDIARG_CREATEHEAP_0001 *ddi, D3D12_HEAP_DESC *out)
{
	umd_zero(out, sizeof(*out));
	out->SizeInBytes = ddi->ByteSize;
	out->Alignment = ddi->Alignment ? ddi->Alignment : D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT;
	if (ddi->CPUPageProperty == D3D12DDI_CPU_PAGE_PROPERTY_WRITE_COMBINE)
		out->Properties.Type = D3D12_HEAP_TYPE_UPLOAD;
	else if (ddi->CPUPageProperty == D3D12DDI_CPU_PAGE_PROPERTY_WRITE_BACK)
		out->Properties.Type = D3D12_HEAP_TYPE_READBACK;
	else
		out->Properties.Type = D3D12_HEAP_TYPE_DEFAULT;
	out->Properties.CreationNodeMask = 1;
	out->Properties.VisibleNodeMask = 1;
	if ((ddi->Flags & (D3D12DDI_HEAP_FLAG_NON_RT_DS_TEXTURES |
			   D3D12DDI_HEAP_FLAG_BUFFERS |
			   D3D12DDI_HEAP_FLAG_RT_DS_TEXTURES)) == D3D12DDI_HEAP_FLAG_BUFFERS)
		out->Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS;
	else if ((ddi->Flags & (D3D12DDI_HEAP_FLAG_NON_RT_DS_TEXTURES |
				D3D12DDI_HEAP_FLAG_BUFFERS |
				D3D12DDI_HEAP_FLAG_RT_DS_TEXTURES)) == D3D12DDI_HEAP_FLAG_NON_RT_DS_TEXTURES)
		out->Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES;
	else if ((ddi->Flags & (D3D12DDI_HEAP_FLAG_NON_RT_DS_TEXTURES |
				D3D12DDI_HEAP_FLAG_BUFFERS |
				D3D12DDI_HEAP_FLAG_RT_DS_TEXTURES)) == D3D12DDI_HEAP_FLAG_RT_DS_TEXTURES)
		out->Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES;
	else
		out->Flags = D3D12_HEAP_FLAG_ALLOW_ALL_BUFFERS_AND_TEXTURES;
}

static BOOL fits_surface12(const D3D12_RESOURCE_DESC *rd, BOOL primary)
{
	return rd->Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D &&
	       rd->MipLevels <= 1 && rd->DepthOrArraySize <= 1 && rd->SampleDesc.Count <= 1 &&
	       (rd->Format == DXGI_FORMAT_B8G8R8A8_UNORM ||
		rd->Format == DXGI_FORMAT_B8G8R8X8_UNORM ||
		rd->Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB ||
		rd->Format == DXGI_FORMAT_B8G8R8A8_TYPELESS ||
		rd->Format == DXGI_FORMAT_A8_UNORM ||
		rd->Format == DXGI_FORMAT_R8_UNORM ||
		(!primary && (rd->Format == DXGI_FORMAT_R8G8B8A8_UNORM ||
			      rd->Format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB ||
			      rd->Format == DXGI_FORMAT_R8G8B8A8_TYPELESS)));
}

static HRESULT allocate_kernel12(UMD12_DEVICE *dev, UMD12_RESOURCE *r, BOOL shared)
{
	struct ruxnwddm_alloc_info info;
	D3D12DDI_ALLOCATION_INFO_0022 ai;
	D3D12DDICB_ALLOCATE_0022 cb;
	HRESULT hr;

	if (!dev->core || !dev->core->pfnAllocateCb)
		return S_OK;
	umd_zero(&info, sizeof(info));
	info.magic = RUXNWDDM_UMD_MAGIC;
	info.kind = r->desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER
		    ? RUXNWDDM_ALLOC_BUFFER : RUXNWDDM_ALLOC_TEXTURE;
	info.flags = (r->primary ? RUXNWDDM_ALLOC_PRIMARY : 0) |
		     (shared ? RUXNWDDM_ALLOC_SHARED : 0) |
		     (r->surface_token ? RUXNWDDM_ALLOC_SURFACE : 0);
	info.format = r->desc.Format;
	info.width = (UINT)r->desc.Width;
	info.height = r->desc.Height ? r->desc.Height : 1;
	info.pitch = RUXNWDDM_SURFACE_WIDTH(info.width) * BYTES_PER_PIXEL;
	info.size = (UINT64)info.width * info.height *
		    (r->desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER ? 1 : BYTES_PER_PIXEL);
	if (!info.size)
		info.size = BYTES_PER_PIXEL;
	info.surface_token = r->surface_token;

	umd_zero(&ai, sizeof(ai));
	ai.pPrivateDriverData = &info;
	ai.PrivateDriverDataSize = sizeof(info);
	if (r->primary) {
		ai.Flags |= D3D12DDI_ALLOCATION_INFO_FLAGS_0022_PRIMARY;
		ai.VidPnSourceId = 0;
	}
	umd_zero(&cb, sizeof(cb));
	cb.hResource = r->runtime.handle;
	cb.NumAllocations = 1;
	cb.pAllocationInfo = &ai;
	{
		D3D12DDI_HRTDEVICE hrt = { dev->runtime.handle };

		hr = dev->core->pfnAllocateCb(hrt, &cb);
	}
	if (SUCCEEDED(hr)) {
		r->allocation = ai.hAllocation;
		r->kernel_resource = cb.hKMResource;
	}
	umd_log("umd12 AllocateCb hr/token", ((ULONG64)(ULONG)hr << 32) | (ULONG)(r->surface_token & 0xffffffffu));
	return hr;
}

static void APIENTRY check_res_alloc_info12(D3D12DDI_HDEVICE h,
					    const D3D12DDIARG_CREATERESOURCE_0003 *res,
					    D3D12DDI_RESOURCE_OPTIMIZATION_FLAGS flags,
					    UINT32 align_rest, UINT node_mask,
					    D3D12DDI_RESOURCE_ALLOCATION_INFO_0022 *out)
{
	UMD12_DEVICE *dev = dev_of(h);
	D3D12_RESOURCE_DESC rd;
	D3D12_RESOURCE_ALLOCATION_INFO rai;

	UNREFERENCED_PARAMETER(flags);
	UNREFERENCED_PARAMETER(align_rest);
	if (!out)
		return;
	umd_zero(out, sizeof(*out));
	if (!res)
		return;
	translate_res_desc(res, &rd);
	ID3D12Device_GetResourceAllocationInfo(dev->inner, &rai, node_mask ? node_mask : 1, 1, &rd);
	out->ResourceDataSize = rai.SizeInBytes;
	out->ResourceDataAlignment = (UINT32)rai.Alignment;
	out->Layout = res->ResourceType == D3D12DDI_RT_BUFFER
		      ? D3D12DDI_TL_ROW_MAJOR : D3D12DDI_TL_UNDEFINED;
}

static void APIENTRY check_existing_res_alloc_info12(D3D12DDI_HDEVICE h, D3D12DDI_HRESOURCE hres,
						     D3D12DDI_RESOURCE_ALLOCATION_INFO_0022 *out)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_RESOURCE *r = hres.pDrvPrivate;
	D3D12_RESOURCE_ALLOCATION_INFO rai;

	if (!out)
		return;
	umd_zero(out, sizeof(*out));
	if (!r)
		return;
	ID3D12Device_GetResourceAllocationInfo(dev->inner, &rai, 1, 1, &r->desc);
	out->ResourceDataSize = rai.SizeInBytes;
	out->ResourceDataAlignment = (UINT32)rai.Alignment;
	out->Layout = r->desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER
		      ? D3D12DDI_TL_ROW_MAJOR : D3D12DDI_TL_UNDEFINED;
}

static void APIENTRY check_subresource_info12(D3D12DDI_HDEVICE h, D3D12DDI_HRESOURCE hres,
					      UINT subresource, D3D12DDI_SUBRESOURCE_INFO *out)
{
	UMD12_RESOURCE *r = hres.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(subresource);
	if (!out)
		return;
	umd_zero(out, sizeof(*out));
	if (!r)
		return;
	out->RowStride = (UINT64)r->desc.Width * BYTES_PER_PIXEL;
	out->DepthStride = out->RowStride * (r->desc.Height ? r->desc.Height : 1);
}

static D3D12DDI_GPU_VIRTUAL_ADDRESS APIENTRY check_res_va12(D3D12DDI_HDEVICE h,
							    D3D12DDI_HRESOURCE hres)
{
	UMD12_RESOURCE *r = hres.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	if (r && r->inner && r->desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER)
		return ID3D12Resource_GetGPUVirtualAddress(r->inner);
	return 0;
}

static D3DKMT_HANDLE APIENTRY check_res_alloc_handle12(D3D12DDI_HDEVICE h, D3D10DDI_HRESOURCE hres)
{
	UMD12_RESOURCE *r = hres.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	return r ? r->allocation : 0;
}

static D3D12DDI_HEAP_AND_RESOURCE_SIZES APIENTRY calc_heap_res_sizes12(
	D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATEHEAP_0001 *heap_args,
	const D3D12DDIARG_CREATERESOURCE_0003 *res_args)
{
	D3D12DDI_HEAP_AND_RESOURCE_SIZES s;

	UNREFERENCED_PARAMETER(h);
	s.Heap = heap_args ? sizeof(UMD12_HEAP) : 0;
	s.Resource = res_args ? sizeof(UMD12_RESOURCE) : 0;
	return s;
}

static HRESULT create_committed_res(UMD12_DEVICE *dev, UMD12_HEAP *heap, UMD12_RESOURCE *r,
				    const D3D12DDIARG_CREATEHEAP_0001 *heap_args,
				    const D3D12DDIARG_CREATERESOURCE_0003 *res_args,
				    const D3D12DDI_CLEAR_VALUES *cv)
{
	D3D12_CLEAR_VALUE api_cv;
	const D3D12_CLEAR_VALUE *pcv = NULL;
	BOOL is_buf = (res_args->ResourceType == D3D12DDI_RT_BUFFER);
	BOOL primary = (heap_args->Flags & D3D12DDI_HEAP_FLAG_PRIMARY) != 0;
	BOOL shared = (heap_args->Flags & D3D12DDI_HEAP_FLAG_COHERENT_SYSTEMWIDE) != 0 ||
		      (res_args->Flags & D3D12DDI_RESOURCE_FLAG_0003_CROSS_ADAPTER) != 0 ||
		      (!is_buf &&
		       (res_args->Flags & D3D12DDI_RESOURCE_FLAG_0003_SIMULTANEOUS_ACCESS) != 0);
	BOOL need_kernel = primary || shared;
	HRESULT hr;

	r->primary = primary;
	if (cv && (res_args->Flags & (D3D12DDI_RESOURCE_FLAG_0003_RENDER_TARGET |
				      D3D12DDI_RESOURCE_FLAG_0003_DEPTH_STENCIL))) {
		api_cv.Format = cv->Format;
		umd_copy(api_cv.Color, cv->Color, sizeof(api_cv.Color));
		pcv = &api_cv;
	}
	umd12_lock(dev);
	if (need_kernel && fits_surface12(&r->desc, primary) &&
	    umd12_inner_surface_next((UINT)r->desc.Width, r->desc.Height)) {
		hr = ID3D12Device_CreateCommittedResource(
			dev->inner, &heap->desc.Properties, D3D12_HEAP_FLAG_NONE, &r->desc,
			umd12_res_states(res_args->InitialResourceState), pcv,
			&IID_ID3D12Resource, (void **)&r->inner);
		r->surface_token = umd12_inner_surface_token();
	} else {
		hr = ID3D12Device_CreateCommittedResource(
			dev->inner, &heap->desc.Properties, D3D12_HEAP_FLAG_NONE, &r->desc,
			umd12_res_states(res_args->InitialResourceState), pcv,
			&IID_ID3D12Resource, (void **)&r->inner);
	}
	umd12_unlock(dev);
	if (SUCCEEDED(hr)) {
		r->owns_inner = TRUE;
		heap->committed_res = r;
		if (need_kernel) {
			umd_log("umd12 CreateCommitted primary/shared/token",
				((ULONG64)primary << 48) | ((ULONG64)shared << 40) |
				(r->surface_token & 0xffffffffu));
			hr = allocate_kernel12(dev, r, shared);
		}
	}
	return hr;
}

static HRESULT create_placed_res(UMD12_DEVICE *dev, UMD12_HEAP *heap, UMD12_RESOURCE *r,
				 const D3D12DDIARG_CREATERESOURCE_0003 *res_args,
				 const D3D12DDI_CLEAR_VALUES *cv)
{
	D3D12_CLEAR_VALUE api_cv;
	const D3D12_CLEAR_VALUE *pcv = NULL;
	D3D12_RESOURCE_ALLOCATION_INFO rai;
	UINT64 off;
	HRESULT hr = E_FAIL;

	if (cv && (res_args->Flags & (D3D12DDI_RESOURCE_FLAG_0003_RENDER_TARGET |
				      D3D12DDI_RESOURCE_FLAG_0003_DEPTH_STENCIL))) {
		api_cv.Format = cv->Format;
		umd_copy(api_cv.Color, cv->Color, sizeof(api_cv.Color));
		pcv = &api_cv;
	}
	ID3D12Device_GetResourceAllocationInfo(dev->inner, &rai, 1, 1, &r->desc);
	off = align_up64(heap->next_offset, rai.Alignment);
	if (heap->inner && off + rai.SizeInBytes <= heap->desc.SizeInBytes) {
		hr = ID3D12Device_CreatePlacedResource(
			dev->inner, heap->inner, off, &r->desc,
			umd12_res_states(res_args->InitialResourceState), pcv,
			&IID_ID3D12Resource, (void **)&r->inner);
		if (SUCCEEDED(hr)) {
			heap->next_offset = off + rai.SizeInBytes;
			r->owns_inner = TRUE;
			return S_OK;
		}
	}
	// Fallback to committed resource on matching heap properties if heap suballocation is exhausted.
	hr = ID3D12Device_CreateCommittedResource(
		dev->inner, &heap->desc.Properties, D3D12_HEAP_FLAG_NONE, &r->desc,
		umd12_res_states(res_args->InitialResourceState), pcv,
		&IID_ID3D12Resource, (void **)&r->inner);
	if (SUCCEEDED(hr))
		r->owns_inner = TRUE;
	return hr;
}

static HRESULT APIENTRY create_heap_res12(D3D12DDI_HDEVICE h,
					  const D3D12DDIARG_CREATEHEAP_0001 *heap_args,
					  D3D12DDI_HHEAP hheap, D3D12DDI_HRTRESOURCE hrt,
					  const D3D12DDIARG_CREATERESOURCE_0003 *res_args,
					  const D3D12DDI_CLEAR_VALUES *cv,
					  D3D12DDI_HRESOURCE hres)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_HEAP *heap = hheap.pDrvPrivate;
	UMD12_RESOURCE *r = hres.pDrvPrivate;
	HRESULT hr = S_OK;

	if (heap && heap_args) {
		umd_zero(heap, sizeof(*heap));
		translate_heap_desc(heap_args, &heap->desc);
	}
	if (r && res_args) {
		umd_zero(r, sizeof(*r));
		r->heap = heap;
		r->runtime = hrt;
		translate_res_desc(res_args, &r->desc);
	}

	if (heap_args && res_args && heap && r) {
		if (heap->desc.Properties.Type == D3D12_HEAP_TYPE_UPLOAD ||
		    heap->desc.Properties.Type == D3D12_HEAP_TYPE_READBACK)
			r->desc.Flags &= ~(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS |
					   D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET |
					   D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL);
		hr = create_committed_res(dev, heap, r, heap_args, res_args, cv);
	} else if (heap_args && heap) {
		hr = ID3D12Device_CreateHeap(dev->inner, &heap->desc, &IID_ID3D12Heap,
					     (void **)&heap->inner);
	} else if (res_args && r && heap) {
		if (heap->desc.Properties.Type == D3D12_HEAP_TYPE_UPLOAD ||
		    heap->desc.Properties.Type == D3D12_HEAP_TYPE_READBACK)
			r->desc.Flags &= ~(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS |
					   D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET |
					   D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL);
		hr = create_placed_res(dev, heap, r, res_args, cv);
	} else {
		hr = E_INVALIDARG;
	}
	if (FAILED(hr)) {
		umd_log("umd12 CreateHeapAndResource failed", (ULONG)hr);
		if (heap_args)
			umd_log("umd12 CreateHeap flags/pool/cpu",
				((ULONG64)heap_args->Flags << 32) |
				((ULONG64)heap_args->MemoryPool << 16) |
				(ULONG)heap_args->CPUPageProperty);
		if (res_args)
			umd_log("umd12 CreateRes type/flags/state",
				((ULONG64)res_args->ResourceType << 48) |
				((ULONG64)res_args->Flags << 24) |
				(ULONG)(res_args->InitialResourceState & 0xffffffu));
	}
	return hr;
}

static void APIENTRY destroy_heap_res12(D3D12DDI_HDEVICE h, D3D12DDI_HHEAP hheap,
					 D3D12DDI_HRESOURCE hres)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_HEAP *heap = hheap.pDrvPrivate;
	UMD12_RESOURCE *r = hres.pDrvPrivate;

	if (r) {
		if (r->allocation && dev && dev->core && dev->core->pfnDeallocateCb) {
			D3D12DDICB_DEALLOCATE_0022 de;
			D3D12DDI_HRTDEVICE hrt = { dev->runtime.handle };

			umd_zero(&de, sizeof(de));
			if (r->runtime.handle) {
				de.hResource = r->runtime.handle;
			} else {
				de.NumAllocations = 1;
				de.HandleList = &r->allocation;
			}
			dev->core->pfnDeallocateCb(hrt, &de);
			r->allocation = 0;
		}
		if (r->inner && r->owns_inner) {
			ID3D12Resource_Release(r->inner);
			r->inner = NULL;
		}
	}
	if (heap) {
		if (heap->mapped_buf) {
			ID3D12Resource_Release(heap->mapped_buf);
			heap->mapped_buf = NULL;
		}
		if (heap->inner) {
			ID3D12Heap_Release(heap->inner);
			heap->inner = NULL;
		}
	}
}

static HRESULT APIENTRY map_heap12(D3D12DDI_HDEVICE h, D3D12DDI_HHEAP hheap, void **data)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_HEAP *heap = hheap.pDrvPrivate;
	HRESULT hr;

	if (!heap || !data)
		return E_INVALIDARG;
	*data = NULL;
	if (heap->committed_res && heap->committed_res->inner) {
		hr = ID3D12Resource_Map(heap->committed_res->inner, 0, NULL, data);
		if (FAILED(hr))
			umd_log("umd12 MapHeap committed failed", (ULONG)hr);
		return hr;
	}
	if (heap->mapped) {
		heap->map_refs++;
		*data = heap->mapped;
		return S_OK;
	}
	if (heap->inner) {
		D3D12_RESOURCE_DESC bd;

		umd_zero(&bd, sizeof(bd));
		bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
		bd.Width = heap->desc.SizeInBytes ? heap->desc.SizeInBytes : 65536;
		bd.Height = 1;
		bd.DepthOrArraySize = 1;
		bd.MipLevels = 1;
		bd.SampleDesc.Count = 1;
		bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
		hr = ID3D12Device_CreatePlacedResource(
			dev->inner, heap->inner, 0, &bd,
			heap->desc.Properties.Type == D3D12_HEAP_TYPE_READBACK
			? D3D12_RESOURCE_STATE_COPY_DEST : D3D12_RESOURCE_STATE_GENERIC_READ,
			NULL, &IID_ID3D12Resource, (void **)&heap->mapped_buf);
		if (SUCCEEDED(hr) && heap->mapped_buf) {
			hr = ID3D12Resource_Map(heap->mapped_buf, 0, NULL, &heap->mapped);
			if (SUCCEEDED(hr)) {
				heap->map_refs = 1;
				*data = heap->mapped;
				return S_OK;
			}
		}
		return hr;
	}
	return E_FAIL;
}

static void APIENTRY unmap_heap12(D3D12DDI_HDEVICE h, D3D12DDI_HHEAP hheap)
{
	UMD12_HEAP *heap = hheap.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	if (!heap)
		return;
	if (heap->committed_res && heap->committed_res->inner) {
		ID3D12Resource_Unmap(heap->committed_res->inner, 0, NULL);
		return;
	}
	if (heap->mapped_buf && heap->map_refs > 0 && --heap->map_refs == 0) {
		ID3D12Resource_Unmap(heap->mapped_buf, 0, NULL);
		heap->mapped = NULL;
	}
}

static D3D12DDI_HEAP_AND_RESOURCE_SIZES APIENTRY calc_opened_sizes12(
	D3D12DDI_HDEVICE h, const D3D12DDIARG_OPENHEAP_0003 *args)
{
	D3D12DDI_HEAP_AND_RESOURCE_SIZES s;

	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	s.Heap = sizeof(UMD12_HEAP);
	s.Resource = sizeof(UMD12_RESOURCE);
	return s;
}

static HRESULT APIENTRY open_heap_res12(D3D12DDI_HDEVICE h, const D3D12DDIARG_OPENHEAP_0003 *args,
					D3D12DDI_HHEAP hheap, D3D12DDI_HRTRESOURCE hrt,
					D3D12DDI_HRESOURCE hres)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_HEAP *heap = hheap.pDrvPrivate;
	UMD12_RESOURCE *r = hres.pDrvPrivate;
	const struct ruxnwddm_alloc_info *info = NULL;

	if (!args || !r)
		return E_INVALIDARG;
	if (heap)
		umd_zero(heap, sizeof(*heap));
	umd_zero(r, sizeof(*r));
	r->heap = heap;
	r->runtime = hrt;
	if (args->NumAllocations && args->pOpenAllocationInfo) {
		r->allocation = args->pOpenAllocationInfo[0].hAllocation;
		if (args->pOpenAllocationInfo[0].pPrivateDriverData &&
		    args->pOpenAllocationInfo[0].PrivateDriverDataSize >= sizeof(*info))
			info = args->pOpenAllocationInfo[0].pPrivateDriverData;
	}
	if (!info && args->pPrivateDriverData && args->PrivateDriverDataSize >= sizeof(*info))
		info = args->pPrivateDriverData;
	r->kernel_resource = args->hKMResource.handle;
	if (info && info->magic == RUXNWDDM_UMD_MAGIC && (info->flags & RUXNWDDM_ALLOC_SURFACE) &&
	    info->surface_token) {
		D3D12_HEAP_PROPERTIES hp = { D3D12_HEAP_TYPE_DEFAULT, 0, 0, 1, 1 };
		D3D12_RESOURCE_DESC rd;
		HRESULT hr;

		umd_zero(&rd, sizeof(rd));
		rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
		rd.Width = info->width;
		rd.Height = info->height;
		rd.DepthOrArraySize = 1;
		rd.MipLevels = 1;
		rd.Format = info->format ? (DXGI_FORMAT)info->format : DXGI_FORMAT_B8G8R8A8_UNORM;
		rd.SampleDesc.Count = 1;
		rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS;
		r->desc = rd;
		r->surface_token = info->surface_token;
		umd12_lock(dev);
		if (umd12_inner_surface_import_next(info->surface_token, info->width, info->height)) {
			hr = ID3D12Device_CreateCommittedResource(
				dev->inner, &hp, D3D12_HEAP_FLAG_NONE, &rd,
				umd12_res_states(args->InitialResourceState), NULL,
				&IID_ID3D12Resource, (void **)&r->inner);
			if (SUCCEEDED(hr))
				r->owns_inner = TRUE;
		}
		umd12_unlock(dev);
	}
	return S_OK;
}

static HRESULT APIENTRY make_resident12(D3D12DDI_HDEVICE h, D3D12DDIARG_MAKERESIDENT_0001 *args)
{
	UMD12_DEVICE *dev = dev_of(h);
	D3DKMT_HANDLE handles[64];
	UINT i, n = 0;

	if (!args || !args->NumObjects || !args->pObjects)
		return S_OK;
	for (i = 0; i < args->NumObjects && n < ARRAYSIZE(handles); i++) {
		if (args->pObjects[i].Type == D3D12DDI_HT_0012_RESOURCE) {
			UMD12_RESOURCE *r = args->pObjects[i].Handle;

			if (r && r->allocation)
				handles[n++] = r->allocation;
		} else if (args->pObjects[i].Type == D3D12DDI_HT_HEAP) {
			UMD12_HEAP *heap = args->pObjects[i].Handle;
			D3DKMT_HANDLE al = heap ? (heap->committed_res ? heap->committed_res->allocation
								      : heap->allocation) : 0;

			if (al)
				handles[n++] = al;
		}
	}
	if (!n || !dev->core || !dev->core->pfnMakeResidentCb || !args->NumAdapters ||
	    !args->pRTPagingQueue)
		return S_OK;
	{
		D3DDDI_MAKERESIDENT mr;
		D3D12DDI_HRTDEVICE hrt = { dev->runtime.handle };
		HRESULT hr;

		umd_zero(&mr, sizeof(mr));
		mr.NumAllocations = n;
		mr.AllocationList = handles;
		mr.Flags = args->Flags;
		hr = dev->core->pfnMakeResidentCb(hrt, args->pRTPagingQueue[0], &mr);
		if (hr == E_PENDING) {
			if (args->pPagingFenceValue)
				args->pPagingFenceValue[0] = mr.PagingFenceValue;
			args->WaitMask = 1;
		} else if (FAILED(hr)) {
			umd_log("umd12 MakeResident failed", (ULONG)hr);
		}
		return hr;
	}
}

static HRESULT APIENTRY evict12(D3D12DDI_HDEVICE h, const D3D12DDIARG_EVICT *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return S_OK;
}

static HRESULT APIENTRY offer_resources12(D3D12DDI_HDEVICE h,
					  const D3D12DDIARG_OFFERRESOURCES *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return S_OK;
}

static HRESULT APIENTRY reclaim_resources12(D3D12DDI_HDEVICE h,
					    D3D12DDIARG_RECLAIMRESOURCES_0001 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return S_OK;
}

void umd12_fill_resource_funcs(D3D12DDI_DEVICE_FUNCS_CORE_0022 *f)
{
	f->pfnMapHeap = map_heap12;
	f->pfnUnmapHeap = unmap_heap12;
	f->pfnCalcPrivateHeapAndResourceSizes = calc_heap_res_sizes12;
	f->pfnCreateHeapAndResource = create_heap_res12;
	f->pfnDestroyHeapAndResource = destroy_heap_res12;
	f->pfnMakeResident = make_resident12;
	f->pfnEvict = evict12;
	f->pfnCalcPrivateOpenedHeapAndResourceSizes = calc_opened_sizes12;
	f->pfnOpenHeapAndResource = open_heap_res12;
	f->pfnCheckResourceVirtualAddress = check_res_va12;
	f->pfnCheckResourceAllocationInfo = check_res_alloc_info12;
	f->pfnCheckSubresourceInfo = check_subresource_info12;
	f->pfnCheckExistingResourceAllocationInfo = check_existing_res_alloc_info12;
	f->pfnCheckResourceAllocationHandle = check_res_alloc_handle12;
	f->pfnOfferResources = offer_resources12;
	f->pfnReclaimResources = reclaim_resources12;
}
