// SPDX-License-Identifier: MIT
//
// WDDM Direct3D 12 command lists, command queues, and fence synchronization.

#include "umd12.h"

static UMD12_DEVICE *dev_of(D3D12DDI_HDEVICE h)
{
	return h.pDrvPrivate;
}

static UMD12_COMMAND_LIST *cl_of(D3D12DDI_HCOMMANDLIST h)
{
	return h.pDrvPrivate;
}

static D3D12_COMMAND_LIST_TYPE translate_cl_type(D3D12DDI_COMMAND_LIST_TYPE t,
						 D3D12DDI_COMMAND_QUEUE_FLAGS qf)
{
	if (t == D3D12DDI_COMMAND_LIST_TYPE_BUNDLE)
		return D3D12_COMMAND_LIST_TYPE_BUNDLE;
	if (qf & D3D12DDI_COMMAND_QUEUE_FLAG_3D)
		return D3D12_COMMAND_LIST_TYPE_DIRECT;
	if (qf & D3D12DDI_COMMAND_QUEUE_FLAG_COMPUTE)
		return D3D12_COMMAND_LIST_TYPE_COMPUTE;
	if (qf & D3D12DDI_COMMAND_QUEUE_FLAG_COPY)
		return D3D12_COMMAND_LIST_TYPE_COPY;
	return D3D12_COMMAND_LIST_TYPE_DIRECT;
}

static SIZE_T APIENTRY calc_cl_size12(D3D12DDI_HDEVICE h,
				      const D3D12DDIARG_CREATE_COMMAND_LIST_0001 *args)
{
	UNREFERENCED_PARAMETER(h);
	UNREFERENCED_PARAMETER(args);
	return sizeof(UMD12_COMMAND_LIST);
}

static HRESULT APIENTRY create_cl12(D3D12DDI_HDEVICE h,
				    const D3D12DDIARG_CREATE_COMMAND_LIST_0001 *args)
{
	UMD12_DEVICE *dev = dev_of(h);
	UMD12_COMMAND_LIST *cl;
	UMD12_COMMAND_ALLOCATOR *ca;
	D3D12_COMMAND_LIST_TYPE type;
	HRESULT hr;

	if (!args || !args->hDrvCommandList.pDrvPrivate)
		return E_INVALIDARG;
	cl = args->hDrvCommandList.pDrvPrivate;
	ca = args->hDrvCommandAllocator.pDrvPrivate;
	umd_zero(cl, sizeof(*cl));
	cl->dev = dev;
	cl->runtime = args->hRTCommandList;
	type = translate_cl_type(args->Type, args->QueueFlags);
	cl->type = type;
	if (!ca || !ca->inner)
		return E_INVALIDARG;
	hr = ID3D12Device_CreateCommandList(dev->inner, args->NodeMask ? args->NodeMask : 0, type,
					    ca->inner, NULL, &IID_ID3D12GraphicsCommandList,
					    (void **)&cl->inner);
	if (FAILED(hr))
		return umd12_error(dev, hr, "umd12 CreateCommandList failed");
	if (dev->core && dev->core->pfnSetCommandListDDITableCb &&
	    dev->adapter && dev->adapter->cl_table.handle)
		dev->core->pfnSetCommandListDDITableCb(args->hRTCommandList, dev->adapter->cl_table);
	return S_OK;
}

static void APIENTRY destroy_cl12(D3D12DDI_HDEVICE h, D3D12DDI_HCOMMANDLIST hcl)
{
	UMD12_COMMAND_LIST *cl = cl_of(hcl);

	UNREFERENCED_PARAMETER(h);
	if (cl && cl->inner) {
		ID3D12GraphicsCommandList_Release(cl->inner);
		cl->inner = NULL;
	}
}

void umd12_fill_cmdlist_device_funcs(D3D12DDI_DEVICE_FUNCS_CORE_0022 *f)
{
	f->pfnCalcPrivateCommandListSize = calc_cl_size12;
	f->pfnCreateCommandList = create_cl12;
	f->pfnDestroyCommandList = destroy_cl12;
}

static void APIENTRY cl_close12(D3D12DDI_HCOMMANDLIST hcl)
{
	UMD12_COMMAND_LIST *cl = cl_of(hcl);
	HRESULT hr;

	if (!cl || !cl->inner)
		return;
	hr = ID3D12GraphicsCommandList_Close(cl->inner);
	cl->closed = SUCCEEDED(hr);
	if (FAILED(hr) && cl->dev && cl->dev->core && cl->dev->core->pfnSetCommandListErrorCb) {
		umd_log("umd12 cl Close failed", (ULONG)hr);
		cl->dev->core->pfnSetCommandListErrorCb(cl->runtime, hr);
	}
}

