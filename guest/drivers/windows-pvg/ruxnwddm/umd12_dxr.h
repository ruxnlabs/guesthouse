// SPDX-License-Identifier: MIT
// Included by umd12_ddi0082.c after rt_list. State objects arrive with
// resolved associations in the DDI's per-function summary.
#pragma once

typedef D3D12DDI_HSTATEOBJECT_0054 RT_HANDLE;
typedef D3D12DDI_STATE_SUBOBJECT_0054 RT_SUBOBJECT;
typedef D3D12DDIARG_CREATE_STATE_OBJECT_0054 RT_CREATE;
typedef D3D12DDIARG_ADD_TO_STATE_OBJECT_0072 RT_ADD;
typedef D3D12DDI_HRTSTATEOBJECT_0054 RT_RUNTIME;

#include "umd12_dxr_association.h"

typedef struct {
	ID3D12StateObject *object;
	ID3D12StateObjectProperties *properties;
} RT_STATE;

typedef struct {
	union {
		D3D12_DXIL_LIBRARY_DESC lib;
		D3D12_EXISTING_COLLECTION_DESC collection;
		D3D12_GLOBAL_ROOT_SIGNATURE global;
		D3D12_LOCAL_ROOT_SIGNATURE local;
		D3D12_SUBOBJECT_TO_EXPORTS_ASSOCIATION assoc;
	};
	void *container;
	LPCWSTR name;
} RT_DATA;

_Static_assert(sizeof(D3D12DDI_EXPORT_DESC_0054) == sizeof(D3D12_EXPORT_DESC), "DXR export size");
SAME_SLOT(D3D12DDI_EXPORT_DESC_0054, D3D12_EXPORT_DESC, Flags);
SAME_SLOT(D3D12DDI_HIT_GROUP_DESC_0054, D3D12_HIT_GROUP_DESC, IntersectionShaderImport);
SAME_SLOT(D3D12DDIARG_DISPATCH_RAYS_0054, D3D12_DISPATCH_RAYS_DESC, Depth);
_Static_assert(sizeof(D3D12DDIARG_DISPATCH_RAYS_0054) == sizeof(D3D12_DISPATCH_RAYS_DESC), "dispatch size");

static HRESULT rt_translate(const RT_SUBOBJECT *s, RT_DATA *data, D3D12_STATE_SUBOBJECT *out)
{
	out->Type = (D3D12_STATE_SUBOBJECT_TYPE)s->Type;
	out->pDesc = s->pDesc;
	switch (s->Type) {
	case D3D12DDI_STATE_SUBOBJECT_TYPE_DXIL_LIBRARY: {
		const D3D12DDI_DXIL_LIBRARY_DESC_0054 *l = s->pDesc;
		const UINT *code = l->pDXILLibrary;
		if (!code)
			return E_INVALIDARG;
		if (*code == UMD12_FOURCC_DXBC) {
			data->lib.DXILLibrary.pShaderBytecode = code;
			data->lib.DXILLibrary.BytecodeLength = code[6];
		} else {
			data->container = umd_dxbc_build(code, NULL, FALSE, &data->lib.DXILLibrary.BytecodeLength);
			if (!data->container)
				return E_INVALIDARG;
			data->lib.DXILLibrary.pShaderBytecode = data->container;
		}
		data->lib.NumExports = l->NumExports;
		data->lib.pExports = (const D3D12_EXPORT_DESC *)l->pExports;
		out->pDesc = &data->lib;
		break;
	}
	case D3D12DDI_STATE_SUBOBJECT_TYPE_GLOBAL_ROOT_SIGNATURE: {
		const D3D12DDI_GLOBAL_ROOT_SIGNATURE_0054 *g = s->pDesc;
		UMD12_ROOT_SIGNATURE *rs = g->hGlobalRootSignature.pDrvPrivate;
		data->global.pGlobalRootSignature = rs ? rs->inner : NULL;
		out->pDesc = &data->global;
		break;
	}
	case D3D12DDI_STATE_SUBOBJECT_TYPE_LOCAL_ROOT_SIGNATURE: {
		const D3D12DDI_LOCAL_ROOT_SIGNATURE_0054 *l = s->pDesc;
		UMD12_ROOT_SIGNATURE *rs = l->hLocalRootSignature.pDrvPrivate;
		data->local.pLocalRootSignature = rs ? rs->inner : NULL;
		out->pDesc = &data->local;
		break;
	}
	case D3D12DDI_STATE_SUBOBJECT_TYPE_EXISTING_COLLECTION: {
		const D3D12DDI_EXISTING_COLLECTION_DESC_0054 *c = s->pDesc;
		RT_STATE *state = c->hExistingCollection.pDrvPrivate;
		data->collection.pExistingCollection = state ? state->object : NULL;
		data->collection.NumExports = c->NumExports;
		data->collection.pExports = (const D3D12_EXPORT_DESC *)c->pExports;
		out->pDesc = &data->collection;
		break;
	}
	case D3D12DDI_STATE_SUBOBJECT_TYPE_RAYTRACING_PIPELINE_CONFIG:
		// 0075 and later include the skip flags in the same DDI subobject.
		out->Type = D3D12_STATE_SUBOBJECT_TYPE_RAYTRACING_PIPELINE_CONFIG1;
		break;
	case D3D12DDI_STATE_SUBOBJECT_TYPE_SHADER_EXPORT_SUMMARY:
		// A temporary placeholder preserves references into the array.
		out->Type = D3D12_STATE_SUBOBJECT_TYPE_NODE_MASK;
		out->pDesc = &data->global;
		break;
	default:
		break;
	}
	return S_OK;
}

