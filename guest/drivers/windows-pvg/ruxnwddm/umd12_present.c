// SPDX-License-Identifier: MIT
//
// WDDM Direct3D 12 present, blt, and DXGI DDI callbacks: forwards DXGI
// swapchain presents cleanly to the inner surface and returns zero-copy
// kernel allocations to d3d12core/dxgkrnl.

#include "umd12.h"

void APIENTRY umd12_cl_blt(D3D12DDI_HCOMMANDLIST hcl, const D3D12DDIARG_BLT *args)
{
	UMD12_COMMAND_LIST *cl = hcl.pDrvPrivate;
	UMD12_RESOURCE *dst, *src;

	if (!cl || !cl->inner || !args)
		return;
	dst = args->hDstResource.pDrvPrivate;
	src = args->hSrcResource.pDrvPrivate;
	if (dst && dst->inner && src && src->inner && dst != src)
		ID3D12GraphicsCommandList_CopyResource(cl->inner, dst->inner, src->inner);
}

void APIENTRY umd12_cl_present(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HCOMMANDQUEUE hq,
			       const D3D12DDIARG_PRESENT_0001 *args,
			       D3D12DDI_PRESENT_0003 *out)
{
	UMD12_COMMAND_LIST *cl = hcl.pDrvPrivate;
	UMD12_COMMAND_QUEUE *q = hq.pDrvPrivate;
	UMD12_RESOURCE *src = NULL, *dst = NULL;

	if (!out)
		return;
	umd_zero(out, sizeof(*out));
	if (args && args->SurfacesToPresent && args->phSurfacesToPresent)
		src = args->phSurfacesToPresent[0].hSurface.pDrvPrivate;
	if (args)
		dst = args->hDstResource.pDrvPrivate;

	if (dst && dst->inner && src && src->inner && dst != src && cl && cl->inner) {
		ID3D12GraphicsCommandList_CopyResource(cl->inner, dst->inner, src->inner);
		cl->has_present = TRUE;
		out->AddedGpuWork = TRUE;
	} else {
		umd12_queue_drain(q);
		out->AddedGpuWork = FALSE;
	}
	out->hSrcAllocation = src ? src->allocation : 0;
	out->hDstAllocation = dst ? dst->allocation : 0;
	out->hContext = q ? q->kernel_ctx : NULL;
	umd_log("umd12 cl Present src/dst/added",
		((ULONG64)(src ? src->allocation : 0) << 32) |
		((ULONG64)(dst ? dst->allocation : 0) << 8) |
		(out->AddedGpuWork ? 1ULL : 0ULL));
}

static UMD12_DEVICE *dxgi_dev12(DXGI_DDI_HDEVICE h)
{
	return (UMD12_DEVICE *)h;
}

static HRESULT APIENTRY dxgi_present12(DXGI_DDI_ARG_PRESENT *args)
{
	UMD12_DEVICE *dev = dxgi_dev12(args->hDevice);
	UMD12_RESOURCE *src = (UMD12_RESOURCE *)args->hSurfaceToPresent;
	UMD12_RESOURCE *dst = (UMD12_RESOURCE *)args->hDstResource;
	D3DDDICB_PRESENT cb;

	if (!dev || !dev->kt || !dev->kt->pfnPresentCb)
		return E_FAIL;
	umd12_queue_drain(dev->last_queue);
	umd_zero(&cb, sizeof(cb));
	cb.hSrcAllocation = src ? src->allocation : 0;
	cb.hDstAllocation = dst ? dst->allocation : 0;
	cb.hContext = dev->last_queue ? dev->last_queue->kernel_ctx : NULL;
	return dev->kt->pfnPresentCb((HANDLE)dev->runtime.handle, &cb);
}

static HRESULT APIENTRY dxgi_present1_12(DXGI_DDI_ARG_PRESENT1 *args)
{
	UMD12_DEVICE *dev = dxgi_dev12(args->hDevice);
	UMD12_RESOURCE *src = NULL;
	UMD12_RESOURCE *dst = (UMD12_RESOURCE *)args->hDstResource;
	D3DDDICB_PRESENT cb;

	if (!dev || !dev->kt || !dev->kt->pfnPresentCb)
		return E_FAIL;
	if (args->SurfacesToPresent && args->phSurfacesToPresent)
		src = (UMD12_RESOURCE *)args->phSurfacesToPresent[0].hSurface;
	umd12_queue_drain(dev->last_queue);
	umd_zero(&cb, sizeof(cb));
	cb.hSrcAllocation = src ? src->allocation : 0;
	cb.hDstAllocation = dst ? dst->allocation : 0;
	cb.hContext = dev->last_queue ? dev->last_queue->kernel_ctx : NULL;
	return dev->kt->pfnPresentCb((HANDLE)dev->runtime.handle, &cb);
}