static void APIENTRY cl_reset12(D3D12DDI_HCOMMANDLIST hcl,
				const D3D12DDIARG_RESETCOMMANDLIST *args)
{
	UMD12_COMMAND_LIST *cl = cl_of(hcl);
	UMD12_COMMAND_ALLOCATOR *ca;
	HRESULT hr;

	if (!cl || !cl->inner || !args)
		return;
	ca = args->hDrvCommandAllocator.pDrvPrivate;
	cl->has_present = FALSE;
	cl->closed = FALSE;
	hr = ID3D12GraphicsCommandList_Reset(cl->inner, ca ? ca->inner : NULL, NULL);
	if (SUCCEEDED(hr) && cl->dev && cl->dev->core && cl->dev->core->pfnSetCommandListDDITableCb &&
	    cl->dev->adapter && cl->dev->adapter->cl_table.handle)
		cl->dev->core->pfnSetCommandListDDITableCb(cl->runtime, cl->dev->adapter->cl_table);
	if (FAILED(hr) && cl->dev && cl->dev->core && cl->dev->core->pfnSetCommandListErrorCb)
		cl->dev->core->pfnSetCommandListErrorCb(cl->runtime, hr);
}

static void APIENTRY cl_draw12(D3D12DDI_HCOMMANDLIST hcl, UINT vtx_count, UINT inst_count,
			       UINT start_vtx, UINT start_inst)
{
	ID3D12GraphicsCommandList_DrawInstanced(cl_of(hcl)->inner, vtx_count, inst_count,
						start_vtx, start_inst);
}

static void APIENTRY cl_draw_indexed12(D3D12DDI_HCOMMANDLIST hcl, UINT idx_count, UINT inst_count,
				       UINT start_idx, INT base_vtx, UINT start_inst)
{
	ID3D12GraphicsCommandList_DrawIndexedInstanced(cl_of(hcl)->inner, idx_count, inst_count,
						       start_idx, base_vtx, start_inst);
}

static void APIENTRY cl_dispatch12(D3D12DDI_HCOMMANDLIST hcl, UINT x, UINT y, UINT z)
{
	ID3D12GraphicsCommandList_Dispatch(cl_of(hcl)->inner, x, y, z);
}

static void APIENTRY cl_clear_uav_uint12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_GPU_DESCRIPTOR_HANDLE gpu,
					 D3D12DDI_CPU_DESCRIPTOR_HANDLE cpu, D3D12DDI_HRESOURCE hres,
					 const UINT vals[4], UINT num_rects, const D3D12DDI_RECT *rects)
{
	UMD12_RESOURCE *r = hres.pDrvPrivate;
	D3D12_GPU_DESCRIPTOR_HANDLE hgpu = { gpu.ptr };
	D3D12_CPU_DESCRIPTOR_HANDLE hcpu = { cpu.ptr };

	ID3D12GraphicsCommandList_ClearUnorderedAccessViewUint(
		cl_of(hcl)->inner, hgpu, hcpu, r ? r->inner : NULL, vals, num_rects, rects);
}

static void APIENTRY cl_clear_uav_float12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_GPU_DESCRIPTOR_HANDLE gpu,
					  D3D12DDI_CPU_DESCRIPTOR_HANDLE cpu, D3D12DDI_HRESOURCE hres,
					  const FLOAT vals[4], UINT num_rects, const D3D12DDI_RECT *rects)
{
	UMD12_RESOURCE *r = hres.pDrvPrivate;
	D3D12_GPU_DESCRIPTOR_HANDLE hgpu = { gpu.ptr };
	D3D12_CPU_DESCRIPTOR_HANDLE hcpu = { cpu.ptr };

	ID3D12GraphicsCommandList_ClearUnorderedAccessViewFloat(
		cl_of(hcl)->inner, hgpu, hcpu, r ? r->inner : NULL, vals, num_rects, rects);
}

static void APIENTRY cl_clear_rtv12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_CPU_DESCRIPTOR_HANDLE cpu,
				    const FLOAT color[4], UINT num_rects, const D3D12DDI_RECT *rects)
{
	D3D12_CPU_DESCRIPTOR_HANDLE hcpu = { cpu.ptr };

	ID3D12GraphicsCommandList_ClearRenderTargetView(cl_of(hcl)->inner, hcpu, color,
							num_rects, rects);
}

static void APIENTRY cl_clear_dsv12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_CPU_DESCRIPTOR_HANDLE cpu,
				    UINT flags, FLOAT depth, UINT8 stencil, UINT num_rects,
				    const D3D12DDI_RECT *rects)
{
	D3D12_CPU_DESCRIPTOR_HANDLE hcpu = { cpu.ptr };

	ID3D12GraphicsCommandList_ClearDepthStencilView(cl_of(hcl)->inner, hcpu,
							(D3D12_CLEAR_FLAGS)flags, depth, stencil,
							num_rects, rects);
}

