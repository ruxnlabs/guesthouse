// SPDX-License-Identifier: MIT
//
// Adapter entry point for WDDM Direct3D 12: OpenAdapter12, GetSupportedVersions,
// GetCaps, GetOptionalDDITables, and FillDDITable (D3D12DDI_SUPPORTED_0022).

#include "umd12.h"

#define GPU_VA_BITS 48

static HRESULT APIENTRY close_adapter12(D3D12DDI_HADAPTER h)
{
	UMD12_ADAPTER *a = h.pDrvPrivate;

	umd_log("umd12 CloseAdapter", 0);
	umd_free(a);
	return S_OK;
}

static UINT64 offered_versions12[] = {
	D3D12DDI_SUPPORTED_0022,
};

static HRESULT APIENTRY get_supported_versions12(D3D12DDI_HADAPTER adapter, UINT32 *entries,
						 UINT64 *versions)
{
	const UINT32 count = ARRAYSIZE(offered_versions12);
	UINT32 i;

	UNREFERENCED_PARAMETER(adapter);
	umd_log("umd12 GetSupportedVersions entries", entries ? *entries : 0);
	if (!entries)
		return E_INVALIDARG;
	if (!versions) {
		*entries = count;
		return S_OK;
	}
	for (i = 0; i < count && i < *entries; i++)
		versions[i] = offered_versions12[i];
	*entries = i;
	umd_log("umd12 GetSupportedVersions gave", i);
	return S_OK;
}

