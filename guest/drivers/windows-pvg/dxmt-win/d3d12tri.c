// SPDX-License-Identifier: MIT
//
// d3d12tri: Direct3D 12 triangle + compute + swapchain test:
//   d3d12tri dxmt      loads ruxnd3d12[32].dll, ruxndxgi[32].dll, winemetal[32].dll from this folder
//   d3d12tri system    uses Windows' d3d12.dll + dxgi.dll on ruxnwddm's adapter (OpenAdapter12)

#define WIDL_C_INLINE_WRAPPERS
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <stdio.h>
#include <string.h>
#include <wchar.h>

#include "../probe_pci_ids.h"
#include "triangle_dxbc.h"

#define W 256
#define H 256
#define CLEAR 0x40
#define COMPUTE_GROUPS 4
#define COMPUTE_WORDS (COMPUTE_GROUPS * 64)

#ifdef _WIN64
#define RUXN_WINEMETAL_DLL	L"winemetal.dll"
#define RUXN_DXGI_DLL		L"ruxndxgi.dll"
#define RUXN_D3D12_DLL		L"ruxnd3d12.dll"
#define RUXN_UMD_DLL		L"ruxnumd.dll"
#else
#define RUXN_WINEMETAL_DLL	L"winemetal32.dll"
#define RUXN_DXGI_DLL		L"ruxndxgi32.dll"
#define RUXN_D3D12_DLL		L"ruxnd3d12_32.dll"
#define RUXN_UMD_DLL		L"ruxnumd32.dll"
#endif

typedef HRESULT (WINAPI *PFN_CreateDXGIFactory1)(REFIID, void **);
typedef HRESULT (WINAPI *PFN_D3D12CreateDevice)(IUnknown *, D3D_FEATURE_LEVEL, REFIID, void **);
typedef HRESULT (WINAPI *PFN_D3D12SerializeVersionedRootSignature)(
	const D3D12_VERSIONED_ROOT_SIGNATURE_DESC *, ID3DBlob **, ID3DBlob **);

static WCHAR folder[MAX_PATH];
static PFN_CreateDXGIFactory1 fn_CreateDXGIFactory1;
static PFN_D3D12CreateDevice fn_D3D12CreateDevice;
static PFN_D3D12SerializeVersionedRootSignature fn_SerializeRootSig;

#define CHECK(what, call) \
	do { \
		HRESULT hr__ = (call); \
		if (FAILED(hr__)) { \
			printf("d3d12tri: %s failed: 0x%08lx\n", (what), (unsigned long)hr__); \
			return 1; \
		} \
	} while (0)

static HMODULE load_beside(const WCHAR *name)
{
	WCHAR path[MAX_PATH];
	HMODULE m;

	swprintf(path, MAX_PATH, L"%ls\\%ls", folder, name);
	m = LoadLibraryExW(path, NULL, LOAD_WITH_ALTERED_SEARCH_PATH);
	if (!m)
		printf("d3d12tri: loading %ls failed: %lu\n", path, GetLastError());
	return m;
}

static BOOL verify_module(const char *what, HMODULE m, BOOL want_system)
{
	WCHAR path[MAX_PATH], sysdir[MAX_PATH];
	UINT n = GetSystemDirectoryW(sysdir, MAX_PATH);
	size_t flen = wcslen(folder);

	if (!m || !GetModuleFileNameW(m, path, MAX_PATH)) {
		printf("d3d12tri: %s: not loaded\n", what);
		return FALSE;
	}
	printf("d3d12tri: %s from %ls\n", what, path);
	if (want_system)
		return n && _wcsnicmp(path, sysdir, n) == 0;
	return _wcsnicmp(path, folder, flen) == 0 && path[flen] == L'\\' && !wcschr(path + flen + 1, L'\\');
}

static IDXGIAdapter1 *find_adapter(void)
{
	IDXGIFactory1 *factory = NULL;
	IDXGIAdapter1 *adapter = NULL;
	UINT i;

	if (FAILED(fn_CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory)))
		return NULL;
	for (i = 0; IDXGIFactory1_EnumAdapters1(factory, i, &adapter) == S_OK; i++) {
		DXGI_ADAPTER_DESC1 desc;

		if (SUCCEEDED(IDXGIAdapter1_GetDesc1(adapter, &desc)) &&
		    !(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) &&
		    ruxn_probe_pci_match(desc.VendorId, desc.DeviceId)) {
			IDXGIFactory1_Release(factory);
			return adapter;
		}
		IDXGIAdapter1_Release(adapter);
	}
	IDXGIFactory1_Release(factory);
	return NULL;
}