static void APIENTRY cl_discard12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HRESOURCE hres,
				  const D3D12DDIARG_DISCARD_RESOURCE_0003 *args)
{
	UMD12_RESOURCE *r = hres.pDrvPrivate;
	D3D12_DISCARD_REGION reg;

	if (!r || !r->inner)
		return;
	if (!args) {
		ID3D12GraphicsCommandList_DiscardResource(cl_of(hcl)->inner, r->inner, NULL);
		return;
	}
	reg.NumRects = args->NumRects;
	reg.pRects = args->pRects;
	reg.FirstSubresource = args->FirstSubresource;
	reg.NumSubresources = args->NumSubresources;
	ID3D12GraphicsCommandList_DiscardResource(cl_of(hcl)->inner, r->inner, &reg);
}

static void fill_copy_loc(const D3D12DDIARG_BUFFER_PLACEMENT *bp, D3D12DDIARG_PLACED_RESOURCE pr,
			  D3D12_TEXTURE_COPY_LOCATION *loc)
{
	UMD12_RESOURCE *r = bp ? bp->BaseAddress.UMD.hResource.pDrvPrivate : NULL;

	umd_zero(loc, sizeof(*loc));
	loc->pResource = r ? r->inner : NULL;
	if (pr.Layout == D3D12DDI_RL_SELECT_SUBRESOURCE) {
		loc->Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
		loc->SubresourceIndex = (UINT)(ULONG_PTR)pr.pLayout;
	} else if (pr.Layout == D3D12DDI_RL_PLACED_PHYSICAL_SUBRESOURCE_PITCHED && pr.pLayout) {
		const D3D12DDIARG_PHYSICAL_SUBRESOURCE_PITCHED_LAYOUT *l = pr.pLayout;

		loc->Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
		loc->PlacedFootprint.Offset = bp ? bp->BaseAddress.UMD.Offset : 0;
		loc->PlacedFootprint.Footprint.Format = l->Format;
		loc->PlacedFootprint.Footprint.Width = l->PhysicalWidth;
		loc->PlacedFootprint.Footprint.Height = l->PhysicalHeight;
		loc->PlacedFootprint.Footprint.Depth = l->PhysicalDepth;
		loc->PlacedFootprint.Footprint.RowPitch = l->Pitch;
	} else if (pr.Layout == D3D12DDI_RL_PLACED_VIRTUAL_SUBRESOURCE_PITCHED && pr.pLayout) {
		const D3D12DDIARG_VIRTUAL_SUBRESOURCE_PITCHED_LAYOUT *l = pr.pLayout;

		loc->Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
		loc->PlacedFootprint.Offset = bp ? bp->BaseAddress.UMD.Offset : 0;
		loc->PlacedFootprint.Footprint.Format = l->Format;
		loc->PlacedFootprint.Footprint.Width = l->VirtualWidth;
		loc->PlacedFootprint.Footprint.Height = l->VirtualHeight;
		loc->PlacedFootprint.Footprint.Depth = l->VirtualDepth;
		loc->PlacedFootprint.Footprint.RowPitch = l->Pitch;
	}
}

static void APIENTRY cl_copy_tex12(D3D12DDI_HCOMMANDLIST hcl,
				   const D3D12DDIARG_BUFFER_PLACEMENT *dst_bp,
				   D3D12DDIARG_PLACED_RESOURCE dst_pr,
				   UINT dst_x, UINT dst_y, UINT dst_z,
				   const D3D12DDIARG_BUFFER_PLACEMENT *src_bp,
				   D3D12DDIARG_PLACED_RESOURCE src_pr,
				   const D3D12DDI_BOX *src_box)
{
	D3D12_TEXTURE_COPY_LOCATION dloc, sloc;
	D3D12_BOX box;

	fill_copy_loc(dst_bp, dst_pr, &dloc);
	fill_copy_loc(src_bp, src_pr, &sloc);
	if (!dloc.pResource || !sloc.pResource)
		return;
	if (src_box) {
		box.left = (UINT)src_box->Left;
		box.top = (UINT)src_box->Top;
		box.front = (UINT)src_box->Front;
		box.right = (UINT)src_box->Right;
		box.bottom = (UINT)src_box->Bottom;
		box.back = (UINT)src_box->Back;
	}
	ID3D12GraphicsCommandList_CopyTextureRegion(cl_of(hcl)->inner, &dloc, dst_x, dst_y, dst_z,
						    &sloc, src_box ? &box : NULL);
}

