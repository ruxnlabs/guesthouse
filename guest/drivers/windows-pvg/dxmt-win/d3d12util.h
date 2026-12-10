// SPDX-License-Identifier: MIT
//
// What the small Direct3D 12 tests share: finding ruxnwddm's adapter or
// loading DXMT from the test's folder, a device with a direct queue,
// running a command list to completion, root signatures, buffers and
// barriers. Static (inline) so each file of a test can include it.

#ifndef D3D12UTIL_H
#define D3D12UTIL_H

#define WIDL_C_INLINE_WRAPPERS
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d12.h>
#include <d3d12sdklayers.h>
#include <dxgi1_4.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#include "../probe_pci_ids.h"

#ifdef _WIN64
#define UTIL_WINEMETAL_DLL	L"winemetal.dll"
#define UTIL_DXGI_DLL		L"ruxndxgi.dll"
#define UTIL_D3D12_DLL		L"ruxnd3d12.dll"
#else
#define UTIL_WINEMETAL_DLL	L"winemetal32.dll"
#define UTIL_DXGI_DLL		L"ruxndxgi32.dll"
#define UTIL_D3D12_DLL		L"ruxnd3d12_32.dll"
#endif

typedef HRESULT (WINAPI *PFN_UTIL_CREATE_FACTORY)(REFIID, void **);
typedef HRESULT (WINAPI *PFN_UTIL_SERIALIZE_RS)(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC *, ID3DBlob **,
						ID3DBlob **);

#define UTIL_UNUSED __attribute__((unused))

static PFN_UTIL_CREATE_FACTORY util_create_factory UTIL_UNUSED;
static PFN_D3D12_CREATE_DEVICE util_create_device UTIL_UNUSED;
static PFN_UTIL_SERIALIZE_RS util_serialize_rs UTIL_UNUSED;

struct ctx {
	ID3D12Device *dev;
	ID3D12CommandQueue *queue;
	ID3D12Fence *fence;
	HANDLE event;
	UINT64 fence_value;
	ID3D12InfoQueue *info;	// the debug layer's messages, under RUXN_D3D12_DEBUG=1
};

#define CHECK(what, call) \
	do { \
		HRESULT hr__ = (call); \
		if (FAILED(hr__)) { \
			printf("%s failed: 0x%08lx\n", (what), (unsigned long)hr__); \
			return 1; \
		} \
	} while (0)

static const D3D12_HEAP_PROPERTIES util_default_heap UTIL_UNUSED = { D3D12_HEAP_TYPE_DEFAULT, 0, 0, 1, 1 };
static const D3D12_HEAP_PROPERTIES util_upload_heap UTIL_UNUSED = { D3D12_HEAP_TYPE_UPLOAD, 0, 0, 1, 1 };
static const D3D12_HEAP_PROPERTIES util_readback_heap UTIL_UNUSED = { D3D12_HEAP_TYPE_READBACK, 0, 0, 1, 1 };

static inline BOOL util_load_dxmt(void)
{
	WCHAR folder[MAX_PATH], path[MAX_PATH], *slash;
	const WCHAR *names[3] = { UTIL_WINEMETAL_DLL, UTIL_DXGI_DLL, UTIL_D3D12_DLL };
	HMODULE m[3];
	int i;

	GetModuleFileNameW(NULL, folder, MAX_PATH);
	slash = wcsrchr(folder, L'\\');
	if (slash)
		*slash = 0;
	for (i = 0; i < 3; i++) {
		swprintf(path, MAX_PATH, L"%ls\\%ls", folder, names[i]);
		m[i] = LoadLibraryExW(path, NULL, LOAD_WITH_ALTERED_SEARCH_PATH);
		if (!m[i]) {
			printf("loading %ls failed: %lu\n", path, GetLastError());
			return FALSE;
		}
	}
	util_create_factory = (PFN_UTIL_CREATE_FACTORY)(void *)GetProcAddress(m[1], "CreateDXGIFactory1");
	util_create_device = (PFN_D3D12_CREATE_DEVICE)(void *)GetProcAddress(m[2], "D3D12CreateDevice");
	util_serialize_rs = (PFN_UTIL_SERIALIZE_RS)(void *)GetProcAddress(m[2], "D3D12SerializeVersionedRootSignature");
	return util_create_factory && util_create_device && util_serialize_rs;
}