static int wait_fence(ID3D12CommandQueue *queue, ID3D12Fence *fence, HANDLE ev, UINT64 val)
{
	CHECK("Signal", ID3D12CommandQueue_Signal(queue, fence, val));
	if (ID3D12Fence_GetCompletedValue(fence) < val) {
		CHECK("SetEventOnCompletion", ID3D12Fence_SetEventOnCompletion(fence, val, ev));
		if (WaitForSingleObject(ev, 10000) != WAIT_OBJECT_0) {
			printf("d3d12tri: fence timeout\n");
			return 1;
		}
	}
	return 0;
}

static int make_root_sig(ID3D12Device *dev, const D3D12_VERSIONED_ROOT_SIGNATURE_DESC *desc,
			 ID3D12RootSignature **out)
{
	ID3DBlob *blob = NULL, *err = NULL;

	CHECK("D3D12SerializeVersionedRootSignature", fn_SerializeRootSig(desc, &blob, &err));
	CHECK("CreateRootSignature",
	      ID3D12Device_CreateRootSignature(dev, 0, ID3D10Blob_GetBufferPointer(blob),
					       ID3D10Blob_GetBufferSize(blob),
					       &IID_ID3D12RootSignature, (void **)out));
	ID3D10Blob_Release(blob);
	if (err)
		ID3D10Blob_Release(err);
	return 0;
}

static void barrier_transition(ID3D12GraphicsCommandList *cl, ID3D12Resource *res,
			       D3D12_RESOURCE_STATES before, D3D12_RESOURCE_STATES after)
{
	D3D12_RESOURCE_BARRIER b;

	memset(&b, 0, sizeof(b));
	b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
	b.Transition.pResource = res;
	b.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
	b.Transition.StateBefore = before;
	b.Transition.StateAfter = after;
	ID3D12GraphicsCommandList_ResourceBarrier(cl, 1, &b);
}