static void APIENTRY cl_res_copy12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HRESOURCE hdst,
				   D3D12DDI_HRESOURCE hsrc)
{
	UMD12_RESOURCE *dst = hdst.pDrvPrivate;
	UMD12_RESOURCE *src = hsrc.pDrvPrivate;

	if (dst && dst->inner && src && src->inner)
		ID3D12GraphicsCommandList_CopyResource(cl_of(hcl)->inner, dst->inner, src->inner);
}

static void APIENTRY cl_copy_buf12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDIARG_BUFFER_PLACEMENT dst,
				   D3D12DDIARG_BUFFER_PLACEMENT src, UINT64 bytes)
{
	UMD12_RESOURCE *dr = dst.BaseAddress.UMD.hResource.pDrvPrivate;
	UMD12_RESOURCE *sr = src.BaseAddress.UMD.hResource.pDrvPrivate;

	if (dr && dr->inner && sr && sr->inner)
		ID3D12GraphicsCommandList_CopyBufferRegion(
			cl_of(hcl)->inner, dr->inner, dst.BaseAddress.UMD.Offset,
			sr->inner, src.BaseAddress.UMD.Offset, bytes);
}

static void APIENTRY cl_resolve12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HRESOURCE hdst, UINT dst_sub,
				  D3D12DDI_HRESOURCE hsrc, UINT src_sub, DXGI_FORMAT fmt)
{
	UMD12_RESOURCE *dst = hdst.pDrvPrivate;
	UMD12_RESOURCE *src = hsrc.pDrvPrivate;

	if (dst && dst->inner && src && src->inner)
		ID3D12GraphicsCommandList_ResolveSubresource(
			cl_of(hcl)->inner, dst->inner, dst_sub, src->inner, src_sub, fmt);
}

static void APIENTRY cl_exec_bundle12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HCOMMANDLIST hbundle)
{
	UMD12_COMMAND_LIST *b = cl_of(hbundle);

	if (b && b->inner)
		ID3D12GraphicsCommandList_ExecuteBundle(cl_of(hcl)->inner, b->inner);
}

static void APIENTRY cl_exec_indirect12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HCOMMANDSIGNATURE hcs,
					UINT max_cnt, D3D12DDIARG_BUFFER_PLACEMENT arg_bp,
					D3D12DDIARG_BUFFER_PLACEMENT cnt_bp)
{
	UMD12_COMMAND_SIGNATURE *cs = hcs.pDrvPrivate;
	UMD12_RESOURCE *ar = arg_bp.BaseAddress.UMD.hResource.pDrvPrivate;
	UMD12_RESOURCE *cr = cnt_bp.BaseAddress.UMD.hResource.pDrvPrivate;

	if (!cs || !cs->inner || !ar || !ar->inner)
		return;
	ID3D12GraphicsCommandList_ExecuteIndirect(
		cl_of(hcl)->inner, cs->inner, max_cnt, ar->inner, arg_bp.BaseAddress.UMD.Offset,
		cr ? cr->inner : NULL, cnt_bp.BaseAddress.UMD.Offset);
}

static void APIENTRY cl_barrier12(D3D12DDI_HCOMMANDLIST hcl, UINT count,
				  const D3D12DDIARG_RESOURCE_BARRIER_0022 *barriers)
{
	D3D12_RESOURCE_BARRIER stack_b[16], *b = stack_b;
	UINT i, valid = 0;

	if (!count || !barriers)
		return;
	if (count > ARRAYSIZE(stack_b)) {
		b = umd_alloc(count * sizeof(*b));
		if (!b)
			return;
	}
	for (i = 0; i < count; i++) {
		const D3D12DDIARG_RESOURCE_BARRIER_0022 *s = &barriers[i];
		D3D12_RESOURCE_BARRIER *d = &b[valid];

		umd_zero(d, sizeof(*d));
		d->Flags = (D3D12_RESOURCE_BARRIER_FLAGS)(s->Flags & 0x3);
		if (s->Type == D3D12DDI_RESOURCE_BARRIER_TYPE_TRANSITION) {
			UMD12_RESOURCE *r = s->Transition.hResource.pDrvPrivate;

			if (!r || !r->inner)
				continue;
			d->Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
			d->Transition.pResource = r->inner;
			d->Transition.Subresource = s->Transition.Subresource;
			d->Transition.StateBefore = umd12_res_states(s->Transition.StateBefore);
			d->Transition.StateAfter = umd12_res_states(s->Transition.StateAfter);
			valid++;
		} else if (s->Type == D3D12DDI_RESOURCE_BARRIER_TYPE_UAV) {
			UMD12_RESOURCE *r = s->UAV.hResource.pDrvPrivate;

			d->Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
			d->UAV.pResource = r ? r->inner : NULL;
			valid++;
		}
	}
	if (valid)
		ID3D12GraphicsCommandList_ResourceBarrier(cl_of(hcl)->inner, valid, b);
	if (b != stack_b)
		umd_free(b);
}

