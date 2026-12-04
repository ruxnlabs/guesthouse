// SPDX-License-Identifier: MIT
//
// d3d12more's texture test (see d3d12more.c for the program): textures as
// a game makes them, filled with CopyTextureRegion from an upload buffer
// (subresource by subresource), then read by a compute shader through a
// view (sm6/textures.hlsl) at texel (0, 0):
//   BC1, BC3, BC7   one 4x4 block of solid red each: (1, 0, 0, 1)
//   mip view        a 2-level RGBA8 texture, level 0 green, level 1 red;
//                   a view of level 1 alone reads red
//   slice view      a 4-slice RGBA8 array, slice s coloured s; a view of
//                   slice 2 alone reads colour 2
//   cube            a cube, face f coloured f; sampled towards +Y, face 2

#include "d3d12more.h"
#include "sm6/sm6_textures.h"

#define CODE(a) { a, sizeof(a) }

static const BYTE bc1_red[8] = { 0x00, 0xf8, 0x00, 0xf8, 0, 0, 0, 0 };
static const BYTE bc3_red[16] = { 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0x00, 0xf8, 0x00, 0xf8, 0, 0, 0, 0 };
// Mode 5 (no p-bits): colour endpoints 127, 0, 0 (7 bits, 255 and 0
// expanded) and alpha 255, every index 0. Mode 6's p-bit is shared by all
// channels, so it cannot make red with green and blue 0 (r133 read
// ff0101ff from such a block: the encoding, not the decoder).
static const BYTE bc7_red[16] = { 0x20, 0xff, 0x3f, 0x00, 0x00, 0x00, 0xfc, 0xff,
				  0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00 };

// Colours by index, RGBA8: what slice or face i holds.
static UINT colour_of(UINT i)
{
	static const UINT colours[6] = { 0xff000000, 0xff0000ff, 0xff00ff00, 0xffff0000, 0xff00ffff, 0xffffff00 };

	return colours[i % 6];
}

struct ctx_tex {
	struct ctx *c;
	ID3D12RootSignature *rs;
	ID3D12DescriptorHeap *heap;
	ID3D12Resource *out, *rb;
};

static int root_signature(struct ctx_tex *t)
{
	D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, 0 };
	D3D12_ROOT_PARAMETER params[2];
	D3D12_STATIC_SAMPLER_DESC sampler;
	D3D12_VERSIONED_ROOT_SIGNATURE_DESC desc;
	ID3DBlob *blob = NULL, *err = NULL;

	memset(params, 0, sizeof(params));
	params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
	params[0].DescriptorTable.NumDescriptorRanges = 1;
	params[0].DescriptorTable.pDescriptorRanges = &range;
	params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
	memset(&sampler, 0, sizeof(sampler));
	sampler.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
	sampler.AddressU = sampler.AddressV = sampler.AddressW = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
	sampler.MaxLOD = D3D12_FLOAT32_MAX;
	sampler.ShaderVisibility = D3D12_SHADER_VISIBILITY_ALL;
	memset(&desc, 0, sizeof(desc));
	desc.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
	desc.Desc_1_0.NumParameters = 2;
	desc.Desc_1_0.pParameters = params;
	desc.Desc_1_0.NumStaticSamplers = 1;
	desc.Desc_1_0.pStaticSamplers = &sampler;
	CHECK("SerializeRootSignature", more_serialize_rs(&desc, &blob, &err));
	CHECK("CreateRootSignature",
	      ID3D12Device_CreateRootSignature(t->c->dev, 0, ID3D10Blob_GetBufferPointer(blob),
					       ID3D10Blob_GetBufferSize(blob), &IID_ID3D12RootSignature,
					       (void **)&t->rs));
	return 0;
}

