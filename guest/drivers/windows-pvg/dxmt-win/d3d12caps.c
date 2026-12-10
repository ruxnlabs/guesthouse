// SPDX-License-Identifier: MIT
//
// d3d12caps: what Microsoft's Direct3D 12 runtime tells a program about
// ruxnwddm's adapter, from the driver's GetCaps answers: feature levels,
// the highest shader model, the options that make up feature level 12_0
// (binding tier, tiled resources tier, typed UAV loads), wave operations,
// the architecture, and which formats take typed UAV loads. Then it makes
// a device at 12_0 and 12_1 and says whether each was made.
//
//   d3d12caps          exit code 0 when a 12_0 device is made and shader
//                      model 6.0 or later is reported

#define WIDL_C_INLINE_WRAPPERS
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <stdio.h>
#include <string.h>

#include "../probe_pci_ids.h"

static IDXGIAdapter1 *find_adapter(void)
{
	IDXGIFactory1 *factory = NULL;
	IDXGIAdapter1 *adapter = NULL;
	UINT i;

	if (FAILED(CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory)))
		return NULL;
	for (i = 0; IDXGIFactory1_EnumAdapters1(factory, i, &adapter) == S_OK; i++) {
		DXGI_ADAPTER_DESC1 desc;

		if (SUCCEEDED(IDXGIAdapter1_GetDesc1(adapter, &desc)) &&
		    !(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) &&
		    ruxn_probe_pci_match(desc.VendorId, desc.DeviceId)) {
			printf("adapter: %ls, %llu MB dedicated, %llu MB shared\n", desc.Description,
			       (unsigned long long)desc.DedicatedVideoMemory >> 20,
			       (unsigned long long)desc.SharedSystemMemory >> 20);
			IDXGIFactory1_Release(factory);
			return adapter;
		}
		IDXGIAdapter1_Release(adapter);
	}
	IDXGIFactory1_Release(factory);
	return NULL;
}

// What DXGI tells an engine sizing its pools: the LOCAL and NON_LOCAL
// segment groups' budgets.
static void print_budgets(IDXGIAdapter1 *adapter)
{
	IDXGIAdapter3 *a3 = NULL;
	DXGI_QUERY_VIDEO_MEMORY_INFO local, nonlocal;

	if (FAILED(IDXGIAdapter1_QueryInterface(adapter, &IID_IDXGIAdapter3, (void **)&a3))) {
		printf("QueryVideoMemoryInfo: no IDXGIAdapter3\n");
		return;
	}
	memset(&local, 0, sizeof(local));
	memset(&nonlocal, 0, sizeof(nonlocal));
	IDXGIAdapter3_QueryVideoMemoryInfo(a3, 0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &local);
	IDXGIAdapter3_QueryVideoMemoryInfo(a3, 0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &nonlocal);
	printf("QueryVideoMemoryInfo: LOCAL budget %llu MB usage %llu MB, NON_LOCAL budget %llu MB usage %llu MB\n",
	       (unsigned long long)local.Budget >> 20, (unsigned long long)local.CurrentUsage >> 20,
	       (unsigned long long)nonlocal.Budget >> 20, (unsigned long long)nonlocal.CurrentUsage >> 20);
	IDXGIAdapter3_Release(a3);
}

static const char *level_name(D3D_FEATURE_LEVEL l)
{
	switch (l) {
	case D3D_FEATURE_LEVEL_11_0: return "11_0";
	case D3D_FEATURE_LEVEL_11_1: return "11_1";
	case D3D_FEATURE_LEVEL_12_0: return "12_0";
	case D3D_FEATURE_LEVEL_12_1: return "12_1";
	case D3D_FEATURE_LEVEL_12_2: return "12_2";
	default: return "?";
	}
}