static void APIENTRY cl_begin_query12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HQUERYHEAP hqh,
				      D3D12DDI_QUERY_TYPE type, UINT idx)
{
	UMD12_QUERY_HEAP *qh = hqh.pDrvPrivate;

	if (qh && qh->inner)
		ID3D12GraphicsCommandList_BeginQuery(cl_of(hcl)->inner, qh->inner,
						     (D3D12_QUERY_TYPE)type, idx);
}

static void APIENTRY cl_end_query12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HQUERYHEAP hqh,
				    D3D12DDI_QUERY_TYPE type, UINT idx)
{
	UMD12_QUERY_HEAP *qh = hqh.pDrvPrivate;

	if (qh && qh->inner)
		ID3D12GraphicsCommandList_EndQuery(cl_of(hcl)->inner, qh->inner,
						   (D3D12_QUERY_TYPE)type, idx);
}

static void APIENTRY cl_resolve_query12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HQUERYHEAP hqh,
					D3D12DDI_QUERY_TYPE type, UINT start, UINT count,
					D3D12DDI_HRESOURCE hdst, UINT64 offset)
{
	UMD12_QUERY_HEAP *qh = hqh.pDrvPrivate;
	UMD12_RESOURCE *dst = hdst.pDrvPrivate;

	if (qh && qh->inner && dst && dst->inner)
		ID3D12GraphicsCommandList_ResolveQueryData(
			cl_of(hcl)->inner, qh->inner, (D3D12_QUERY_TYPE)type,
			start, count, dst->inner, offset);
}

static void APIENTRY cl_set_predication12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HRESOURCE hres,
					  UINT64 offset, D3D12DDI_PREDICATION_OP op)
{
	UMD12_RESOURCE *r = hres.pDrvPrivate;

	UNREFERENCED_PARAMETER(hcl);
	UNREFERENCED_PARAMETER(offset);
	UNREFERENCED_PARAMETER(op);
	// DXMT's SetPredication hits IMPLEMENT_ME even when clearing with NULL on Reset/ClearState.
	if (r && r->inner)
		umd_log("umd12 cl SetPredication ignored", (ULONG64)op);
}

static void APIENTRY cl_ia_topology12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_PRIMITIVE_TOPOLOGY topo)
{
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl_of(hcl)->inner,
							 (D3D12_PRIMITIVE_TOPOLOGY)topo);
}

static void APIENTRY cl_rs_viewports12(D3D12DDI_HCOMMANDLIST hcl, UINT count,
				       const D3D12DDI_VIEWPORT *vps)
{
	_Static_assert(sizeof(D3D12DDI_VIEWPORT) == sizeof(D3D12_VIEWPORT), "viewport size");
	ID3D12GraphicsCommandList_RSSetViewports(cl_of(hcl)->inner, count,
						 (const D3D12_VIEWPORT *)vps);
}

static void APIENTRY cl_rs_scissors12(D3D12DDI_HCOMMANDLIST hcl, UINT count,
				      const D3D12DDI_RECT *rects)
{
	ID3D12GraphicsCommandList_RSSetScissorRects(cl_of(hcl)->inner, count, rects);
}

static void APIENTRY cl_om_blend12(D3D12DDI_HCOMMANDLIST hcl, const FLOAT factor[4])
{
	ID3D12GraphicsCommandList_OMSetBlendFactor(cl_of(hcl)->inner, factor);
}

static void APIENTRY cl_om_stencil12(D3D12DDI_HCOMMANDLIST hcl, UINT ref)
{
	ID3D12GraphicsCommandList_OMSetStencilRef(cl_of(hcl)->inner, ref);
}

static void APIENTRY cl_set_pso12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HPIPELINESTATE hpso)
{
	UMD12_PIPELINE_STATE *pso = hpso.pDrvPrivate;

	if (pso && pso->inner)
		ID3D12GraphicsCommandList_SetPipelineState(cl_of(hcl)->inner, pso->inner);
}

static void APIENTRY cl_set_descheaps12(D3D12DDI_HCOMMANDLIST hcl, UINT count,
					D3D12DDI_HDESCRIPTORHEAP *heaps)
{
	ID3D12DescriptorHeap *inner[4];
	UINT i, n = count > 4 ? 4 : count;

	for (i = 0; i < n; i++) {
		UMD12_DESCRIPTOR_HEAP *dh = heaps[i].pDrvPrivate;

		inner[i] = dh ? dh->inner : NULL;
	}
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl_of(hcl)->inner, n, inner);
}