static int test_graphics(ID3D12Device *dev, ID3D12CommandQueue *queue, ID3D12Fence *fence,
			 HANDLE ev, UINT64 *fence_val, BOOL attachments)
{
	D3D12_DESCRIPTOR_HEAP_DESC rtv_hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, attachments ? 3u : 1u, 0, 0 };
	D3D12_HEAP_PROPERTIES def_hp = { D3D12_HEAP_TYPE_DEFAULT, 0, 0, 1, 1 };
	D3D12_HEAP_PROPERTIES rb_hp = { D3D12_HEAP_TYPE_READBACK, 0, 0, 1, 1 };
	D3D12_RESOURCE_DESC rt_desc, rb_desc;
	D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd;
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pso_desc;
	ID3D12DescriptorHeap *rtv_heap = NULL;
	ID3D12RootSignature *rootsig = NULL;
	ID3D12PipelineState *pso = NULL;
	ID3D12Resource *rt = NULL, *rb = NULL, *extra = NULL;
	ID3D12CommandAllocator *alloc = NULL;
	ID3D12GraphicsCommandList *cl = NULL;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv, targets[2], null_rtv;
	D3D12_TEXTURE_COPY_LOCATION src_loc, dst_loc;
	D3D12_VIEWPORT vp = { 0.0f, 0.0f, (float)W, (float)H, 0.0f, 1.0f };
	D3D12_RECT sc = { 0, 0, W, H };
	const float clear_col[4] = { 0.25f, 0.25f, 0.25f, 1.0f };
	UINT pitch = ((W * 4) + D3D12_TEXTURE_DATA_PITCH_ALIGNMENT - 1) &
		     ~(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT - 1);
	UCHAR *pixels = NULL;
	ULONG lit = 0, cleared = 0, left = 0;
	UINT x, y;

	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(dev, &rtv_hd, &IID_ID3D12DescriptorHeap, (void **)&rtv_heap));
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(rtv_heap);

	memset(&rt_desc, 0, sizeof(rt_desc));
	rt_desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rt_desc.Width = W;
	rt_desc.Height = H;
	rt_desc.DepthOrArraySize = 1;
	rt_desc.MipLevels = 1;
	rt_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
	rt_desc.SampleDesc.Count = 1;
	rt_desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
	CHECK("RT texture",
	      ID3D12Device_CreateCommittedResource(dev, &def_hp, D3D12_HEAP_FLAG_NONE, &rt_desc,
						   D3D12_RESOURCE_STATE_RENDER_TARGET, NULL,
						   &IID_ID3D12Resource, (void **)&rt));
	ID3D12Device_CreateRenderTargetView(dev, rt, NULL, rtv);
	targets[0] = rtv;
	if (attachments) {
		UINT step = ID3D12Device_GetDescriptorHandleIncrementSize(dev, D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
		D3D12_RENDER_TARGET_VIEW_DESC view = {0};
		view.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2D;
		view.Format = DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
		rt_desc.Format = DXGI_FORMAT_B8G8R8A8_TYPELESS;
		CHECK("unwritten RT", ID3D12Device_CreateCommittedResource(dev, &def_hp, D3D12_HEAP_FLAG_NONE,
		      &rt_desc, D3D12_RESOURCE_STATE_RENDER_TARGET, NULL, &IID_ID3D12Resource, (void **)&extra));
		targets[1].ptr = rtv.ptr + step;
		null_rtv.ptr = targets[1].ptr + step;
		ID3D12Device_CreateRenderTargetView(dev, extra, &view, targets[1]);
		ID3D12Device_CreateRenderTargetView(dev, NULL, &view, null_rtv);
	}

	memset(&rb_desc, 0, sizeof(rb_desc));
	rb_desc.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
	rb_desc.Width = (UINT64)pitch * H;
	rb_desc.Height = 1;
	rb_desc.DepthOrArraySize = 1;
	rb_desc.MipLevels = 1;
	rb_desc.SampleDesc.Count = 1;
	rb_desc.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
	CHECK("RB buffer",
	      ID3D12Device_CreateCommittedResource(dev, &rb_hp, D3D12_HEAP_FLAG_NONE, &rb_desc,
						   D3D12_RESOURCE_STATE_COPY_DEST, NULL,
						   &IID_ID3D12Resource, (void **)&rb));

	memset(&rsd, 0, sizeof(rsd));
	rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
	if (make_root_sig(dev, &rsd, &rootsig))
		return 1;

	memset(&pso_desc, 0, sizeof(pso_desc));
	pso_desc.pRootSignature = rootsig;
	pso_desc.VS.pShaderBytecode = triangle_vs_dxbc;
	pso_desc.VS.BytecodeLength = sizeof(triangle_vs_dxbc);
	pso_desc.PS.pShaderBytecode = triangle_ps_dxbc;
	pso_desc.PS.BytecodeLength = sizeof(triangle_ps_dxbc);
	pso_desc.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	pso_desc.SampleMask = UINT_MAX;
	pso_desc.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	pso_desc.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	pso_desc.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	pso_desc.NumRenderTargets = attachments ? 2 : 1;
	if (attachments)
		pso_desc.RTVFormats[1] = DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
	pso_desc.RTVFormats[0] = DXGI_FORMAT_B8G8R8A8_UNORM;
	pso_desc.SampleDesc.Count = 1;
	CHECK("GraphicsPSO", ID3D12Device_CreateGraphicsPipelineState(dev, &pso_desc, &IID_ID3D12PipelineState, (void **)&pso));

	CHECK("CmdAlloc", ID3D12Device_CreateCommandAllocator(dev, D3D12_COMMAND_LIST_TYPE_DIRECT, &IID_ID3D12CommandAllocator, (void **)&alloc));
	CHECK("CmdList", ID3D12Device_CreateCommandList(dev, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, &IID_ID3D12GraphicsCommandList, (void **)&cl));

	ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rootsig);
	ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
	if (attachments)
		sc.right = W / 2;
	ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(cl, pso_desc.NumRenderTargets, targets, FALSE, NULL);
	ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, clear_col, 0, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, 0, 0);
	if (attachments) {
		// Same PSO, but now the second slot is a null descriptor.
		targets[1] = null_rtv;
		sc.left = W / 2;
		sc.right = W;
		ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &sc);
		ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 2, targets, FALSE, NULL);
		ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, 0, 0);
	}
	barrier_transition(cl, rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);

	memset(&src_loc, 0, sizeof(src_loc));
	src_loc.pResource = rt;
	src_loc.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	memset(&dst_loc, 0, sizeof(dst_loc));
	dst_loc.pResource = rb;
	dst_loc.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst_loc.PlacedFootprint.Footprint.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
	dst_loc.PlacedFootprint.Footprint.Width = W;
	dst_loc.PlacedFootprint.Footprint.Height = H;
	dst_loc.PlacedFootprint.Footprint.Depth = 1;
	dst_loc.PlacedFootprint.Footprint.RowPitch = pitch;
	ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst_loc, 0, 0, 0, &src_loc, NULL);
	CHECK("Close", ID3D12GraphicsCommandList_Close(cl));

	ID3D12CommandList *lists[1] = { (ID3D12CommandList *)cl };
	ID3D12CommandQueue_ExecuteCommandLists(queue, 1, lists);
	if (wait_fence(queue, fence, ev, ++(*fence_val)))
		return 1;

	CHECK("Map RB", ID3D12Resource_Map(rb, 0, NULL, (void **)&pixels));
	for (y = 0; y < H; y++) {
		const UCHAR *row = pixels + (size_t)y * pitch;
		for (x = 0; x < W; x++) {
			if (row[4 * x] != CLEAR || row[4 * x + 1] != CLEAR || row[4 * x + 2] != CLEAR) {
				lit++;
				left += x < W / 2;
			} else
				cleared++;
		}
	}
	printf("d3d12tri samples: corner=(%u,%u,%u,%u) center=(%u,%u,%u,%u)\n",
	       pixels[2], pixels[1], pixels[0], pixels[3],
	       pixels[(H / 2) * pitch + (W / 2) * 4 + 2],
	       pixels[(H / 2) * pitch + (W / 2) * 4 + 1],
	       pixels[(H / 2) * pitch + (W / 2) * 4 + 0],
	       pixels[(H / 2) * pitch + (W / 2) * 4 + 3]);
	ID3D12Resource_Unmap(rb, 0, NULL);
	printf("d3d12tri graphics: %lu triangle pixels, %lu clear pixels\n", lit, cleared);

	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12PipelineState_Release(pso);
	ID3D12RootSignature_Release(rootsig);
	ID3D12Resource_Release(rb);
	ID3D12Resource_Release(rt);
	if (extra)
		ID3D12Resource_Release(extra);
	ID3D12DescriptorHeap_Release(rtv_heap);
	if (attachments) {
		printf("d3d12tri attachments: bound=%lu null=%lu triangle pixels\n", left, lit - left);
		if (!left || left == lit)
			return 1;
	}
	return lit > 0 && cleared > 0 ? 0 : 1;
}

