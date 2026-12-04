// SPDX-License-Identifier: MIT
//
// Swap chain buffers of a format the display cannot show, presented through
// a conversion on the GPU.
//
// The display's surfaces are four bytes a pixel read as BGRA8. A swap
// chain buffer of another format lay over no surface at all (fits_surface12
// in umd12_resource.c takes only BGRA8 and one-byte formats for a primary):
// the Wukong benchmark's R10G10B10A2 buffers had surface token 0 (r144,
// "CreateCommitted primary/shared/token 0x0001000000000000"), so what its
// presents showed was no surface's. Nor would laying it over one do: the
// device takes an RGB10A2, BGR10A2 or RGBA8 texture over a BGRA surface and
// writes that format's own bytes there, which the display reads as BGRA8
// (harness scenes surf-rgb10a2, surf-bgr10a2, surf-rgba8, 2026-12-01: a
// clear to 1 0.5 0.25 1 shows as r g b a 8 3 255 208, 248 1 0 255 and
// 64 128 255 255).
//
// So such a buffer stays an ordinary texture of its own format, and beside
// it the driver makes a BGRA8 texture over a new surface (its token is the
// buffer's kernel allocation's, as a BGRA8 buffer's own is). At each present
// one draw on the GPU loads every pixel of the buffer into that texture
// (present/present.hlsl), on the driver's own command list run on the
// present's queue (umd12_probe.c), before the kernel shows the surface. No
// CPU copy. Values are clamped to 0..1 by the BGRA8 target: an HDR colour
// space is not converted.

#include "umd12.h"
#include "umd12_present_shaders.h"

static UMD12_DEVICE *made_for;
// The last conversion's, for RuxnPresentCompanionTexels (the present tests).
static UMD12_DEVICE *last_dev;
static UMD12_COMMAND_QUEUE *last_queue;
static ID3D12Resource *last_display, *texel_readback;
static ID3D12RootSignature *root;
static ID3D12PipelineState *pipeline;
static ID3D12DescriptorHeap *srv_heap, *rtv_heap;

// The typed format a buffer is read as, or UNKNOWN when it is not converted.
static DXGI_FORMAT read_format(DXGI_FORMAT f)
{
	switch (f) {
	case DXGI_FORMAT_R10G10B10A2_UNORM:
	case DXGI_FORMAT_R10G10B10A2_TYPELESS:
		return DXGI_FORMAT_R10G10B10A2_UNORM;
	case DXGI_FORMAT_R8G8B8A8_UNORM:
	case DXGI_FORMAT_R8G8B8A8_TYPELESS:
		return DXGI_FORMAT_R8G8B8A8_UNORM;
	case DXGI_FORMAT_R8G8B8A8_UNORM_SRGB:
		return DXGI_FORMAT_R8G8B8A8_UNORM_SRGB;
	case DXGI_FORMAT_R16G16B16A16_FLOAT:
	case DXGI_FORMAT_R16G16B16A16_TYPELESS:
		return DXGI_FORMAT_R16G16B16A16_FLOAT;
	default:
		return DXGI_FORMAT_UNKNOWN;
	}
}

BOOL umd12_present_convertible(const D3D12_RESOURCE_DESC *rd)
{
	return rd->Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && rd->MipLevels <= 1 &&
	       rd->DepthOrArraySize <= 1 && rd->SampleDesc.Count <= 1 && read_format(rd->Format) != DXGI_FORMAT_UNKNOWN;
}

// The BGRA8 texture over a new surface for a buffer the display cannot show;
// r->surface_token its surface's. Under umd12_lock, as the other surface
// requests are.
HRESULT umd12_present_make_display(UMD12_DEVICE *dev, UMD12_RESOURCE *r)
{
	D3D12_HEAP_PROPERTIES hp = { D3D12_HEAP_TYPE_DEFAULT, 0, 0, 1, 1 };
	D3D12_RESOURCE_DESC rd = r->desc;
	HRESULT hr;

	rd.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
	rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
	rd.Alignment = 0;
	if (!umd12_inner_surface_next((UINT)rd.Width, rd.Height))
		return E_FAIL;
	hr = ID3D12Device_CreateCommittedResource(dev->inner, &hp, D3D12_HEAP_FLAG_NONE, &rd,
						  D3D12_RESOURCE_STATE_RENDER_TARGET, NULL, &IID_ID3D12Resource,
						  (void **)&r->display);
	if (SUCCEEDED(hr))
		r->surface_token = umd12_inner_surface_token();
	umd_logf("umd12 present conversion: a %u x %u buffer of format %u shown through a BGRA8 texture %X over a "
		 "surface (token %X) hr=%x", r->desc.Width, (ULONG64)r->desc.Height, (ULONG64)r->desc.Format,
		 (ULONG64)(ULONG_PTR)r->display, r->surface_token, (ULONG64)(ULONG)hr);
	return hr;
}

