// SPDX-License-Identifier: MIT
//
// The traced frame's resources read back after it (RUXNUMD_TRACE_FRAME):
// for each resource drawn into, copied into or presented, five texels (the
// centre and the centres of the four quarters) and a 16 x 16 grid of texels
// of which the non-zero ones are counted; for each texture a drawn
// pipeline's pixel stage names, five texels. All of the first level and
// slice, copied on the GPU texel by texel into a readback buffer by a
// command list of the driver's own (umd12_probe.c) run on the present's
// queue at the present, after the frame's lists have run (every submit is
// drained); then read on the CPU (a diagnostic: CPU reads are allowed here).
// So the log says where colour exists and where it is lost.
//
// Not read: multisampled, depth, block-compressed and non-2D resources
// (each said with why). The copies take resources in whatever state they
// are in; DXMT does not hold to states.

#include "umd12_trace_internal.h"

#define SLOT		512	// a footprint's placement alignment
#define GRID		16
#define TEXELS		5
#define MOST_TARGETS	32
#define MOST_TEXTURES	96

struct item {
	UMD12_TR_TARGET t;
	UINT first_slot, texel_bytes;
	BOOL grid;
	UINT pipeline;		// a texture's: its index in drawn[], + 1
};

static struct item items[MOST_TARGETS + MOST_TEXTURES];
static UINT item_count;
static UMD12_TR_DRAWN pipelines[128];
static UINT pipeline_count;
static ID3D12Resource *readback;
static UINT64 readback_bytes;
static LONG pending_frame;

// Whether a resource's first texels can be copied out one by one; *why
// when not.
static BOOL readable(const UMD12_TR_TARGET *t, UINT *bytes, const char **why)
{
	UINT block = 1;

	*bytes = umd12_element_bytes((DXGI_FORMAT)t->format, &block);
	*why = NULL;
	if (t->dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D)
		*why = "not a 2D texture";
	else if (t->samples > 1)
		*why = "multisampled";
	else if (t->depth)
		*why = "a depth or stencil resource";
	else if (block > 1)
		*why = "block-compressed";
	else if (!*bytes || *bytes > 16)
		*why = "a format of no known texel size";
	else if (!t->width || !t->height)
		*why = "no size known";
	return *why == NULL;
}

static BOOL make_readback(UMD12_DEVICE *dev, UINT64 bytes)
{
	D3D12_HEAP_PROPERTIES hp = { D3D12_HEAP_TYPE_READBACK, 0, 0, 1, 1 };
	D3D12_RESOURCE_DESC rd;

	if (readback && readback_bytes >= bytes)
		return TRUE;
	if (readback) {
		ID3D12Resource_Release(readback);
		readback = NULL;
	}
	umd_zero(&rd, sizeof(rd));
	rd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
	rd.Width = bytes;
	rd.Height = 1;
	rd.DepthOrArraySize = 1;
	rd.MipLevels = 1;
	rd.SampleDesc.Count = 1;
	rd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
	if (FAILED(ID3D12Device_CreateCommittedResource(dev->inner, &hp, D3D12_HEAP_FLAG_NONE, &rd,
							D3D12_RESOURCE_STATE_COPY_DEST, NULL, &IID_ID3D12Resource,
							(void **)&readback)))
		return FALSE;
	readback_bytes = bytes;
	return TRUE;
}

static void copy_texel(ID3D12GraphicsCommandList *l, const UMD12_TR_TARGET *t, UINT x, UINT y, UINT slot)
{
	D3D12_TEXTURE_COPY_LOCATION dst, from;
	D3D12_BOX box;

	umd_zero(&dst, sizeof(dst));
	umd_zero(&from, sizeof(from));
	dst.pResource = readback;
	dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
	dst.PlacedFootprint.Offset = (UINT64)slot * SLOT;
	dst.PlacedFootprint.Footprint.Format = (DXGI_FORMAT)t->format;
	dst.PlacedFootprint.Footprint.Width = 1;
	dst.PlacedFootprint.Footprint.Height = 1;
	dst.PlacedFootprint.Footprint.Depth = 1;
	dst.PlacedFootprint.Footprint.RowPitch = 256;
	from.pResource = t->inner;
	from.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
	box.left = x;
	box.top = y;
	box.front = 0;
	box.right = x + 1;
	box.bottom = y + 1;
	box.back = 1;
	ID3D12GraphicsCommandList_CopyTextureRegion(l, &dst, 0, 0, 0, &from, &box);
}