static HRESULT rt_create(UMD12_DEVICE *dev, const RT_CREATE *args, RT_STATE *base, RT_STATE *state)
{
	UINT count = args->NumSubobjects, capacity = count;
	const RT_SUBOBJECT *src = args->pSubobjects;
	const D3D12DDI_FUNCTION_SUMMARY_0054 *summary = NULL;
	ID3D12Device7 *device = NULL;
	D3D12_STATE_SUBOBJECT *sub;
	RT_DATA *data;
	HRESULT hr = E_INVALIDARG;

	if (!state || !dev || !dev->inner || !src || !count || count > 65536)
		return E_INVALIDARG;
	umd_zero(state, sizeof(*state));
	for (UINT i = 0; i < count; ++i) {
		if (!src[i].pDesc)
			return E_INVALIDARG;
		if (src[i].Type == D3D12DDI_STATE_SUBOBJECT_TYPE_SHADER_EXPORT_SUMMARY)
			summary = src[i].pDesc;
	}
	if (summary) {
		if (summary->NumExportedFunctions > 65536 ||
		    (summary->NumExportedFunctions && !summary->pSummaries))
			return E_INVALIDARG;
		for (UINT i = 0; i < summary->NumExportedFunctions; ++i) {
			const D3D12DDI_FUNCTION_SUMMARY_NODE_0054 *node = &summary->pSummaries[i];
			if (node->NumAssociatedSubobjects > 65536u - capacity ||
			    (node->NumAssociatedSubobjects && !node->ppAssociatedSubobjects))
				return E_INVALIDARG;
			capacity += node->NumAssociatedSubobjects;
		}
	}
	sub = umd_alloc(capacity * sizeof(*sub));
	data = umd_alloc(capacity * sizeof(*data));
	if (!sub || !data) {
		umd_free(sub);
		umd_free(data);
		return E_OUTOFMEMORY;
	}
	umd_zero(data, capacity * sizeof(*data));
	for (UINT i = 0; i < count; ++i) {
		hr = rt_translate(&src[i], &data[i], &sub[i]);
		if (FAILED(hr))
			goto done;
	}
	if (summary) {
		for (UINT i = 0; i < summary->NumExportedFunctions; ++i) {
			const D3D12DDI_FUNCTION_SUMMARY_NODE_0054 *node = &summary->pSummaries[i];
			for (UINT j = 0; j < node->NumAssociatedSubobjects; ++j) {
				const RT_SUBOBJECT *target = node->ppAssociatedSubobjects[j];
				if (!target || target->Type != D3D12DDI_STATE_SUBOBJECT_TYPE_LOCAL_ROOT_SIGNATURE)
					continue;
				UINT k = 0;
				enum rt_association assoc = rt_association_index(src, args->NumSubobjects, target,
										  base != NULL, &k);
				if (assoc == RT_ASSOC_INHERITED)
					continue;
				if (assoc == RT_ASSOC_INVALID) {
					hr = E_INVALIDARG;
					goto done;
				}
				RT_DATA *d = &data[count];
				d->name = node->ExportNameUnmangled ? node->ExportNameUnmangled : node->ExportNameMangled;
				d->assoc.pSubobjectToAssociate = &sub[k];
				d->assoc.NumExports = 1;
				d->assoc.pExports = &d->name;
				sub[count].Type = D3D12_STATE_SUBOBJECT_TYPE_SUBOBJECT_TO_EXPORTS_ASSOCIATION;
				sub[count++].pDesc = &d->assoc;
			}
		}
	}
	D3D12_STATE_OBJECT_DESC desc = {(D3D12_STATE_OBJECT_TYPE)args->Type, count, sub};
	hr = ID3D12Device_QueryInterface(dev->inner, &IID_ID3D12Device7, (void **)&device);
	if (FAILED(hr))
		goto done;
	if (base)
		hr = ID3D12Device7_AddToStateObject(device, &desc, base->object, &IID_ID3D12StateObject,
						    (void **)&state->object);
	else
		hr = ID3D12Device7_CreateStateObject(device, &desc, &IID_ID3D12StateObject, (void **)&state->object);
	ID3D12Device7_Release(device);
	if (SUCCEEDED(hr)) {
		hr = ID3D12StateObject_QueryInterface(state->object, &IID_ID3D12StateObjectProperties,
						       (void **)&state->properties);
		if (FAILED(hr)) {
			ID3D12StateObject_Release(state->object);
			state->object = NULL;
		}
	}
done:
	if (FAILED(hr))
		umd_logf("umd12 DXR state object failed hr=0x%08lx subobjects=%u grow=%u",
			 (ULONG64)(ULONG)hr, (ULONG64)count, (ULONG64)(base != NULL));
	for (UINT i = 0; i < count; ++i)
		umd_free(data[i].container);
	umd_free(data);
	umd_free(sub);
	return hr;
}