static int test_compute(ID3D12Device *dev, ID3D12CommandQueue *queue, ID3D12Fence *fence,
			HANDLE ev, UINT64 *fence_val)
{
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_HEAP_PROPERTIES def_hp = { D3D12_HEAP_TYPE_DEFAULT, 0, 0, 1, 1 };
	D3D12_HEAP_PROPERTIES rb_hp = { D3D12_HEAP_TYPE_READBACK, 0, 0, 1, 1 };
	D3D12_RESOURCE_DESC bd;
	D3D12_DESCRIPTOR_RANGE range;
	D3D12_ROOT_PARAMETER param;
	D3D12_VERSIONED_ROOT_SIGNATURE_DESC rsd;
	D3D12_COMPUTE_PIPELINE_STATE_DESC cpso_desc;
	D3D12_UNORDERED_ACCESS_VIEW_DESC uav_desc;
	ID3D12DescriptorHeap *heap = NULL;
	ID3D12RootSignature *rootsig = NULL;
	ID3D12PipelineState *pso = NULL;
	ID3D12Resource *buf = NULL, *rb = NULL;
	ID3D12CommandAllocator *alloc = NULL;
	ID3D12GraphicsCommandList *cl = NULL;
	const UINT *words = NULL;
	UINT i, wrong = 0;

	CHECK("CBV/SRV/UAV heap", ID3D12Device_CreateDescriptorHeap(dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	memset(&bd, 0, sizeof(bd));
	bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
	bd.Width = COMPUTE_WORDS * 4;
	bd.Height = 1;
	bd.DepthOrArraySize = 1;
	bd.MipLevels = 1;
	bd.SampleDesc.Count = 1;
	bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
	bd.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
	CHECK("Compute UAV buf",
	      ID3D12Device_CreateCommittedResource(dev, &def_hp, D3D12_HEAP_FLAG_NONE, &bd,
						   D3D12_RESOURCE_STATE_UNORDERED_ACCESS, NULL,
						   &IID_ID3D12Resource, (void **)&buf));
	bd.Flags = D3D12_RESOURCE_FLAG_NONE;
	CHECK("Compute RB buf",
	      ID3D12Device_CreateCommittedResource(dev, &rb_hp, D3D12_HEAP_FLAG_NONE, &bd,
						   D3D12_RESOURCE_STATE_COPY_DEST, NULL,
						   &IID_ID3D12Resource, (void **)&rb));

	memset(&uav_desc, 0, sizeof(uav_desc));
	uav_desc.Format = DXGI_FORMAT_R32_TYPELESS;
	uav_desc.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
	uav_desc.Buffer.NumElements = COMPUTE_WORDS;
	uav_desc.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
	ID3D12Device_CreateUnorderedAccessView(dev, buf, NULL, &uav_desc,
					       ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap));

	memset(&range, 0, sizeof(range));
	range.RangeType = D3D12_DESCRIPTOR_RANGE_TYPE_UAV;
	range.NumDescriptors = 1;
	memset(&param, 0, sizeof(param));
	param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
	param.DescriptorTable.NumDescriptorRanges = 1;
	param.DescriptorTable.pDescriptorRanges = &range;
	memset(&rsd, 0, sizeof(rsd));
	rsd.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
	rsd.Desc_1_0.NumParameters = 1;
	rsd.Desc_1_0.pParameters = &param;
	if (make_root_sig(dev, &rsd, &rootsig))
		return 1;

	memset(&cpso_desc, 0, sizeof(cpso_desc));
	cpso_desc.pRootSignature = rootsig;
	cpso_desc.CS.pShaderBytecode = compute_cs_dxbc;
	cpso_desc.CS.BytecodeLength = sizeof(compute_cs_dxbc);
	CHECK("ComputePSO", ID3D12Device_CreateComputePipelineState(dev, &cpso_desc, &IID_ID3D12PipelineState, (void **)&pso));

	CHECK("Compute Alloc", ID3D12Device_CreateCommandAllocator(dev, D3D12_COMMAND_LIST_TYPE_DIRECT, &IID_ID3D12CommandAllocator, (void **)&alloc));
	CHECK("Compute List", ID3D12Device_CreateCommandList(dev, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, pso, &IID_ID3D12GraphicsCommandList, (void **)&cl));

	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, 1, &heap);
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, rootsig);
	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(cl, 0, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(heap));
	ID3D12GraphicsCommandList_Dispatch(cl, COMPUTE_GROUPS, 1, 1);
	barrier_transition(cl, buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, rb, 0, buf, 0, COMPUTE_WORDS * 4);
	CHECK("Compute Close", ID3D12GraphicsCommandList_Close(cl));

	ID3D12CommandList *lists[1] = { (ID3D12CommandList *)cl };
	ID3D12CommandQueue_ExecuteCommandLists(queue, 1, lists);
	if (wait_fence(queue, fence, ev, ++(*fence_val)))
		return 1;

	CHECK("Map Compute RB", ID3D12Resource_Map(rb, 0, NULL, (void **)&words));
	for (i = 0; i < COMPUTE_WORDS; i++)
		if (words[i] != i)
			wrong++;
	ID3D12Resource_Unmap(rb, 0, NULL);
	printf("d3d12tri compute: %u of %u words wrong\n", wrong, COMPUTE_WORDS);

	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12PipelineState_Release(pso);
	ID3D12RootSignature_Release(rootsig);
	ID3D12Resource_Release(rb);
	ID3D12Resource_Release(buf);
	ID3D12DescriptorHeap_Release(heap);
	return wrong == 0 ? 0 : 1;
}