static void add(LONG frame, const UMD12_TR_TARGET *t, BOOL grid, UINT pipeline, UINT *slots)
{
	const char *why;
	UINT bytes, i;

	for (i = 0; i < item_count; i++)
		if (items[i].t.inner == t->inner && items[i].pipeline == pipeline)
			return;
	if (!readable(t, &bytes, &why)) {
		umd_logf("umd12 trace frame %u: res %X inner %X (%u x %u fmt %u) not read back: %s", (ULONG64)frame,
			 (ULONG64)(ULONG_PTR)t->r, (ULONG64)(ULONG_PTR)t->inner, (ULONG64)t->width, (ULONG64)t->height,
			 (ULONG64)t->format, UMD_S(why));
		return;
	}
	items[item_count].t = *t;
	items[item_count].first_slot = *slots;
	items[item_count].texel_bytes = bytes;
	items[item_count].grid = grid;
	items[item_count].pipeline = pipeline;
	item_count++;
	*slots += TEXELS + (grid ? GRID * GRID : 0);
}

void umd12_tr_read_record(UMD12_DEVICE *dev, UMD12_COMMAND_QUEUE *q, LONG frame, const UMD12_TR_TARGET *targets,
			  UINT count, const UMD12_TR_DRAWN *drawn, UINT drawn_count)
{
	ID3D12GraphicsCommandList *l;
	static const UINT at[TEXELS][2] = { { 2, 2 }, { 1, 1 }, { 3, 1 }, { 1, 3 }, { 3, 3 } };
	UINT i, k, slots = 0, targets_read = 0, textures_read = 0;

	item_count = 0;
	pending_frame = 0;
	if (!dev)
		return;
	for (i = 0; i < count && targets_read < MOST_TARGETS; i++, targets_read++)
		add(frame, &targets[i], TRUE, 0, &slots);
	pipeline_count = drawn_count < ARRAYSIZE(pipelines) ? drawn_count : ARRAYSIZE(pipelines);
	for (i = 0; i < pipeline_count; i++) {
		pipelines[i] = drawn[i];
		for (k = 0; k < drawn[i].textures && textures_read < MOST_TEXTURES; k++, textures_read++)
			add(frame, &drawn[i].texture[k], FALSE, i + 1, &slots);
	}
	if (count > MOST_TARGETS)
		umd_logf("umd12 trace frame %u: %u resources drawn or copied into, the first %u read back",
			 (ULONG64)frame, (ULONG64)count, (ULONG64)MOST_TARGETS);
	l = slots && make_readback(dev, (UINT64)slots * SLOT) ? umd12_own_list_begin(dev) : NULL;
	if (!l) {
		umd_logf("umd12 trace frame %u: nothing read back (%u texels wanted)", (ULONG64)frame, (ULONG64)slots);
		return;
	}
	for (i = 0; i < item_count; i++) {
		const struct item *it = &items[i];
		UINT w = it->t.width, h = it->t.height, s = it->first_slot, gx, gy;

		for (k = 0; k < TEXELS; k++)
			copy_texel(l, &it->t, w * at[k][0] / 4, h * at[k][1] / 4, s++);
		if (!it->grid)
			continue;
		for (gy = 0; gy < GRID; gy++)
			for (gx = 0; gx < GRID; gx++)
				copy_texel(l, &it->t, (2 * gx + 1) * w / (2 * GRID), (2 * gy + 1) * h / (2 * GRID),
					   s++);
	}
	umd_logf("umd12 trace frame %u: %u resources and textures read back after the frame (%u texel copies on the "
		 "driver's own list)", (ULONG64)frame, (ULONG64)item_count, (ULONG64)slots);
	if (!umd12_own_list_run(q)) {
		umd_logf("umd12 trace frame %u: the readback could not be run on the present's queue", (ULONG64)frame);
		return;
	}
	pending_frame = frame;
	umd12_tr_read_finish();
}

