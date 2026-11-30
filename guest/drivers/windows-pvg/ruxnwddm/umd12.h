// SPDX-License-Identifier: MIT
//
// WDDM Direct3D 12 user-mode driver (OpenAdapter12) for ruxnumd.dll.
// Implements D3D12DDI_SUPPORTED_0022 over DXMT's ruxnd3d12[_32].dll,
// ruxndxgi[_32].dll, and winemetal[32].dll, with zero-copy WDDM flips.

#ifndef RUXNWDDM_UMD12_H
#define RUXNWDDM_UMD12_H

#define COBJMACROS
#include "umd.h"
#include <d3d12umddi.h>
#include <d3d12.h>
#include <dxgi1_4.h>

#define UMD12_MOST_ELEMENTS	32

typedef struct umd12_adapter {
	D3D12DDI_HRTADAPTER runtime;
	D3DDDI_ADAPTERCALLBACKS callbacks;
	D3D12DDI_HRTTABLE cl_table;
} UMD12_ADAPTER;

typedef struct umd12_device {
	UMD12_ADAPTER *adapter;
	D3D12DDI_HRTDEVICE runtime;
	const D3DDDI_DEVICECALLBACKS *kt;
	const D3D12DDI_CORELAYER_DEVICECALLBACKS_0022 *core;
	UINT interface_version;
	UINT runtime_version;
	ID3D12Device *inner;
	CRITICAL_SECTION lock;
	BOOL lock_ready;
	BOOL removed;
	struct umd12_command_queue *last_queue;
} UMD12_DEVICE;

typedef struct umd12_heap {
	ID3D12Heap *inner;
	ID3D12Resource *mapped_buf;
	struct umd12_resource *committed_res;
	D3D12_HEAP_DESC desc;
	D3DKMT_HANDLE allocation;
	void *mapped;
	UINT map_refs;
	UINT64 next_offset;
} UMD12_HEAP;

typedef struct umd12_resource {
	ID3D12Resource *inner;
	UMD12_HEAP *heap;
	D3D12DDI_HRTRESOURCE runtime;
	D3D12_RESOURCE_DESC desc;
	D3DKMT_HANDLE allocation;
	D3DKMT_HANDLE kernel_resource;
	ULONG64 surface_token;
	BOOL primary;
	BOOL owns_inner;
} UMD12_RESOURCE;

typedef struct umd12_descriptor_heap {
	ID3D12DescriptorHeap *inner;
	D3D12_DESCRIPTOR_HEAP_TYPE type;
	UINT increment;
	D3D12_CPU_DESCRIPTOR_HANDLE cpu_start;
	D3D12_GPU_DESCRIPTOR_HANDLE gpu_start;
} UMD12_DESCRIPTOR_HEAP;

typedef struct umd12_root_signature {
	ID3D12RootSignature *inner;
} UMD12_ROOT_SIGNATURE;

typedef struct umd12_shader {
	void *dxbc;
	SIZE_T bytes;
} UMD12_SHADER;

typedef struct umd12_blend_state {
	D3D12_BLEND_DESC desc;
} UMD12_BLEND_STATE;

typedef struct umd12_rasterizer_state {
	D3D12_RASTERIZER_DESC desc;
} UMD12_RASTERIZER_STATE;

typedef struct umd12_depth_stencil_state {
	D3D12_DEPTH_STENCIL_DESC desc;
} UMD12_DEPTH_STENCIL_STATE;

typedef struct umd12_element_layout {
	D3D12_INPUT_ELEMENT_DESC elements[UMD12_MOST_ELEMENTS];
	UINT input_regs[UMD12_MOST_ELEMENTS];
	UINT count;
} UMD12_ELEMENT_LAYOUT;

typedef struct umd12_pipeline_state {
	ID3D12PipelineState *inner;
} UMD12_PIPELINE_STATE;

typedef struct umd12_command_allocator {
	ID3D12CommandAllocator *inner;
	D3D12_COMMAND_LIST_TYPE type;
} UMD12_COMMAND_ALLOCATOR;