static HRESULT APIENTRY get_caps12(D3D12DDI_HADAPTER adapter, const D3D12DDIARG_GETCAPS *args)
{
	UNREFERENCED_PARAMETER(adapter);
	if (!args)
		return E_INVALIDARG;
	umd_log("umd12 GetCaps type and size", (ULONG64)args->DataSize << 32 | (ULONG)args->Type);
	if (!args->pData || !args->DataSize)
		return S_OK;

	// D3D12DDICAPS_TYPE_0011_SHADER_MODELS passes input pointers inside pData.
	if (args->Type == D3D12DDICAPS_TYPE_0011_SHADER_MODELS) {
		D3D12DDI_D3D12_SHADER_MODELS_DATA_0011 *sm = args->pData;

		if (args->DataSize < sizeof(*sm) || !sm->pNumShaderModelsSupported)
			return E_INVALIDARG;
		if (!sm->pShaderModelsSupported) {
			*sm->pNumShaderModelsSupported = 1;
			return S_OK;
		}
		if (*sm->pNumShaderModelsSupported > 0) {
			sm->pShaderModelsSupported[0] = D3D12DDI_SHADER_MODEL_5_1_RELEASE_0011;
			*sm->pNumShaderModelsSupported = 1;
		}
		return S_OK;
	}

	// D3D12DDICAPS_TYPE_0081_3DPIPELINESUPPORT1 passes HighestRuntimeSupportedFeatureLevel in.
	if (args->Type == D3D12DDICAPS_TYPE_0081_3DPIPELINESUPPORT1) {
		D3D12DDI_3DPIPELINESUPPORT1_DATA_0081 *p = args->pData;

		if (args->DataSize < sizeof(*p))
			return E_INVALIDARG;
		p->MaximumDriverSupportedFeatureLevel = D3D12DDI_3DPIPELINELEVEL_11_0;
		return S_OK;
	}

	umd_zero(args->pData, args->DataSize);
	switch (args->Type) {
	case D3D12DDICAPS_TYPE_MEMORY_ARCHITECTURE: {
		if (args->DataSize >= sizeof(D3D12DDI_MEMORY_ARCHITECTURE_CAPS)) {
			D3D12DDI_MEMORY_ARCHITECTURE_CAPS *c = args->pData;

			c->UMA = TRUE;
			c->IOCoherent = TRUE;
			c->CacheCoherent = TRUE;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_TEXTURE_LAYOUT:
	case D3D12DDICAPS_TYPE_TEXTURE_LAYOUT1:
	case D3D12DDICAPS_TYPE_0022_TEXTURE_LAYOUT:
		// Zeroed: no device-dependent layouts or swizzle patterns.
		break;
	case D3D12DDICAPS_TYPE_TEXTURE_LAYOUT_SETS: {
		const UINT *info = args->pInfo;
		UINT layout = info ? info[0] : D3D12DDI_TL_ROW_MAJOR;
		UINT unit = info ? info[1] : D3D12DDI_FUNCUNIT_COMBINED;

		umd_log("umd12 GetCaps TEXTURE_LAYOUT_SETS",
			((ULONG64)layout << 32) | (ULONG64)unit);
		if (layout != D3D12DDI_TL_ROW_MAJOR || unit != D3D12DDI_FUNCUNIT_COMBINED)
			return DXGI_ERROR_UNSUPPORTED;
		if (args->DataSize >= sizeof(D3D12DDI_ROW_MAJOR_LAYOUT_CAPS)) {
			D3D12DDI_ROW_MAJOR_LAYOUT_CAPS *c = args->pData;

			c->SubCaps[0].MaxElementSize = 65535;
			c->SubCaps[0].BaseOffsetAlignment = 512;
			c->SubCaps[0].PitchAlignment = 256;
			c->SubCaps[0].DepthPitchAlignment = 256;
			c->SubCaps[1].MaxElementSize = 65535;
			c->Flags = D3D12DDI_ROW_MAJOR_LAYOUT_FLAG_FLEXIBLE_DEPTH_PITCH;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_SHADER: {
		if (args->DataSize >= sizeof(D3D12DDI_SHADER_CAPS_0015)) {
			D3D12DDI_SHADER_CAPS_0015 *c = args->pData;

			c->MinPrecision = D3D12DDI_SHADER_MIN_PRECISION_16_BIT;
			c->DoubleOps = FALSE;
			c->ShaderSpecifiedStencilRef = TRUE;
			c->TypedUAVLoadAdditionalFormats = FALSE;
			c->ROVs = TRUE;
			c->WaveOps = FALSE;
			c->WaveLaneCountMin = 32;
			c->WaveLaneCountMax = 32;
			c->TotalLaneCount = 32;
			c->Int64Ops = FALSE;
		} else if (args->DataSize >= sizeof(D3D12DDI_SHADER_CAPS_0003)) {
			D3D12DDI_SHADER_CAPS_0003 *c = args->pData;

			c->MinPrecision = D3D12DDI_SHADER_MIN_PRECISION_16_BIT;
			c->Doubles = FALSE;
			c->ShaderSpecifiedStencilRef = TRUE;
			c->TypedUAVLoadAdditionalFormats = FALSE;
			c->ROVs = TRUE;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_ARCHITECTURE_INFO:
		// TileBasedDeferredRenderer = FALSE (zeroed).
		break;
	case D3D12DDICAPS_TYPE_D3D12_OPTIONS: {
		if (args->DataSize >= sizeof(D3D12DDI_D3D12_OPTIONS_DATA_0003)) {
			D3D12DDI_D3D12_OPTIONS_DATA_0003 *c = args->pData;

			c->ResourceBindingTier = D3D12DDI_RESOURCE_BINDING_TIER_2;
			c->ConservativeRasterizationTier = D3D12DDI_CONSERVATIVE_RASTERIZATION_TIER_NOT_SUPPORTED;
			c->TiledResourcesTier = D3D12DDI_TILED_RESOURCES_TIER_NOT_SUPPORTED;
			c->CrossNodeSharingTier = D3D12DDI_CROSS_NODE_SHARING_TIER_NOT_SUPPORTED;
			c->VPAndRTArrayIndexFromAnyShaderFeedingRasterizerSupportedWithoutGSEmulation = TRUE;
			c->OutputMergerLogicOp = FALSE;
			c->ResourceHeapTier = D3D12DDI_RESOURCE_HEAP_TIER_2;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_3DPIPELINESUPPORT: {
		if (args->DataSize >= sizeof(D3D12DDI_3DPIPELINELEVEL))
			*(D3D12DDI_3DPIPELINELEVEL *)args->pData = D3D12DDI_3DPIPELINELEVEL_11_0;
		break;
	}
	case D3D12DDICAPS_TYPE_GPUVA_CAPS: {
		if (args->DataSize >= sizeof(D3D12DDI_GPUVA_CAPS_0004)) {
			D3D12DDI_GPUVA_CAPS_0004 *c = args->pData;

			c->MaxGPUVirtualAddressBitsPerResource = GPU_VA_BITS;
		}
		break;
	}
	case D3D12DDICAPS_TYPE_0022_CPU_PAGE_TABLE_FALSE_POSITIVES:
		// FALSE (zeroed).
		break;
	default:
		umd_log("umd12 GetCaps unhandled type", (ULONG64)args->Type);
		return DXGI_ERROR_UNSUPPORTED;
	}
	return S_OK;
}

static HRESULT APIENTRY get_optional_ddi_tables12(D3D12DDI_HADAPTER adapter, UINT32 *entries,
						  D3D12DDI_TABLE_REQUEST *requests)
{
	UNREFERENCED_PARAMETER(adapter);
	UNREFERENCED_PARAMETER(requests);
	umd_log("umd12 GetOptionalDDITables entries", entries ? *entries : 0);
	if (!entries)
		return E_INVALIDARG;
	*entries = 0;
	return S_OK;
}

static HRESULT APIENTRY get_ext_features12(D3D12DDI_HDEVICE h, UINT32 *count,
					     D3D12DDI_FEATURE_0020 *features)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(features);
	if (!count)
		return E_INVALIDARG;
	*count = 0;
	return S_OK;
}

static HRESULT APIENTRY get_ext_feature_versions12(D3D12DDI_HDEVICE h,
						     D3D12DDI_FEATURE_0020 feature,
						     UINT32 *count, UINT32 *versions)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(feature);
	UNREFERENCED_PARAMETER(versions);
	if (!count)
		return E_INVALIDARG;
	*count = 0;
	return S_OK;
}

static HRESULT APIENTRY enable_ext_feature12(D3D12DDI_HDEVICE h, D3D12DDI_FEATURE_0020 feature,
					       UINT32 version)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(feature);
	UNREFERENCED_PARAMETER(version);
	return DXGI_ERROR_UNSUPPORTED;
}

static HRESULT APIENTRY set_ext_feature_callbacks12(D3D12DDI_HDEVICE h, D3D12DDI_TABLE_TYPE table,
						    const void *funcs, SIZE_T size)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(table);
	UNREFERENCED_PARAMETER(funcs);
	UNREFERENCED_PARAMETER(size);
	return S_OK;
}

static HRESULT APIENTRY fill_ddi_table12(D3D12DDI_HADAPTER adapter, D3D12DDI_TABLE_TYPE type,
					 void *table, SIZE_T size, UINT version,
					 D3D12DDI_HRTTABLE rt_table)
{
	UMD12_ADAPTER *a = adapter.pDrvPrivate;

	umd_log("umd12 FillDDITable type/version/size",
		((ULONG64)type << 48) | ((ULONG64)(version & 0xffffu) << 32) | (ULONG)size);
	if (!table || !size)
		return S_OK;

	switch (type) {
	case D3D12DDI_TABLE_TYPE_DEVICE_CORE:
		umd_fill_stubs(table, size, 0);
		if (size >= sizeof(D3D12DDI_DEVICE_FUNCS_CORE_0022))
			umd12_fill_device_core((D3D12DDI_DEVICE_FUNCS_CORE_0022 *)table);
		else
			umd_log("umd12 FillDDITable CORE size smaller than 0022", (ULONG64)size);
		return S_OK;
	case D3D12DDI_TABLE_TYPE_COMMAND_LIST_3D:
		umd_fill_stubs(table, size, 128);
		if (size >= sizeof(D3D12DDI_COMMAND_LIST_FUNCS_3D_0022))
			umd12_fill_cmdlist_3d((D3D12DDI_COMMAND_LIST_FUNCS_3D_0022 *)table);
		else
			umd_log("umd12 FillDDITable CL3D size smaller than 0022", (ULONG64)size);
		if (a && (version == 0 || !a->cl_table.handle))
			a->cl_table = rt_table;
		umd_log("umd12 FillDDITable CL3D rt_table",
			((ULONG64)version << 48) | ((ULONG_PTR)rt_table.handle & 0xffffffffffffULL));
		return S_OK;
	case D3D12DDI_TABLE_TYPE_COMMAND_QUEUE_3D:
		umd_fill_stubs(table, size, 200);
		if (size >= sizeof(D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001))
			umd12_fill_cmdqueue_core((D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001 *)table);
		return S_OK;
	case D3D12DDI_TABLE_TYPE_DXGI:
		umd12_fill_dxgi(table, size);
		return S_OK;
	case D3D12DDI_TABLE_TYPE_0020_EXTENDED_FEATURES: {
		if (size >= sizeof(D3D12DDI_EXTENDED_FEATURES_FUNCS_0020)) {
			D3D12DDI_EXTENDED_FEATURES_FUNCS_0020 *f = table;

			f->pfnGetSupportedExtendedFeatures = get_ext_features12;
			f->pfnGetSupportedExtendedFeatureVersions = get_ext_feature_versions12;
			f->pfnEnableExtendedFeature = enable_ext_feature12;
		}
		if (size >= sizeof(D3D12DDI_EXTENDED_FEATURES_FUNCS_0021)) {
			D3D12DDI_EXTENDED_FEATURES_FUNCS_0021 *f = table;

			f->pfnSetExtendedFeatureCallbacks = set_ext_feature_callbacks12;
		}
		return S_OK;
	}
	default:
		umd_log("umd12 FillDDITable unhandled type", (ULONG64)type);
		return E_NOTIMPL;
	}
}

__declspec(dllexport) HRESULT APIENTRY OpenAdapter12(D3D12DDIARG_OPENADAPTER *args)
{
	UMD12_ADAPTER *a;

	if (!args || !args->pAdapterFuncs)
		return E_INVALIDARG;
	umd_log("umd12 OpenAdapter12", 1);
	a = umd_alloc(sizeof(*a));
	if (!a)
		return E_OUTOFMEMORY;
	a->runtime = args->hRTAdapter;
	if (args->pAdapterCallbacks)
		a->callbacks = *args->pAdapterCallbacks;

	args->hAdapter.pDrvPrivate = a;
	args->pAdapterFuncs->pfnCalcPrivateDeviceSize = umd12_calc_private_device_size;
	args->pAdapterFuncs->pfnCreateDevice = umd12_create_device;
	args->pAdapterFuncs->pfnCloseAdapter = close_adapter12;
	args->pAdapterFuncs->pfnGetSupportedVersions = get_supported_versions12;
	args->pAdapterFuncs->pfnGetCaps = get_caps12;
	args->pAdapterFuncs->pfnGetOptionalDDITables = get_optional_ddi_tables12;
	args->pAdapterFuncs->pfnFillDDITable = fill_ddi_table12;
	args->pAdapterFuncs->pfnDestroyDevice = umd12_destroy_device;
	return S_OK;
}