static LRESULT CALLBACK wndproc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp)
{
	return DefWindowProcW(hwnd, msg, wp, lp);
}

static int test_present(ID3D12Device *dev, ID3D12CommandQueue *queue, ID3D12Fence *fence,
			HANDLE ev, UINT64 *fence_val)
{
	WNDCLASSW wc;
	HWND hwnd;
	IDXGIFactory4 *fac = NULL;
	IDXGISwapChain1 *sc1 = NULL;
	IDXGISwapChain3 *sc3 = NULL;
	DXGI_SWAP_CHAIN_DESC1 sd;
	D3D12_DESCRIPTOR_HEAP_DESC rtv_hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 2, 0, 0 };
	ID3D12DescriptorHeap *rtv_heap = NULL;
	ID3D12Resource *bb[2] = { NULL, NULL };
	ID3D12CommandAllocator *alloc = NULL;
	ID3D12GraphicsCommandList *cl = NULL;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv0;
	UINT rtv_inc, i, frame;
	const float clear_col[4] = { 0.1f, 0.2f, 0.4f, 1.0f };

	memset(&wc, 0, sizeof(wc));
	wc.lpfnWndProc = wndproc;
	wc.hInstance = GetModuleHandleW(NULL);
	wc.lpszClassName = L"d3d12triWnd";
	RegisterClassW(&wc);
	hwnd = CreateWindowExW(0, wc.lpszClassName, L"d3d12tri", WS_OVERLAPPEDWINDOW | WS_VISIBLE,
			       64, 64, W, H, NULL, NULL, wc.hInstance, NULL);
	if (!hwnd)
		return 1;

	CHECK("Factory4", fn_CreateDXGIFactory1(&IID_IDXGIFactory4, (void **)&fac));
	memset(&sd, 0, sizeof(sd));
	sd.Width = W;
	sd.Height = H;
	sd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
	sd.SampleDesc.Count = 1;
	sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
	sd.BufferCount = 2;
	sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
	CHECK("CreateSwapChainForHwnd",
	      IDXGIFactory4_CreateSwapChainForHwnd(fac, (IUnknown *)queue, hwnd, &sd, NULL, NULL, &sc1));
	CHECK("QI SwapChain3", IDXGISwapChain1_QueryInterface(sc1, &IID_IDXGISwapChain3, (void **)&sc3));

	CHECK("Present RTV heap", ID3D12Device_CreateDescriptorHeap(dev, &rtv_hd, &IID_ID3D12DescriptorHeap, (void **)&rtv_heap));
	rtv0 = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(rtv_heap);
	rtv_inc = ID3D12Device_GetDescriptorHandleIncrementSize(dev, D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
	for (i = 0; i < 2; i++) {
		D3D12_CPU_DESCRIPTOR_HANDLE h = { rtv0.ptr + (SIZE_T)i * rtv_inc };
		CHECK("GetBuffer", IDXGISwapChain3_GetBuffer(sc3, i, &IID_ID3D12Resource, (void **)&bb[i]));
		ID3D12Device_CreateRenderTargetView(dev, bb[i], NULL, h);
	}
	CHECK("Present Alloc", ID3D12Device_CreateCommandAllocator(dev, D3D12_COMMAND_LIST_TYPE_DIRECT, &IID_ID3D12CommandAllocator, (void **)&alloc));
	CHECK("Present List", ID3D12Device_CreateCommandList(dev, 0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc, NULL, &IID_ID3D12GraphicsCommandList, (void **)&cl));
	CHECK("Init Close", ID3D12GraphicsCommandList_Close(cl));

	for (frame = 0; frame < 15; frame++) {
		UINT idx = IDXGISwapChain3_GetCurrentBackBufferIndex(sc3);
		D3D12_CPU_DESCRIPTOR_HANDLE h = { rtv0.ptr + (SIZE_T)idx * rtv_inc };
		ID3D12CommandList *lists[1];

		CHECK("ResetAlloc", ID3D12CommandAllocator_Reset(alloc));
		CHECK("ResetCL", ID3D12GraphicsCommandList_Reset(cl, alloc, NULL));
		barrier_transition(cl, bb[idx], D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET);
		ID3D12GraphicsCommandList_ClearRenderTargetView(cl, h, clear_col, 0, NULL);
		barrier_transition(cl, bb[idx], D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT);
		CHECK("Close Frame", ID3D12GraphicsCommandList_Close(cl));
		lists[0] = (ID3D12CommandList *)cl;
		ID3D12CommandQueue_ExecuteCommandLists(queue, 1, lists);
		CHECK("Present", IDXGISwapChain3_Present(sc3, 1, 0));
		if (wait_fence(queue, fence, ev, ++(*fence_val)))
			return 1;
	}
	printf("d3d12tri present: 15 frames presented\n");

	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12Resource_Release(bb[0]);
	ID3D12Resource_Release(bb[1]);
	ID3D12DescriptorHeap_Release(rtv_heap);
	IDXGISwapChain3_Release(sc3);
	IDXGISwapChain1_Release(sc1);
	IDXGIFactory4_Release(fac);
	DestroyWindow(hwnd);
	return 0;
}