static HRESULT APIENTRY dxgi_rotate12(DXGI_DDI_ARG_ROTATE_RESOURCE_IDENTITIES *args)
{
	UMD12_RESOURCE first;
	UINT i;

	if (!args || args->Resources < 2)
		return S_OK;
	first = *(UMD12_RESOURCE *)args->pResources[0];
	for (i = 0; i + 1 < args->Resources; i++) {
		UMD12_RESOURCE *to = (UMD12_RESOURCE *)args->pResources[i];
		const UMD12_RESOURCE *from = (const UMD12_RESOURCE *)args->pResources[i + 1];

		to->allocation = from->allocation;
		to->kernel_resource = from->kernel_resource;
		to->inner = from->inner;
		to->surface_token = from->surface_token;
	}
	{
		UMD12_RESOURCE *last = (UMD12_RESOURCE *)args->pResources[i];

		last->allocation = first.allocation;
		last->kernel_resource = first.kernel_resource;
		last->inner = first.inner;
		last->surface_token = first.surface_token;
	}
	return S_OK;
}

static HRESULT APIENTRY dxgi_set_display_mode12(DXGI_DDI_ARG_SETDISPLAYMODE *args)
{
	UMD12_DEVICE *dev = dxgi_dev12(args->hDevice);
	UMD12_RESOURCE *r = (UMD12_RESOURCE *)args->hResource;
	D3DDDICB_SETDISPLAYMODE cb;

	if (!dev || !r || !r->allocation || !dev->kt || !dev->kt->pfnSetDisplayModeCb)
		return E_INVALIDARG;
	umd_zero(&cb, sizeof(cb));
	cb.hPrimaryAllocation = r->allocation;
	return dev->kt->pfnSetDisplayModeCb((HANDLE)dev->runtime.handle, &cb);
}

static HRESULT APIENTRY dxgi_query_residency12(DXGI_DDI_ARG_QUERYRESOURCERESIDENCY *args)
{
	UINT i;

	for (i = 0; i < args->Resources; i++)
		args->pStatus[i] = DXGI_DDI_RESIDENCY_FULLY_RESIDENT;
	return S_OK;
}

static HRESULT APIENTRY dxgi_gamma_caps12(DXGI_DDI_ARG_GET_GAMMA_CONTROL_CAPS *args)
{
	DXGI_GAMMA_CONTROL_CAPABILITIES *c = args->pGammaCapabilities;

	umd_zero(c, sizeof(*c));
	c->MaxConvertedValue = 1.0f;
	return S_OK;
}

static HRESULT APIENTRY dxgi_overlay_caps12(DXGI_DDI_ARG_GETMULTIPLANEOVERLAYCAPS *args)
{
	args->MultiplaneOverlayCaps.MaxPlanes = 1;
	args->MultiplaneOverlayCaps.NumCapabilityGroups = 1;
	return S_OK;
}

static HRESULT APIENTRY dxgi_overlay_group_caps12(
	DXGI_DDI_ARG_GETMULTIPLANEOVERLAYGROUPCAPS *args)
{
	DXGI_DDI_MULTIPLANE_OVERLAY_GROUP_CAPS *c = &args->MultiplaneOverlayGroupCaps;

	if (args->GroupIndex != 0)
		return E_INVALIDARG;
	umd_zero(c, sizeof(*c));
	c->NumPlanes = 1;
	c->MaxStretchFactor = 1.0f;
	c->MaxShrinkFactor = 1.0f;
	c->OverlayCaps = DXGI_DDI_MULTIPLANE_OVERLAY_FEATURE_CAPS_RGB;
	return S_OK;
}

void umd12_fill_dxgi(void *table, SIZE_T bytes)
{
	DXGI_DDI_BASE_FUNCTIONS *f = table;

	if (!table || !bytes)
		return;
	umd_fill_dxgi_stubs(table, bytes);
	f->pfnPresent = dxgi_present12;
	f->pfnRotateResourceIdentities = dxgi_rotate12;
	f->pfnSetDisplayMode = dxgi_set_display_mode12;
	f->pfnQueryResourceResidency = dxgi_query_residency12;
	f->pfnGetGammaCaps = dxgi_gamma_caps12;
	if (bytes >= RTL_SIZEOF_THROUGH_FIELD(DXGI1_3_DDI_BASE_FUNCTIONS, pfnPresent1))
		((DXGI1_3_DDI_BASE_FUNCTIONS *)table)->pfnPresent1 = dxgi_present1_12;
	if (bytes >= RTL_SIZEOF_THROUGH_FIELD(DXGI1_3_DDI_BASE_FUNCTIONS, pfnGetMultiplaneOverlayCaps)) {
		((DXGI1_3_DDI_BASE_FUNCTIONS *)table)->pfnGetMultiplaneOverlayCaps = dxgi_overlay_caps12;
		((DXGI1_3_DDI_BASE_FUNCTIONS *)table)->pfnGetMultiplaneOverlayGroupCaps =
			dxgi_overlay_group_caps12;
	}
}