// The root signature (one table of one texture for the pixel stage), the
// pipeline and the two one-descriptor heaps, made once for the device.
static BOOL make_pipeline(UMD12_DEVICE *dev)
{
	D3D12_DESCRIPTOR_RANGE1 range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0,
					  D3D12_DESCRIPTOR_RANGE_FLAG_NONE, 0 };
	D3D12_ROOT_PARAMETER1 param;
	D3D12_VERSIONED_ROOT_SIGNATURE_DESC vd;
	D3D12_GRAPHICS_PIPELINE_STATE_DESC gd;
	// A descriptor per own-list slot: under RUXNUMD_ASYNC_SUBMIT=1 a
	// conversion may still be running when the next one is recorded.
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
					  umd12_async_on ? UMD12_OWN_SLOTS : 1,
					  D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	D3D12_DESCRIPTOR_HEAP_DESC rh = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE, 0 };
	ID3DBlob *blob = NULL;
	HRESULT hr;

	if (made_for == dev && pipeline)
		return TRUE;
	made_for = dev;
	umd_zero(&param, sizeof(param));
	param.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
	param.DescriptorTable.NumDescriptorRanges = 1;
	param.DescriptorTable.pDescriptorRanges = &range;
	param.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
	umd_zero(&vd, sizeof(vd));
	vd.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
	vd.Desc_1_1.NumParameters = 1;
	vd.Desc_1_1.pParameters = &param;
	hr = umd12_inner_serialize_rootsig(&vd, &blob);
	if (SUCCEEDED(hr) && blob) {
		hr = ID3D12Device_CreateRootSignature(dev->inner, 1, ID3D10Blob_GetBufferPointer(blob),
						      ID3D10Blob_GetBufferSize(blob), &IID_ID3D12RootSignature,
						      (void **)&root);
		ID3D10Blob_Release(blob);
	}
	if (SUCCEEDED(hr)) {
		umd_zero(&gd, sizeof(gd));
		gd.pRootSignature = root;
		gd.VS.pShaderBytecode = present_vs;
		gd.VS.BytecodeLength = sizeof(present_vs);
		gd.PS.pShaderBytecode = present_ps;
		gd.PS.BytecodeLength = sizeof(present_ps);
		gd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
		gd.SampleMask = 0xffffffffu;
		gd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
		gd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
		gd.RasterizerState.DepthClipEnable = TRUE;
		gd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
		gd.NumRenderTargets = 1;
		gd.RTVFormats[0] = DXGI_FORMAT_B8G8R8A8_UNORM;
		gd.SampleDesc.Count = 1;
		hr = ID3D12Device_CreateGraphicsPipelineState(dev->inner, &gd, &IID_ID3D12PipelineState,
							      (void **)&pipeline);
	}
	if (SUCCEEDED(hr))
		hr = ID3D12Device_CreateDescriptorHeap(dev->inner, &hd, &IID_ID3D12DescriptorHeap, (void **)&srv_heap);
	if (SUCCEEDED(hr))
		hr = ID3D12Device_CreateDescriptorHeap(dev->inner, &rh, &IID_ID3D12DescriptorHeap, (void **)&rtv_heap);
	if (FAILED(hr)) {
		umd_logf("umd12 FAIL present conversion: its pipeline hr=%x", (ULONG64)(ULONG)hr);
		pipeline = NULL;
		return FALSE;
	}
	return TRUE;
}