static inline IDXGIAdapter1 *util_our_adapter(void)
{
	IDXGIFactory1 *factory = NULL;
	IDXGIAdapter1 *adapter = NULL;
	UINT i;

	if (FAILED(util_create_factory(&IID_IDXGIFactory1, (void **)&factory)))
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

// RUXN_D3D12_DEBUG=1: Windows' debug layer (d3d12sdklayers.dll, from the
// Graphics Tools optional feature) before the device is made, so the
// runtime's reasons for a refusal can be printed (util_debug_print).
static inline void util_debug_enable(void)
{
	char value[4];
	ID3D12Debug *debug = NULL;

	if (GetEnvironmentVariableA("RUXN_D3D12_DEBUG", value, sizeof(value)) != 1 || value[0] != '1')
		return;
	if (SUCCEEDED(D3D12GetDebugInterface(&IID_ID3D12Debug, (void **)&debug))) {
		ID3D12Debug_EnableDebugLayer(debug);
		ID3D12Debug_Release(debug);
		printf("debug layer on\n");
	} else {
		printf("debug layer asked for but not installed (Graphics Tools)\n");
	}
}

// The debug layer's messages since the last call, printed and cleared.
static inline void util_debug_print(struct ctx *c)
{
	UINT64 i, n;

	if (!c->info)
		return;
	n = ID3D12InfoQueue_GetNumStoredMessages(c->info);
	for (i = 0; i < n; i++) {
		SIZE_T bytes = 0;
		D3D12_MESSAGE *m;

		ID3D12InfoQueue_GetMessage(c->info, i, NULL, &bytes);
		m = malloc(bytes);
		if (m && SUCCEEDED(ID3D12InfoQueue_GetMessage(c->info, i, m, &bytes)))
			printf("  debug layer: %.*s\n", (int)m->DescriptionByteLength, m->pDescription);
		free(m);
	}
	ID3D12InfoQueue_ClearStoredMessages(c->info);
}

// Microsoft's WARP adapter, to compare what the runtime refuses there.
static inline IDXGIAdapter1 *util_warp_adapter(void)
{
	IDXGIFactory4 *factory = NULL;
	IDXGIAdapter1 *adapter = NULL;

	if (FAILED(CreateDXGIFactory1(&IID_IDXGIFactory4, (void **)&factory)))
		return NULL;
	if (FAILED(IDXGIFactory4_EnumWarpAdapter(factory, &IID_IDXGIAdapter1, (void **)&adapter)))
		adapter = NULL;
	IDXGIFactory4_Release(factory);
	return adapter;
}

// "system" (Windows' runtime on our adapter), "warp" (the runtime on
// Microsoft's software adapter) or "dxmt" (DXMT alone): a device at the
// given level with a direct queue and a fence.
static inline int util_open(const char *mode, D3D_FEATURE_LEVEL level, struct ctx *c)
{
	D3D12_COMMAND_QUEUE_DESC qd = { D3D12_COMMAND_LIST_TYPE_DIRECT, 0, 0, 0 };
	IDXGIAdapter1 *adapter = NULL;

	memset(c, 0, sizeof(*c));
	if (!strcmp(mode, "dxmt")) {
		if (!util_load_dxmt())
			return 1;
	} else if (!strcmp(mode, "warp")) {
		util_create_factory = CreateDXGIFactory1;
		util_create_device = D3D12CreateDevice;
		util_serialize_rs = D3D12SerializeVersionedRootSignature;
		util_debug_enable();
		adapter = util_warp_adapter();
		if (!adapter) {
			printf("no WARP adapter\n");
			return 1;
		}
	} else {
		util_debug_enable();
		util_create_factory = CreateDXGIFactory1;
		util_create_device = D3D12CreateDevice;
		util_serialize_rs = D3D12SerializeVersionedRootSignature;
		adapter = util_our_adapter();
		if (!adapter) {
			printf("no ruxnwddm adapter\n");
			return 1;
		}
	}
	CHECK("D3D12CreateDevice", util_create_device((IUnknown *)adapter, level, &IID_ID3D12Device, (void **)&c->dev));
	if (adapter)
		IDXGIAdapter1_Release(adapter);
	if (FAILED(ID3D12Device_QueryInterface(c->dev, &IID_ID3D12InfoQueue, (void **)&c->info)))
		c->info = NULL;
	CHECK("queue", ID3D12Device_CreateCommandQueue(c->dev, &qd, &IID_ID3D12CommandQueue, (void **)&c->queue));
	CHECK("fence", ID3D12Device_CreateFence(c->dev, 0, D3D12_FENCE_FLAG_NONE, &IID_ID3D12Fence, (void **)&c->fence));
	c->event = CreateEventW(NULL, FALSE, FALSE, NULL);
	return 0;
}

static inline int util_wait(ID3D12Fence *fence, UINT64 value, HANDLE event)
{
	if (ID3D12Fence_GetCompletedValue(fence) >= value)
		return 0;
	CHECK("SetEventOnCompletion", ID3D12Fence_SetEventOnCompletion(fence, value, event));
	if (WaitForSingleObject(event, 10000) != WAIT_OBJECT_0) {
		printf("fence timeout\n");
		return 1;
	}
	return 0;
}

// Closes cl, runs it on the direct queue and waits for it.
static inline int util_run(struct ctx *c, ID3D12GraphicsCommandList *cl)
{
	ID3D12CommandList *lists[1] = { (ID3D12CommandList *)cl };

	CHECK("Close", ID3D12GraphicsCommandList_Close(cl));
	ID3D12CommandQueue_ExecuteCommandLists(c->queue, 1, lists);
	CHECK("Signal", ID3D12CommandQueue_Signal(c->queue, c->fence, ++c->fence_value));
	return util_wait(c->fence, c->fence_value, c->event);
}

static inline int util_list(struct ctx *c, D3D12_COMMAND_LIST_TYPE type, ID3D12CommandAllocator **alloc,
		     ID3D12GraphicsCommandList **cl)
{
	CHECK("allocator", ID3D12Device_CreateCommandAllocator(c->dev, type, &IID_ID3D12CommandAllocator, (void **)alloc));
	CHECK("list", ID3D12Device_CreateCommandList(c->dev, 0, type, *alloc, NULL, &IID_ID3D12GraphicsCommandList,
						     (void **)cl));
	return 0;
}

static inline int util_root_sig(struct ctx *c, const D3D12_ROOT_PARAMETER *params, UINT count, ID3D12RootSignature **out)
{
	D3D12_VERSIONED_ROOT_SIGNATURE_DESC desc;
	ID3DBlob *blob = NULL, *err = NULL;

	memset(&desc, 0, sizeof(desc));
	desc.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
	desc.Desc_1_0.NumParameters = count;
	desc.Desc_1_0.pParameters = params;
	CHECK("SerializeRootSignature", util_serialize_rs(&desc, &blob, &err));
	CHECK("CreateRootSignature",
	      ID3D12Device_CreateRootSignature(c->dev, 0, ID3D10Blob_GetBufferPointer(blob),
					       ID3D10Blob_GetBufferSize(blob), &IID_ID3D12RootSignature,
					       (void **)out));
	ID3D10Blob_Release(blob);
	if (err)
		ID3D10Blob_Release(err);
	return 0;
}

static inline void util_buffer_desc(D3D12_RESOURCE_DESC *d, UINT64 bytes, D3D12_RESOURCE_FLAGS flags)
{
	memset(d, 0, sizeof(*d));
	d->Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
	d->Width = bytes;
	d->Height = 1;
	d->DepthOrArraySize = 1;
	d->MipLevels = 1;
	d->SampleDesc.Count = 1;
	d->Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
	d->Flags = flags;
}

static inline int util_buffer(struct ctx *c, const D3D12_HEAP_PROPERTIES *hp, UINT64 bytes, D3D12_RESOURCE_FLAGS flags,
		       D3D12_RESOURCE_STATES state, ID3D12Resource **out)
{
	D3D12_RESOURCE_DESC rd;

	util_buffer_desc(&rd, bytes, flags);
	CHECK("buffer", ID3D12Device_CreateCommittedResource(c->dev, hp, D3D12_HEAP_FLAG_NONE, &rd, state, NULL,
							     &IID_ID3D12Resource, (void **)out));
	return 0;
}

static inline void util_transition(ID3D12GraphicsCommandList *cl, ID3D12Resource *res, D3D12_RESOURCE_STATES before,
			    D3D12_RESOURCE_STATES after)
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

// RUXNUMD_OCCLUSION=real or =raw: occlusion queries are counted; else
// (the default) the driver answers every one visible.
static inline BOOL util_occlusion_counted(void)
{
	char value[16];
	DWORD n = GetEnvironmentVariableA("RUXNUMD_OCCLUSION", value, sizeof(value));

	return (n == 4 && !lstrcmpiA(value, "real")) || (n == 3 && !lstrcmpiA(value, "raw"));
}

#endif