typedef struct umd12_command_list {
	ID3D12GraphicsCommandList *inner;
	UMD12_DEVICE *dev;
	D3D12DDI_HRTCOMMANDLIST runtime;
	D3D12_COMMAND_LIST_TYPE type;
	BOOL has_present;
	BOOL closed;
} UMD12_COMMAND_LIST;

typedef struct umd12_command_queue {
	ID3D12CommandQueue *inner;
	ID3D12Fence *internal_fence;
	HANDLE internal_event;
	UINT64 internal_value;
	HANDLE kernel_ctx;
	D3D12DDI_HRTCOMMANDQUEUE runtime;
	UMD12_DEVICE *dev;
} UMD12_COMMAND_QUEUE;

typedef struct umd12_fence {
	D3D12DDI_FENCE ddi;
	UINT64 last_value;
} UMD12_FENCE;

typedef struct umd12_query_heap {
	ID3D12QueryHeap *inner;
} UMD12_QUERY_HEAP;

typedef struct umd12_command_signature {
	ID3D12CommandSignature *inner;
} UMD12_COMMAND_SIGNATURE;

// umd12_adapter.c
__declspec(dllexport) HRESULT APIENTRY OpenAdapter12(D3D12DDIARG_OPENADAPTER *args);

// umd12_inner.c
HRESULT umd12_inner_create_device(UMD12_DEVICE *dev);
HRESULT umd12_inner_serialize_rootsig(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC *desc, ID3DBlob **blob);
BOOL umd12_inner_surface_next(UINT width, UINT height);
BOOL umd12_inner_surface_import_next(ULONG64 token, UINT width, UINT height);
ULONG64 umd12_inner_surface_token(void);
BOOL umd12_inner_work_lost(UMD12_DEVICE *dev);
void umd12_lock(UMD12_DEVICE *dev);
void umd12_unlock(UMD12_DEVICE *dev);
HRESULT umd12_error(UMD12_DEVICE *dev, HRESULT hr, const char *what);
D3D12_RESOURCE_STATES umd12_res_states(D3D12DDI_RESOURCE_STATES s);

// umd_dxbc.c
void *umd_dxbc_build(const UINT *code, const D3D11_1DDIARG_STAGE_IO_SIGNATURES *sig, BOOL pixel,
		     SIZE_T *bytes);

// umd12_device.c
void umd12_fill_device_core(D3D12DDI_DEVICE_FUNCS_CORE_0022 *f);
SIZE_T APIENTRY umd12_calc_private_device_size(D3D12DDI_HADAPTER adapter,
						const D3D12DDIARG_CALCPRIVATEDEVICESIZE *args);
HRESULT APIENTRY umd12_create_device(D3D12DDI_HADAPTER adapter,
				     const D3D12DDIARG_CREATEDEVICE_0003 *args);
void APIENTRY umd12_destroy_device(D3D12DDI_HDEVICE h);

// umd12_resource.c
void umd12_fill_resource_funcs(D3D12DDI_DEVICE_FUNCS_CORE_0022 *f);

// umd12_state.c
void umd12_fill_state_funcs(D3D12DDI_DEVICE_FUNCS_CORE_0022 *f);

// umd12_cmdlist.c
void umd12_fill_cmdlist_device_funcs(D3D12DDI_DEVICE_FUNCS_CORE_0022 *f);
void umd12_fill_cmdlist_3d(D3D12DDI_COMMAND_LIST_FUNCS_3D_0022 *f);
void umd12_fill_cmdqueue_core(D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001 *f);
void umd12_queue_drain(UMD12_COMMAND_QUEUE *q);

// umd12_present.c
void APIENTRY umd12_cl_present(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HCOMMANDQUEUE hq,
			       const D3D12DDIARG_PRESENT_0001 *args,
			       D3D12DDI_PRESENT_0003 *out);
void APIENTRY umd12_cl_blt(D3D12DDI_HCOMMANDLIST hcl, const D3D12DDIARG_BLT *args);
void umd12_fill_dxgi(void *table, SIZE_T bytes);

#endif