static void print_levels(ID3D12Device *dev)
{
	static const D3D_FEATURE_LEVEL asked[] = {
		D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_12_0,
		D3D_FEATURE_LEVEL_12_1, D3D_FEATURE_LEVEL_12_2,
	};
	D3D12_FEATURE_DATA_FEATURE_LEVELS fl = { ARRAYSIZE(asked), asked, 0 };
	HRESULT hr = ID3D12Device_CheckFeatureSupport(dev, D3D12_FEATURE_FEATURE_LEVELS, &fl, sizeof(fl));

	printf("FEATURE_LEVELS: hr=0x%08lx max %s\n", (unsigned long)hr, level_name(fl.MaxSupportedFeatureLevel));
}

// The runtime refuses a shader model it does not know itself, so ask from
// the top down.
static D3D_SHADER_MODEL print_shader_model(ID3D12Device *dev)
{
	static const D3D_SHADER_MODEL asked[] = {
		D3D_SHADER_MODEL_6_7, D3D_SHADER_MODEL_6_6, D3D_SHADER_MODEL_6_5, D3D_SHADER_MODEL_6_4,
		D3D_SHADER_MODEL_6_3, D3D_SHADER_MODEL_6_2, D3D_SHADER_MODEL_6_1, D3D_SHADER_MODEL_6_0,
		D3D_SHADER_MODEL_5_1,
	};
	UINT i;

	for (i = 0; i < ARRAYSIZE(asked); i++) {
		D3D12_FEATURE_DATA_SHADER_MODEL sm = { asked[i] };

		if (SUCCEEDED(ID3D12Device_CheckFeatureSupport(dev, D3D12_FEATURE_SHADER_MODEL, &sm, sizeof(sm)))) {
			printf("SHADER_MODEL: highest %x.%x\n", sm.HighestShaderModel >> 4, sm.HighestShaderModel & 0xf);
			return sm.HighestShaderModel;
		}
	}
	printf("SHADER_MODEL: no answer\n");
	return 0;
}

static void print_options(ID3D12Device *dev)
{
	D3D12_FEATURE_DATA_D3D12_OPTIONS o = { 0 };
	D3D12_FEATURE_DATA_D3D12_OPTIONS1 o1 = { 0 };
	D3D12_FEATURE_DATA_ARCHITECTURE1 arch = { 0 };
	D3D12_FEATURE_DATA_ROOT_SIGNATURE rs = { D3D_ROOT_SIGNATURE_VERSION_1_1 };
	HRESULT hr;

	hr = ID3D12Device_CheckFeatureSupport(dev, D3D12_FEATURE_D3D12_OPTIONS, &o, sizeof(o));
	printf("OPTIONS: hr=0x%08lx binding tier %d, tiled tier %d, heap tier %d, typed UAV additional formats %d,\n"
	       "         ROVs %d, logic op %d, conservative raster tier %d, doubles %d, min precision %d,\n"
	       "         stencil ref %d, VP/RT index without GS %d, VA bits per resource %u\n",
	       (unsigned long)hr, o.ResourceBindingTier, o.TiledResourcesTier, o.ResourceHeapTier,
	       o.TypedUAVLoadAdditionalFormats, o.ROVsSupported, o.OutputMergerLogicOp,
	       o.ConservativeRasterizationTier, o.DoublePrecisionFloatShaderOps, o.MinPrecisionSupport,
	       o.PSSpecifiedStencilRefSupported,
	       o.VPAndRTArrayIndexFromAnyShaderFeedingRasterizerSupportedWithoutGSEmulation,
	       o.MaxGPUVirtualAddressBitsPerResource);
	hr = ID3D12Device_CheckFeatureSupport(dev, D3D12_FEATURE_D3D12_OPTIONS1, &o1, sizeof(o1));
	printf("OPTIONS1: hr=0x%08lx wave ops %d, lanes %u..%u, total lanes %u, int64 %d\n",
	       (unsigned long)hr, o1.WaveOps, o1.WaveLaneCountMin, o1.WaveLaneCountMax,
	       o1.TotalLaneCount, o1.Int64ShaderOps);
	hr = ID3D12Device_CheckFeatureSupport(dev, D3D12_FEATURE_ARCHITECTURE1, &arch, sizeof(arch));
	printf("ARCHITECTURE1: hr=0x%08lx UMA %d, cache coherent UMA %d, tile-based %d, isolated MMU %d\n",
	       (unsigned long)hr, arch.UMA, arch.CacheCoherentUMA, arch.TileBasedRenderer, arch.IsolatedMMU);
	hr = ID3D12Device_CheckFeatureSupport(dev, D3D12_FEATURE_ROOT_SIGNATURE, &rs, sizeof(rs));
	printf("ROOT_SIGNATURE: hr=0x%08lx highest 0x%x\n", (unsigned long)hr, rs.HighestVersion);
}

