// SPDX-License-Identifier: MIT
// Direct3D 12 fence DDI lifecycle callbacks. Included by umd12_device.c.

static SIZE_T APIENTRY calc_fence_size12(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_FENCE *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UMD12_FENCE);
}

static HRESULT APIENTRY create_fence12(D3D12DDI_HDEVICE h, D3D12DDI_HFENCE hf,
				       const D3D12DDIARG_CREATE_FENCE *args)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_FENCE *f = hf.pDrvPrivate;

	if (!f || !args || !args->FenceCount || !args->Fences)
		return umd12_ret("CreateFence", E_INVALIDARG);
	umd_zero(f, sizeof(*f));
	f->ddi = args->Fences[0];
	f->dev = dev;
	return S_OK;
}

static void APIENTRY destroy_fence12(D3D12DDI_HDEVICE h, D3D12DDI_HFENCE hf)
{
	UMD12_FENCE *f = hf.pDrvPrivate;

	UNREFERENCED_PARAMETER(h);
	if (f && f->inner) {
		ID3D12Fence_Release(f->inner);
		f->inner = NULL;
	}
}