static BOOL texel_set(const BYTE *p, UINT bytes)
{
	UINT k;

	for (k = 0; k < bytes; k++)
		if (p[k])
			return TRUE;
	return FALSE;
}

static void say_item(const struct item *it, const BYTE *base)
{
	static const char hex[] = "0123456789abcdef";
	char texels[TEXELS * 34 + 8], what[200];
	UINT n = 0, i, k, set = 0;

	for (i = 0; i < TEXELS; i++) {
		const BYTE *p = base + (SIZE_T)(it->first_slot + i) * SLOT;

		for (k = 0; k < it->texel_bytes; k++) {
			texels[n++] = hex[p[k] >> 4];
			texels[n++] = hex[p[k] & 15];
		}
		texels[n++] = ' ';
	}
	texels[n] = 0;
	if (it->pipeline) {
		const UMD12_TR_DRAWN *d = &pipelines[it->pipeline - 1];

		umd_sformat(what, sizeof(what), "texture of pipeline %X (vs %X ps %X)", (ULONG64)(ULONG_PTR)d->pso, d->vs,
			    d->ps);
	} else {
		umd_sformat(what, sizeof(what), "%s%s%s, %u draws", UMD_S(it->t.why & TR_DRAWN ? "drawn into " : ""),
			    UMD_S(it->t.why & TR_COPIED ? "copied into " : ""),
			    UMD_S(it->t.why & TR_PRESENTED ? "presented" : ""), (ULONG64)it->t.draws);
	}
	if (it->grid)
		for (i = 0; i < GRID * GRID; i++)
			set += texel_set(base + (SIZE_T)(it->first_slot + TEXELS + i) * SLOT, it->texel_bytes);
	umd_logf("umd12 trace frame %u after: res %X inner %X %u x %u fmt %u (%s): centre and quarters %s%s%u%s",
		 (ULONG64)pending_frame, (ULONG64)(ULONG_PTR)it->t.r, (ULONG64)(ULONG_PTR)it->t.inner,
		 (ULONG64)it->t.width, (ULONG64)it->t.height, (ULONG64)it->t.format, UMD_S(what), UMD_S(texels),
		 UMD_S(it->grid ? "; non-zero in the 16 x 16 grid: " : ""), (ULONG64)(it->grid ? set : 0),
		 UMD_S(it->grid ? " of 256" : " (no grid)"));
}

// At the next present: the readback's texels, written.
void umd12_tr_read_finish(void)
{
	BYTE *p;
	UINT i;

	if (!pending_frame || !readback)
		return;
	for (i = 0; i < pipeline_count; i++)
		umd_logf("umd12 trace frame %u pipeline %X vs %X ps %X: %u textures named by its pixel stage's tables%s",
			 (ULONG64)pending_frame, (ULONG64)(ULONG_PTR)pipelines[i].pso, pipelines[i].vs, pipelines[i].ps,
			 (ULONG64)pipelines[i].textures,
			 UMD_S(pipelines[i].unbounded ? " (a range of unbounded size: only its first 4 looked at)" : ""));
	if (SUCCEEDED(ID3D12Resource_Map(readback, 0, NULL, (void **)&p))) {
		for (i = 0; i < item_count; i++)
			say_item(&items[i], p);
		ID3D12Resource_Unmap(readback, 0, NULL);
	} else {
		umd_logf("umd12 trace frame %u: the readback could not be mapped", (ULONG64)pending_frame);
	}
	pending_frame = 0;
	item_count = 0;
}