static void APIENTRY cl_set_cs_rs12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HROOTSIGNATURE hrs)
{
	UMD12_ROOT_SIGNATURE *rs = hrs.pDrvPrivate;

	if (rs && rs->inner)
		ID3D12GraphicsCommandList_SetComputeRootSignature(cl_of(hcl)->inner, rs->inner);
}

static void APIENTRY cl_set_gfx_rs12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HROOTSIGNATURE hrs)
{
	UMD12_ROOT_SIGNATURE *rs = hrs.pDrvPrivate;

	if (rs && rs->inner)
		ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl_of(hcl)->inner, rs->inner);
}

static void APIENTRY cl_set_cs_table12(D3D12DDI_HCOMMANDLIST hcl, UINT idx,
				       D3D12DDI_GPU_DESCRIPTOR_HANDLE gpu)
{
	D3D12_GPU_DESCRIPTOR_HANDLE hgpu = { gpu.ptr };

	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(cl_of(hcl)->inner, idx, hgpu);
}

static void APIENTRY cl_set_gfx_table12(D3D12DDI_HCOMMANDLIST hcl, UINT idx,
					D3D12DDI_GPU_DESCRIPTOR_HANDLE gpu)
{
	D3D12_GPU_DESCRIPTOR_HANDLE hgpu = { gpu.ptr };

	ID3D12GraphicsCommandList_SetGraphicsRootDescriptorTable(cl_of(hcl)->inner, idx, hgpu);
}

static void APIENTRY cl_set_cs_c32_12(D3D12DDI_HCOMMANDLIST hcl, UINT idx, UINT data, UINT off)
{
	ID3D12GraphicsCommandList_SetComputeRoot32BitConstant(cl_of(hcl)->inner, idx, data, off);
}

static void APIENTRY cl_set_gfx_c32_12(D3D12DDI_HCOMMANDLIST hcl, UINT idx, UINT data, UINT off)
{
	ID3D12GraphicsCommandList_SetGraphicsRoot32BitConstant(cl_of(hcl)->inner, idx, data, off);
}

static void APIENTRY cl_set_cs_c32s_12(D3D12DDI_HCOMMANDLIST hcl, UINT idx, UINT count,
				       const void *data, UINT off)
{
	ID3D12GraphicsCommandList_SetComputeRoot32BitConstants(cl_of(hcl)->inner, idx, count,
							       data, off);
}

static void APIENTRY cl_set_gfx_c32s_12(D3D12DDI_HCOMMANDLIST hcl, UINT idx, UINT count,
					const void *data, UINT off)
{
	ID3D12GraphicsCommandList_SetGraphicsRoot32BitConstants(cl_of(hcl)->inner, idx, count,
								data, off);
}

static void APIENTRY cl_set_cs_cbv12(D3D12DDI_HCOMMANDLIST hcl, UINT idx,
				     D3D12DDI_GPU_VIRTUAL_ADDRESS va)
{
	ID3D12GraphicsCommandList_SetComputeRootConstantBufferView(cl_of(hcl)->inner, idx, va);
}

static void APIENTRY cl_set_gfx_cbv12(D3D12DDI_HCOMMANDLIST hcl, UINT idx,
				      D3D12DDI_GPU_VIRTUAL_ADDRESS va)
{
	ID3D12GraphicsCommandList_SetGraphicsRootConstantBufferView(cl_of(hcl)->inner, idx, va);
}

static void APIENTRY cl_set_cs_srv12(D3D12DDI_HCOMMANDLIST hcl, UINT idx,
				     D3D12DDI_GPU_VIRTUAL_ADDRESS va)
{
	ID3D12GraphicsCommandList_SetComputeRootShaderResourceView(cl_of(hcl)->inner, idx, va);
}

static void APIENTRY cl_set_gfx_srv12(D3D12DDI_HCOMMANDLIST hcl, UINT idx,
				      D3D12DDI_GPU_VIRTUAL_ADDRESS va)
{
	ID3D12GraphicsCommandList_SetGraphicsRootShaderResourceView(cl_of(hcl)->inner, idx, va);
}

static void APIENTRY cl_set_cs_uav12(D3D12DDI_HCOMMANDLIST hcl, UINT idx,
				     D3D12DDI_GPU_VIRTUAL_ADDRESS va)
{
	ID3D12GraphicsCommandList_SetComputeRootUnorderedAccessView(cl_of(hcl)->inner, idx, va);
}

static void APIENTRY cl_set_gfx_uav12(D3D12DDI_HCOMMANDLIST hcl, UINT idx,
				      D3D12DDI_GPU_VIRTUAL_ADDRESS va)
{
	ID3D12GraphicsCommandList_SetGraphicsRootUnorderedAccessView(cl_of(hcl)->inner, idx, va);
}