static SIZE_T APIENTRY rt_state_size(D3D12DDI_HDEVICE h, const RT_CREATE *a)
{
	(void)h;
	(void)a;
	return sizeof(RT_STATE);
}
static SIZE_T APIENTRY rt_add_size(D3D12DDI_HDEVICE h, const RT_ADD *a)
{
	(void)h;
	(void)a;
	return sizeof(RT_STATE);
}
static HRESULT APIENTRY rt_state_create(D3D12DDI_HDEVICE h, const RT_CREATE *a, RT_HANDLE s, RT_RUNTIME r)
{
	(void)r;
	return a ? rt_create(h.pDrvPrivate, a, NULL, s.pDrvPrivate) : E_INVALIDARG;
}
static HRESULT APIENTRY rt_state_add(D3D12DDI_HDEVICE h, const RT_ADD *a, RT_HANDLE s, RT_RUNTIME r)
{
	(void)r;
	if (!a || !a->StateObjectToGrowFrom.pDrvPrivate)
		return E_INVALIDARG;
	RT_CREATE desc = {a->Type, a->NumSubobjects, a->pSubobjects};
	return rt_create(h.pDrvPrivate, &desc, a->StateObjectToGrowFrom.pDrvPrivate, s.pDrvPrivate);
}
static void APIENTRY rt_destroy(D3D12DDI_HDEVICE h, RT_HANDLE s)
{
	(void)h;
	RT_STATE *state = s.pDrvPrivate;
	if (state->properties)
		ID3D12StateObjectProperties_Release(state->properties);
	if (state->object)
		ID3D12StateObject_Release(state->object);
}
static void *APIENTRY rt_identifier(RT_HANDLE s, LPCWSTR name)
{
	RT_STATE *state = s.pDrvPrivate;
	return ID3D12StateObjectProperties_GetShaderIdentifier(state->properties, name);
}
static UINT APIENTRY rt_shader_stack(RT_HANDLE s, LPCWSTR name)
{
	RT_STATE *state = s.pDrvPrivate;
	return (UINT)ID3D12StateObjectProperties_GetShaderStackSize(state->properties, name);
}
static UINT APIENTRY rt_pipeline_stack(RT_HANDLE s)
{
	RT_STATE *state = s.pDrvPrivate;
	return (UINT)ID3D12StateObjectProperties_GetPipelineStackSize(state->properties);
}
static void APIENTRY rt_set_stack(RT_HANDLE s, UINT size)
{
	RT_STATE *state = s.pDrvPrivate;
	ID3D12StateObjectProperties_SetPipelineStackSize(state->properties, size);
}
static void APIENTRY rt_set_state(D3D12DDI_HCOMMANDLIST h, RT_HANDLE s)
{
	ID3D12GraphicsCommandList4 *list = rt_list(h);
	RT_STATE *state = s.pDrvPrivate;
	if (list)
		ID3D12GraphicsCommandList4_SetPipelineState1(list, state ? state->object : NULL);
}
static void APIENTRY rt_dispatch(D3D12DDI_HCOMMANDLIST h, const D3D12DDIARG_DISPATCH_RAYS_0054 *args)
{
	ID3D12GraphicsCommandList4 *list = rt_list(h);
	D3D12_DISPATCH_RAYS_DESC desc;
	if (list && args) {
		umd_copy(&desc, args, sizeof(desc));
		ID3D12GraphicsCommandList4_DispatchRays(list, &desc);
	}
}