// At the present: the buffer drawn into its BGRA8 texture, and waited for;
// under RUXNUMD_ASYNC_SUBMIT=1 not waited for, the present behind it in the
// queue's kernel context (umd12_async.c).
BOOL umd12_present_convert(UMD12_DEVICE *dev, UMD12_COMMAND_QUEUE *q, UMD12_RESOURCE *src)
{
	static volatile LONG said;
	D3D12_SHADER_RESOURCE_VIEW_DESC sv;
	D3D12_CPU_DESCRIPTOR_HANDLE srv, rtv;
	D3D12_GPU_DESCRIPTOR_HANDLE table;
	D3D12_VIEWPORT vp;
	D3D12_RECT sc;
	ID3D12GraphicsCommandList *l;
	UINT slot, step;
	BOOL ok;

	if (!src || !src->inner || !src->display || !make_pipeline(dev))
		return FALSE;
	l = umd12_own_list_begin(dev);
	if (!l)
		return FALSE;
	slot = umd12_async_on ? umd12_own_list_slot() : 0;
	step = ID3D12Device_GetDescriptorHandleIncrementSize(dev->inner, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
	ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(srv_heap, &srv);
	ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(srv_heap, &table);
	ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(rtv_heap, &rtv);
	srv.ptr += (SIZE_T)slot * step;
	table.ptr += (UINT64)slot * step;
	umd_zero(&sv, sizeof(sv));
	sv.Format = read_format(src->desc.Format);
	sv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
	sv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
	sv.Texture2D.MipLevels = 1;
	ID3D12Device_CreateShaderResourceView(dev->inner, src->inner, &sv, srv);
	ID3D12Device_CreateRenderTargetView(dev->inner, src->display, NULL, rtv);
	vp.TopLeftX = vp.TopLeftY = 0;
	vp.Width = (FLOAT)(UINT)src->desc.Width;
	vp.Height = (FLOAT)src->desc.Height;
	vp.MinDepth = 0;
	vp.MaxDepth = 1;
	sc.left = sc.top = 0;
	sc.right = (LONG)src->desc.Width;
	sc.bottom = (LONG)src->desc.Height;
	ID3D12GraphicsCommandList_SetDescriptorHeaps(l, 1, &srv_heap);
	ID3D12GraphicsCommandList_SetGraphicsRootSignature(l, root);
	ID3D12GraphicsCommandList_SetGraphicsRootDescriptorTable(l, 0, table);
	ID3D12GraphicsCommandList_SetPipelineState(l, pipeline);
	ID3D12GraphicsCommandList_RSSetViewports(l, 1, &vp);
	ID3D12GraphicsCommandList_RSSetScissorRects(l, 1, &sc);
	ID3D12GraphicsCommandList_OMSetRenderTargets(l, 1, &rtv, FALSE, NULL);
	ID3D12GraphicsCommandList_IASetPrimitiveTopology(l, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
	ID3D12GraphicsCommandList_DrawInstanced(l, 3, 1, 0, 0);
	ok = umd12_own_list_run_marked(q);
	last_dev = dev;
	last_queue = q;
	last_display = src->display;
	if (!InterlockedExchange(&said, 1))
		umd_logf("umd12 present conversion: first present of format %u through its BGRA8 texture: %s",
			 (ULONG64)src->desc.Format, UMD_S(ok ? "drawn" : "FAILED to run"));
	return ok;
}

// A companion going: no longer the last one drawn.
void umd12_present_forget(ID3D12Resource *display)
{
	if (display && display == last_display)
		last_display = NULL;
}

// For d3d12more's present tests: two texels of the BGRA8 companion the last
// present drew (what the display was handed), as BGRA8 words in out[0] and
// out[1]. 0 when no present here went through a companion. A GPU copy and a
// CPU read of 8 bytes, for a test only.
__declspec(dllexport) unsigned __cdecl RuxnPresentCompanionTexels(unsigned x0, unsigned y0, unsigned x1, unsigned y1,
								  unsigned *out)
{
	D3D12_HEAP_PROPERTIES hp = { D3D12_HEAP_TYPE_READBACK, 0, 0, 1, 1 };
	const unsigned at[2][2] = { { x0, y0 }, { x1, y1 } };
	ID3D12GraphicsCommandList *l;
	D3D12_RESOURCE_DESC rd;
	BYTE *p;
	UINT i;

	if (!out || !last_display || !last_dev || !last_queue)
		return 0;
	if (!texel_readback) {
		umd_zero(&rd, sizeof(rd));
		rd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
		rd.Width = 2 * 512;
		rd.Height = 1;
		rd.DepthOrArraySize = 1;
		rd.MipLevels = 1;
		rd.SampleDesc.Count = 1;
		rd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
		if (FAILED(ID3D12Device_CreateCommittedResource(last_dev->inner, &hp, D3D12_HEAP_FLAG_NONE, &rd,
								D3D12_RESOURCE_STATE_COPY_DEST, NULL, &IID_ID3D12Resource,
								(void **)&texel_readback)))
			return 0;
	}
	l = umd12_own_list_begin(last_dev);
	if (!l)
		return 0;
	for (i = 0; i < 2; i++) {
		D3D12_TEXTURE_COPY_LOCATION dst, from;
		D3D12_BOX box = { at[i][0], at[i][1], 0, at[i][0] + 1, at[i][1] + 1, 1 };

		umd_zero(&dst, sizeof(dst));
		umd_zero(&from, sizeof(from));
		dst.pResource = texel_readback;
		dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
		dst.PlacedFootprint.Offset = (UINT64)i * 512;
		dst.PlacedFootprint.Footprint.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
		dst.PlacedFootprint.Footprint.Width = 1;
		dst.PlacedFootprint.Footprint.Height = 1;
		dst.PlacedFootprint.Footprint.Depth = 1;
		dst.PlacedFootprint.Footprint.RowPitch = 256;
		from.pResource = last_display;
		from.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
		ID3D12GraphicsCommandList_CopyTextureRegion(l, &dst, 0, 0, 0, &from, &box);
	}
	if (!umd12_own_list_run(last_queue) || FAILED(ID3D12Resource_Map(texel_readback, 0, NULL, (void **)&p)))
		return 0;
	umd_copy(&out[0], p, 4);
	umd_copy(&out[1], p + 512, 4);
	ID3D12Resource_Unmap(texel_readback, 0, NULL);
	return 1;
}