static void APIENTRY cl_ia_ib12(D3D12DDI_HCOMMANDLIST hcl, const D3D12DDI_INDEX_BUFFER_VIEW *desc)
{
	_Static_assert(sizeof(D3D12DDI_INDEX_BUFFER_VIEW) == sizeof(D3D12_INDEX_BUFFER_VIEW), "ibv");
	ID3D12GraphicsCommandList_IASetIndexBuffer(cl_of(hcl)->inner,
						   (const D3D12_INDEX_BUFFER_VIEW *)desc);
}

static void APIENTRY cl_ia_vbs12(D3D12DDI_HCOMMANDLIST hcl, UINT start, UINT count,
				 const D3D12DDI_VERTEX_BUFFER_VIEW *views)
{
	_Static_assert(sizeof(D3D12DDI_VERTEX_BUFFER_VIEW) == sizeof(D3D12_VERTEX_BUFFER_VIEW), "vbv");
	ID3D12GraphicsCommandList_IASetVertexBuffers(cl_of(hcl)->inner, start, count,
						     (const D3D12_VERTEX_BUFFER_VIEW *)views);
}

static void APIENTRY cl_so_targets12(D3D12DDI_HCOMMANDLIST hcl, UINT start, UINT count,
				     const D3D12DDI_STREAM_OUTPUT_BUFFER_VIEW *views)
{
	UNREFERENCED_PARAMETER(hcl);
	UNREFERENCED_PARAMETER(start);
	UNREFERENCED_PARAMETER(count);
	UNREFERENCED_PARAMETER(views);
	// DXMT's SOSetTargets hits IMPLEMENT_ME even when D3D12Core unbinds SO targets with 0/NULL.
}

static void APIENTRY cl_om_rtvs12(D3D12DDI_HCOMMANDLIST hcl, UINT count,
				  const D3D12DDI_CPU_DESCRIPTOR_HANDLE *rtvs,
				  BOOL single_handle, const D3D12DDI_CPU_DESCRIPTOR_HANDLE *dsv)
{
	D3D12_CPU_DESCRIPTOR_HANDLE hdsv;

	if (dsv)
		hdsv.ptr = dsv->ptr;
	ID3D12GraphicsCommandList_OMSetRenderTargets(
		cl_of(hcl)->inner, count, (const D3D12_CPU_DESCRIPTOR_HANDLE *)rtvs,
		single_handle, dsv ? &hdsv : NULL);
}

static void APIENTRY cl_set_marker12(D3D12DDI_HCOMMANDLIST hcl, UINT64 data)
{
	UNREFERENCED_PARAMETER(hcl);
	UNREFERENCED_PARAMETER(data);
}

static void APIENTRY cl_clear_root_args12(D3D12DDI_HCOMMANDLIST hcl)
{
	UNREFERENCED_PARAMETER(hcl);
}