int main(int argc, char **argv)
{
	BOOL sys_mode, do_present = FALSE, attachments = FALSE;
	HMODULE m_wm = NULL, m_dxgi = NULL, m_d3d12 = NULL;
	IDXGIAdapter1 *adapter = NULL;
	ID3D12Device *dev = NULL;
	ID3D12CommandQueue *queue = NULL;
	ID3D12Fence *fence = NULL;
	HANDLE ev = NULL;
	UINT64 fence_val = 0;
	D3D12_COMMAND_QUEUE_DESC qd = { D3D12_COMMAND_LIST_TYPE_DIRECT, 0, 0, 0 };
	int i, rc = 0;
	WCHAR *slash;

	if (argc < 2 || (strcmp(argv[1], "dxmt") != 0 && strcmp(argv[1], "system") != 0)) {
		printf("usage: d3d12tri dxmt|system [present] [attachments]\n");
		return 2;
	}
	sys_mode = strcmp(argv[1], "system") == 0;
	for (i = 2; i < argc; i++)
		if (strcmp(argv[i], "present") == 0)
			do_present = TRUE;
		else if (strcmp(argv[i], "attachments") == 0)
			attachments = TRUE;

	GetModuleFileNameW(NULL, folder, MAX_PATH);
	slash = wcsrchr(folder, L'\\');
	if (slash)
		*slash = 0;

	if (!sys_mode) {
		m_wm = load_beside(RUXN_WINEMETAL_DLL);
		m_dxgi = load_beside(RUXN_DXGI_DLL);
		m_d3d12 = load_beside(RUXN_D3D12_DLL);
		if (!verify_module("winemetal", m_wm, FALSE) ||
		    !verify_module("dxgi", m_dxgi, FALSE) ||
		    !verify_module("d3d12", m_d3d12, FALSE))
			return 1;
		fn_CreateDXGIFactory1 = (PFN_CreateDXGIFactory1)(void *)GetProcAddress(m_dxgi, "CreateDXGIFactory1");
		fn_D3D12CreateDevice = (PFN_D3D12CreateDevice)(void *)GetProcAddress(m_d3d12, "D3D12CreateDevice");
		fn_SerializeRootSig = (PFN_D3D12SerializeVersionedRootSignature)(void *)
			GetProcAddress(m_d3d12, "D3D12SerializeVersionedRootSignature");
	} else {
		fn_CreateDXGIFactory1 = CreateDXGIFactory1;
		fn_D3D12CreateDevice = D3D12CreateDevice;
		fn_SerializeRootSig = D3D12SerializeVersionedRootSignature;
		adapter = find_adapter();
		if (!adapter) {
			printf("d3d12tri: no ruxnwddm adapter\n");
			return 1;
		}
	}

	CHECK("D3D12CreateDevice",
	      fn_D3D12CreateDevice((IUnknown *)adapter, D3D_FEATURE_LEVEL_11_0, &IID_ID3D12Device, (void **)&dev));
	if (sys_mode) {
		if (!verify_module("system d3d12", GetModuleHandleW(L"d3d12.dll"), TRUE) ||
		    !GetModuleHandleW(RUXN_UMD_DLL)) {
			printf("d3d12tri: %ls not loaded\n", RUXN_UMD_DLL);
			return 1;
		}
	}
	CHECK("CreateCommandQueue", ID3D12Device_CreateCommandQueue(dev, &qd, &IID_ID3D12CommandQueue, (void **)&queue));
	CHECK("CreateFence", ID3D12Device_CreateFence(dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12Fence, (void **)&fence));
	ev = CreateEventW(NULL, FALSE, FALSE, NULL);
	if (!ev)
		return 1;

	if (test_graphics(dev, queue, fence, ev, &fence_val, attachments))
		rc = 1;
	if (!rc && test_compute(dev, queue, fence, ev, &fence_val))
		rc = 1;
	if (!rc && do_present && test_present(dev, queue, fence, ev, &fence_val))
		rc = 1;

	CloseHandle(ev);
	ID3D12Fence_Release(fence);
	ID3D12CommandQueue_Release(queue);
	ID3D12Device_Release(dev);
	if (adapter)
		IDXGIAdapter1_Release(adapter);
	return rc;
}
