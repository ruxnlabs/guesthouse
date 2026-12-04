// SPDX-License-Identifier: MIT
//
// Pipeline libraries, kept empty. The application's library calls work
// and its pipelines are made from their descriptions every time (the
// runtime passes them in full): airconv's own cache in winemetal keeps the
// compiled shaders (%LOCALAPPDATA%\ruxn\air-cache). Refusing libraries
// (DXGI_ERROR_UNSUPPORTED) was followed by Unreal's "GPU crash" at start-up.
// A serialized library is a header only; a blob that is not ours, from
// another driver or version, is refused as a version mismatch, as the
// runtime's contract asks, so the application starts a new one.

#include "umd12.h"

#define LIBRARY_MAGIC	0x42494c50584e5552ull	// "RUXNPLIB"
#define LIBRARY_VERSION	1u

struct library_blob {
	UINT64 magic;
	UINT version;
	UINT reserved;
};

static SIZE_T APIENTRY calc_size(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_PIPELINE_LIBRARY_0010 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UINT);
}

static HRESULT APIENTRY create(D3D12DDI_HDEVICE h, const D3D12DDIARG_CREATE_PIPELINE_LIBRARY_0010 *args,
			       D3D12DDI_HPIPELINELIBRARY hlib)
{
	const struct library_blob *blob;

	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(hlib);
	if (!args || !args->InitialDataSize)
		return S_OK;
	blob = args->pInitialData;
	if (args->InitialDataSize < sizeof(*blob) || !blob || blob->magic != LIBRARY_MAGIC ||
	    blob->version != LIBRARY_VERSION) {
		umd_logf("umd12 CreatePipelineLibrary: a blob of %u bytes not ours, refused (version mismatch)",
			 (ULONG64)args->InitialDataSize);
		return D3D12_ERROR_DRIVER_VERSION_MISMATCH;
	}
	return S_OK;
}

static void APIENTRY destroy(D3D12DDI_HDEVICE h, D3D12DDI_HPIPELINELIBRARY hlib)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(hlib);
}

static HRESULT APIENTRY add(D3D12DDI_HDEVICE h, D3D12DDI_HPIPELINELIBRARY hlib, D3D12DDI_HPIPELINESTATE hpso,
			    UINT index)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(hlib);
	UNREFERENCED_PARAMETER(hpso);
	UNREFERENCED_PARAMETER(index);
	return S_OK;
}

static SIZE_T APIENTRY serialized_size(D3D12DDI_HDEVICE h, D3D12DDI_HPIPELINELIBRARY hlib)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(hlib);
	return sizeof(struct library_blob);
}

static HRESULT APIENTRY serialize(D3D12DDI_HDEVICE h, D3D12DDI_HPIPELINELIBRARY hlib, void *out)
{
	struct library_blob *blob = out;

	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(hlib);
	if (!blob)
		return umd12_ret("SerializeLibrary", E_INVALIDARG);
	umd_zero(blob, sizeof(*blob));
	blob->magic = LIBRARY_MAGIC;
	blob->version = LIBRARY_VERSION;
	return S_OK;
}

void umd12_fill_pipeline_library(D3D12DDI_DEVICE_FUNCS_CORE_0022 *f)
{
	f->pfnCalcPrivatePipelineLibrarySize = calc_size;
	f->pfnCreatePipelineLibrary = create;
	f->pfnDestroyPipelineLibrary = destroy;
	f->pfnAddPipelineStateToLibrary = add;
	f->pfnCalcSerializedLibrarySize = serialized_size;
	f->pfnSerializeLibrary = serialize;
}