// A texture filled subresource by subresource from `data`: each
// subresource one block (compressed) or 4x4 texels of one colour.
static int make_texture(struct ctx_tex *t, DXGI_FORMAT format, UINT slices, UINT levels, const void *block,
			UINT block_bytes, ID3D12Resource **out)
{
	D3D12_RESOURCE_DESC rd;
	D3D12_PLACED_SUBRESOURCE_FOOTPRINT prints[8];
	UINT rows[8], subs = slices * levels, s, y;
	UINT64 row_bytes[8], total;
	ID3D12Resource *up;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	BYTE *p;

	memset(&rd, 0, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
	rd.Width = 4 << (levels - 1);
	rd.Height = 4 << (levels - 1);
	rd.DepthOrArraySize = (UINT16)slices;
	rd.MipLevels = (UINT16)levels;
	rd.Format = format;
	rd.SampleDesc.Count = 1;
	CHECK("texture", ID3D12Device_CreateCommittedResource(t->c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
							      D3D12_RESOURCE_STATE_COPY_DEST, NULL, &IID_ID3D12Resource,
							      (void **)out));
	ID3D12Device_GetCopyableFootprints(t->c->dev, &rd, 0, subs, 0, prints, rows, row_bytes, &total);
	if (util_buffer(t->c, &util_upload_heap, total, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ,
			&up) ||
	    util_list(t->c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(up, 0, NULL, (void **)&p));
	for (s = 0; s < subs; s++) {
		for (y = 0; y < rows[s]; y++) {
			BYTE *row = p + prints[s].Offset + (UINT64)y * prints[s].Footprint.RowPitch;
			UINT64 x;

			if (block) {
				for (x = 0; x + block_bytes <= row_bytes[s]; x += block_bytes)
					memcpy(row + x, block, block_bytes);
			} else {
				// RGBA8: slice or face s / levels, level s % levels.
				UINT colour = levels > 1 ? (s % levels ? colour_of(1) : colour_of(2)) : colour_of(s);

				for (x = 0; x + 4 <= row_bytes[s]; x += 4)
					memcpy(row + x, &colour, 4);
			}
		}
	}
	ID3D12Resource_Unmap(up, 0, NULL);
	for (s = 0; s < subs; s++) {
		D3D12_TEXTURE_COPY_LOCATION dst = { *out, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, { 0 } };
		D3D12_TEXTURE_COPY_LOCATION src = { up, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, { 0 } };

		dst.SubresourceIndex = s;
		src.PlacedFootprint = prints[s];
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
	}
	util_transition(cl, *out, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
	return util_run(t->c, cl);
}

// Reads texel (0, 0) through `view` with the shader `cs`, as RGBA8.
static int read_through(struct ctx_tex *t, ID3D12Resource *tex, const D3D12_SHADER_RESOURCE_VIEW_DESC *view,
			D3D12_SHADER_BYTECODE cs, UINT *rgba)
{
	D3D12_COMPUTE_PIPELINE_STATE_DESC pd;
	ID3D12PipelineState *pso;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	float texel[4];
	void *p;
	UINT i;

	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = t->rs;
	pd.CS = cs;
	CHECK("texture read PSO", ID3D12Device_CreateComputePipelineState(t->c->dev, &pd, &IID_ID3D12PipelineState,
									  (void **)&pso));
	ID3D12Device_CreateShaderResourceView(t->c->dev, tex, view,
					      ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(t->heap));
	if (util_list(t->c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	ID3D12GraphicsCommandList_SetDescriptorHeaps(cl, 1, &t->heap);
	ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
	ID3D12GraphicsCommandList_SetComputeRootSignature(cl, t->rs);
	ID3D12GraphicsCommandList_SetComputeRootDescriptorTable(
		cl, 0, ID3D12DescriptorHeap_GetGPUDescriptorHandleForHeapStart(t->heap));
	ID3D12GraphicsCommandList_SetComputeRootUnorderedAccessView(cl, 1, ID3D12Resource_GetGPUVirtualAddress(t->out));
	ID3D12GraphicsCommandList_Dispatch(cl, 1, 1, 1);
	util_transition(cl, t->out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyBufferRegion(cl, t->rb, 0, t->out, 0, sizeof(texel));
	util_transition(cl, t->out, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
	if (util_run(t->c, cl))
		return 1;
	CHECK("map", ID3D12Resource_Map(t->rb, 0, NULL, &p));
	memcpy(texel, p, sizeof(texel));
	ID3D12Resource_Unmap(t->rb, 0, NULL);
	*rgba = 0;
	for (i = 0; i < 4; i++)
		*rgba |= (UINT)(texel[i] * 255.0f + 0.5f) << (8 * i);
	ID3D12PipelineState_Release(pso);
	return 0;
}

static int check(const char *what, UINT got, UINT want)
{
	printf("textures, %s: %08x (want %08x)\n", what, got, want);
	return got != want;
}

int test_textures(struct ctx *c)
{
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1,
					  D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, 0 };
	static const struct {
		const char *name;
		DXGI_FORMAT format;
		const BYTE *block;
		UINT bytes;
	} blocks[] = {
		{ "BC1", DXGI_FORMAT_BC1_UNORM, bc1_red, sizeof(bc1_red) },
		{ "BC3", DXGI_FORMAT_BC3_UNORM, bc3_red, sizeof(bc3_red) },
		{ "BC7", DXGI_FORMAT_BC7_UNORM, bc7_red, sizeof(bc7_red) },
	};
	const D3D12_SHADER_BYTECODE plain = CODE(sm6_tex_plain), slices = CODE(sm6_tex_slices), cube = CODE(sm6_tex_cube);
	struct ctx_tex t = { c, NULL, NULL, NULL, NULL };
	D3D12_SHADER_RESOURCE_VIEW_DESC v;
	ID3D12Resource *tex;
	UINT i, got, failed = 0;

	if (root_signature(&t))
		return 1;
	CHECK("SRV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&t.heap));
	if (util_buffer(c, &util_default_heap, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
			D3D12_RESOURCE_STATE_UNORDERED_ACCESS, &t.out) ||
	    util_buffer(c, &util_readback_heap, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &t.rb))
		return 1;

	for (i = 0; i < ARRAYSIZE(blocks); i++) {
		if (make_texture(&t, blocks[i].format, 1, 1, blocks[i].block, blocks[i].bytes, &tex) ||
		    read_through(&t, tex, NULL, plain, &got))
			failed++;
		else
			failed += check(blocks[i].name, got, 0xff0000ffu);
	}

	memset(&v, 0, sizeof(v));
	v.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	v.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
	v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
	v.Texture2D.MostDetailedMip = 1;
	v.Texture2D.MipLevels = 1;
	if (make_texture(&t, DXGI_FORMAT_R8G8B8A8_UNORM, 1, 2, NULL, 0, &tex) || read_through(&t, tex, &v, plain, &got))
		failed++;
	else
		failed += check("view of level 1", got, colour_of(1));

	memset(&v, 0, sizeof(v));
	v.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	v.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
	v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY;
	v.Texture2DArray.MipLevels = 1;
	v.Texture2DArray.FirstArraySlice = 2;
	v.Texture2DArray.ArraySize = 1;
	if (make_texture(&t, DXGI_FORMAT_R8G8B8A8_UNORM, 4, 1, NULL, 0, &tex) || read_through(&t, tex, &v, slices, &got))
		failed++;
	else
		failed += check("view of slice 2", got, colour_of(2));

	memset(&v, 0, sizeof(v));
	v.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
	v.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
	v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURECUBE;
	v.TextureCube.MipLevels = 1;
	if (make_texture(&t, DXGI_FORMAT_R8G8B8A8_UNORM, 6, 1, NULL, 0, &tex) || read_through(&t, tex, &v, cube, &got))
		failed++;
	else
		failed += check("cube towards +Y (face 2)", got, colour_of(2));
	return failed != 0;
}