void umd12_fill_cmdlist_3d(D3D12DDI_COMMAND_LIST_FUNCS_3D_0022 *f)
{
	f->pfnCloseCommandList = cl_close12;
	f->pfnResetCommandList = cl_reset12;
	f->pfnDrawInstanced = cl_draw12;
	f->pfnDrawIndexedInstanced = cl_draw_indexed12;
	f->pfnDispatch = cl_dispatch12;
	f->pfnClearUnorderedAccessViewUint = cl_clear_uav_uint12;
	f->pfnClearUnorderedAccessViewFloat = cl_clear_uav_float12;
	f->pfnClearRenderTargetView = cl_clear_rtv12;
	f->pfnClearDepthStencilView = cl_clear_dsv12;
	f->pfnDiscardResource = cl_discard12;
	f->pfnCopyTextureRegion = cl_copy_tex12;
	f->pfnResourceCopy = cl_res_copy12;
	f->pfnCopyBufferRegion = cl_copy_buf12;
	f->pfnAtomicCopyBufferRegion = cl_copy_buf12;
	f->pfnResourceResolveSubresource = cl_resolve12;
	f->pfnExecuteBundle = cl_exec_bundle12;
	f->pfnExecuteIndirect = cl_exec_indirect12;
	f->pfnResourceBarrier = cl_barrier12;
	f->pfnBlt = umd12_cl_blt;
	f->pfnPresent = umd12_cl_present;
	f->pfnBeginQuery = cl_begin_query12;
	f->pfnEndQuery = cl_end_query12;
	f->pfnResolveQueryData = cl_resolve_query12;
	f->pfnSetPredication = cl_set_predication12;
	f->pfnIaSetTopology = cl_ia_topology12;
	f->pfnRsSetViewports = cl_rs_viewports12;
	f->pfnRsSetScissorRects = cl_rs_scissors12;
	f->pfnOmSetBlendFactor = cl_om_blend12;
	f->pfnOmSetStencilRef = cl_om_stencil12;
	f->pfnSetPipelineState = cl_set_pso12;
	f->pfnSetDescriptorHeaps = cl_set_descheaps12;
	f->pfnSetComputeRootSignature = cl_set_cs_rs12;
	f->pfnSetGraphicsRootSignature = cl_set_gfx_rs12;
	f->pfnSetComputeRootDescriptorTable = cl_set_cs_table12;
	f->pfnSetGraphicsRootDescriptorTable = cl_set_gfx_table12;
	f->pfnSetComputeRoot32BitConstant = cl_set_cs_c32_12;
	f->pfnSetGraphicsRoot32BitConstant = cl_set_gfx_c32_12;
	f->pfnSetComputeRoot32BitConstants = cl_set_cs_c32s_12;
	f->pfnSetGraphicsRoot32BitConstants = cl_set_gfx_c32s_12;
	f->pfnSetComputeRootConstantBufferView = cl_set_cs_cbv12;
	f->pfnSetGraphicsRootConstantBufferView = cl_set_gfx_cbv12;
	f->pfnSetComputeRootShaderResourceView = cl_set_cs_srv12;
	f->pfnSetGraphicsRootShaderResourceView = cl_set_gfx_srv12;
	f->pfnSetComputeRootUnorderedAccessView = cl_set_cs_uav12;
	f->pfnSetGraphicsRootUnorderedAccessView = cl_set_gfx_uav12;
	f->pfnIASetIndexBuffer = cl_ia_ib12;
	f->pfnIASetVertexBuffers = cl_ia_vbs12;
	f->pfnSOSetTargets = cl_so_targets12;
	f->pfnOMSetRenderTargets = cl_om_rtvs12;
	f->pfnSetMarker = cl_set_marker12;
	f->pfnClearRootArguments = cl_clear_root_args12;
}

// --- Command Queue ---

void umd12_queue_drain(UMD12_COMMAND_QUEUE *q)
{
	UINT64 v;

	if (!q || !q->inner || !q->internal_fence || !q->internal_event)
		return;
	v = ++q->internal_value;
	if (FAILED(ID3D12CommandQueue_Signal(q->inner, q->internal_fence, v)))
		return;
	if (ID3D12Fence_GetCompletedValue(q->internal_fence) < v) {
		if (SUCCEEDED(ID3D12Fence_SetEventOnCompletion(q->internal_fence, v,
							       q->internal_event)))
			WaitForSingleObject(q->internal_event, 10000);
	}
}

static void APIENTRY q_execute12(D3D12DDI_HCOMMANDQUEUE hq, UINT count,
				 const D3D12DDI_HCOMMANDLIST *lists)
{
	UMD12_COMMAND_QUEUE *q = hq.pDrvPrivate;
	ID3D12CommandList *stack_l[16], **inner = stack_l;
	UINT i, n = 0;

	if (!q || !q->inner || !count || !lists)
		return;
	if (count > ARRAYSIZE(stack_l)) {
		inner = umd_alloc(count * sizeof(*inner));
		if (!inner)
			return;
	}
	for (i = 0; i < count; i++) {
		UMD12_COMMAND_LIST *cl = cl_of(lists[i]);

		if (cl && cl->inner)
			inner[n++] = (ID3D12CommandList *)cl->inner;
	}
	if (n)
		ID3D12CommandQueue_ExecuteCommandLists(q->inner, n, inner);
	if (inner != stack_l)
		umd_free(inner);
	// D3D12Core may satisfy Queue::Signal on monitored fences before async Metal work completes.
	umd12_queue_drain(q);
}

static void APIENTRY q_signal_fence12(D3D12DDI_HCOMMANDQUEUE hq, D3D12DDIARG_FENCE_OPERATION *op)
{
	UMD12_COMMAND_QUEUE *q = hq.pDrvPrivate;

	umd12_queue_drain(q);
	if (op) {
		UMD12_FENCE *f = op->Fence.pDrvPrivate;

		if (f)
			f->last_value = op->Value;
		op->PhysicalAdapterMask = 1;
	}
}

static void APIENTRY q_wait_fence12(D3D12DDI_HCOMMANDQUEUE hq, D3D12DDIARG_FENCE_OPERATION *op)
{
	UNREFERENCED_PARAMETER(hq);
	if (op)
		op->PhysicalAdapterMask = 1;
}

void umd12_fill_cmdqueue_core(D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001 *f)
{
	f->pfnExecuteCommandLists = q_execute12;
	f->pfnSignalFence = q_signal_fence12;
	f->pfnWaitForFence = q_wait_fence12;
}