// The formats TypedUAVLoadAdditionalFormats promises, and a few it does not.
static void print_typed_uav_loads(ID3D12Device *dev)
{
	static const DXGI_FORMAT formats[] = {
		DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_R32G32B32A32_UINT, DXGI_FORMAT_R32G32B32A32_SINT,
		DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16B16A16_UINT, DXGI_FORMAT_R16G16B16A16_SINT,
		DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UINT, DXGI_FORMAT_R8G8B8A8_SINT,
		DXGI_FORMAT_R16_FLOAT, DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R16_SINT,
		DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8_UINT, DXGI_FORMAT_R8_SINT,
		DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32_SINT,
		DXGI_FORMAT_R16G16B16A16_UNORM, DXGI_FORMAT_R11G11B10_FLOAT, DXGI_FORMAT_R10G10B10A2_UNORM,
	};
	UINT i;

	printf("typed UAV loads (format: load store):");
	for (i = 0; i < ARRAYSIZE(formats); i++) {
		D3D12_FEATURE_DATA_FORMAT_SUPPORT fs = { formats[i], 0, 0 };

		if (FAILED(ID3D12Device_CheckFeatureSupport(dev, D3D12_FEATURE_FORMAT_SUPPORT, &fs, sizeof(fs)))) {
			printf(" %d:fail", formats[i]);
			continue;
		}
		printf(" %d:%d%d", formats[i], !!(fs.Support2 & D3D12_FORMAT_SUPPORT2_UAV_TYPED_LOAD),
		       !!(fs.Support2 & D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE));
	}
	printf("\n");
}

static BOOL try_level(IDXGIAdapter1 *adapter, D3D_FEATURE_LEVEL level)
{
	ID3D12Device *dev = NULL;
	HRESULT hr = D3D12CreateDevice((IUnknown *)adapter, level, &IID_ID3D12Device, (void **)&dev);

	printf("D3D12CreateDevice(%s): hr=0x%08lx\n", level_name(level), (unsigned long)hr);
	if (dev)
		ID3D12Device_Release(dev);
	return SUCCEEDED(hr);
}

int main(void)
{
	IDXGIAdapter1 *adapter = find_adapter();
	ID3D12Device *dev = NULL;
	D3D_SHADER_MODEL sm;
	BOOL made_12_0;
	HRESULT hr;

	if (!adapter) {
		printf("d3d12caps: no ruxnwddm adapter\n");
		return 1;
	}
	hr = D3D12CreateDevice((IUnknown *)adapter, D3D_FEATURE_LEVEL_11_0, &IID_ID3D12Device, (void **)&dev);
	if (FAILED(hr)) {
		printf("d3d12caps: D3D12CreateDevice(11_0) failed: 0x%08lx\n", (unsigned long)hr);
		return 1;
	}
	print_budgets(adapter);
	print_levels(dev);
	sm = print_shader_model(dev);
	print_options(dev);
	print_typed_uav_loads(dev);
	ID3D12Device_Release(dev);

	made_12_0 = try_level(adapter, D3D_FEATURE_LEVEL_12_0);
	try_level(adapter, D3D_FEATURE_LEVEL_12_1);
	IDXGIAdapter1_Release(adapter);
	printf("d3d12caps: %s\n", made_12_0 && sm >= D3D_SHADER_MODEL_6_0 ? "PASS" : "FAIL");
	return made_12_0 && sm >= D3D_SHADER_MODEL_6_0 ? 0 : 1;
}
