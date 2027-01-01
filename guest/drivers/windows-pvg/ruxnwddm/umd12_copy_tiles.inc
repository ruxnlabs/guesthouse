// SPDX-License-Identifier: MIT
// CopyTiles shares the command list's buffer and texture copy paths.

// The texture's inner resource has committed backing. Let the usual
// texture copy path handle the linear buffer footprints.
// Check the entire region before recording any part of it.
static BOOL copy_texture_tiles(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HRESOURCE hres,
			       const D3D12DDI_TILED_RESOURCE_COORDINATE *start,
			       const D3D12DDI_TILE_REGION_SIZE *size, D3D12DDI_HRESOURCE hbuf,
			       UINT64 offset, D3D12DDI_TILE_COPY_FLAGS flags)
{
	UMD12_RESOURCE *r = hres.pDrvPrivate, *buf = hbuf.pDrvPrivate;
	const D3D12_RESOURCE_DESC *d = &r->desc;
	D3D12DDIARG_PHYSICAL_SUBRESOURCE_PITCHED_LAYOUT layout;
	D3D12DDIARG_PLACED_RESOURCE footprint = { D3D12DDI_RL_PLACED_PHYSICAL_SUBRESOURCE_PITCHED, &layout };
	D3D12DDIARG_PLACED_RESOURCE sub = { D3D12DDI_RL_SELECT_SUBRESOURCE, NULL };
	D3D12DDIARG_BUFFER_PLACEMENT tiled, linear;
	UINT mip, w, h, tw, th, cols, rows, copies, i, x, y;
	UINT direction = flags & ~D3D12DDI_TILE_COPY_FLAG_NO_HAZARD;

	if (direction != D3D12DDI_TILE_COPY_FLAG_LINEAR_BUFFER_TO_SWIZZLED_TILED_RESOURCE &&
	    direction != D3D12DDI_TILE_COPY_FLAG_SWIZZLED_TILED_RESOURCE_TO_LINEAR_BUFFER)
		return FALSE;
	if (!buf->inner || !size->NumTiles || offset % D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT ||
	    offset > buf->desc.Width || size->NumTiles > (buf->desc.Width - offset) / D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES)
		return FALSE;
	if (!r->inner || d->Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || d->SampleDesc.Count != 1 ||
	    !d->MipLevels || d->MipLevels > D3D12_REQ_MIP_LEVELS ||
	    start->Subresource >= (UINT)d->MipLevels * d->DepthOrArraySize ||
	    d->Width > D3D12_REQ_TEXTURE2D_U_OR_V_DIMENSION || d->Height > D3D12_REQ_TEXTURE2D_U_OR_V_DIMENSION)
		return FALSE;
	mip = start->Subresource % d->MipLevels;
	w = (UINT)d->Width >> mip;
	h = d->Height >> mip;
	if (!umd12_tile_footprint(d->Format, w, h, &layout))
		return FALSE;
	tw = layout.PhysicalWidth;
	th = layout.PhysicalHeight;
	cols = (w + tw - 1) / tw;
	rows = (h + th - 1) / th;
	if (start->X >= cols || start->Y >= rows || start->Z)
		return FALSE;
	// Both traversal modes stay in one subresource here.
	if (size->UseBox) {
		if (size->Depth != 1 || size->Width > cols - start->X || size->Height > rows - start->Y ||
		    size->NumTiles != size->Width * size->Height)
			return FALSE;
	} else if (size->NumTiles > (rows - start->Y) * cols - start->X) {
		return FALSE;
	}
	// In a single column the next tile starts exactly one tile-height
	// farther down in both layouts. Keep the original th for start->Y.
	copies = size->NumTiles;
	if ((size->UseBox ? size->Width : cols) == 1) {
		layout.PhysicalHeight *= copies;
		layout.SlicePitch *= copies;
		copies = 1;
	}
	tiled.BaseAddress.UMD.hResource = hres;
	tiled.BaseAddress.UMD.Offset = start->Subresource;
	linear.BaseAddress.UMD.hResource = hbuf;
	x = start->X;
	y = start->Y;
	for (i = 0; i < copies; i++) {
		UINT left = x * tw, top = y * th;
		// At an edge only the copy box shrinks. Keep the full row pitch.
		UINT width = min(tw, w - left), height = min(layout.PhysicalHeight, h - top);
		D3D12DDI_BOX box = { 0, 0, 0, (LONG)width, (LONG)height, 1 };

		linear.BaseAddress.UMD.Offset = offset + (UINT64)i * D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES;
		if (direction == D3D12DDI_TILE_COPY_FLAG_LINEAR_BUFFER_TO_SWIZZLED_TILED_RESOURCE) {
			cl_copy_tex12(hcl, &tiled, sub, left, top, 0, &linear, footprint, &box);
		} else {
			box.Left = (LONG)left;
			box.Top = (LONG)top;
			box.Right += box.Left;
			box.Bottom += box.Top;
			cl_copy_tex12(hcl, &linear, footprint, 0, 0, 0, &tiled, sub, &box);
		}
		if (++x == (size->UseBox ? start->X + size->Width : cols)) {
			x = size->UseBox ? start->X : 0;
			y++;
		}
	}
	return TRUE;
}

// Reserved buffers have committed backing (umd12_tiled.c), so a run of
// buffer tiles is a single byte range.
static void APIENTRY cl_copy_tiles12(D3D12DDI_HCOMMANDLIST hcl, D3D12DDI_HRESOURCE hres,
				     const D3D12DDI_TILED_RESOURCE_COORDINATE *start,
				     const D3D12DDI_TILE_REGION_SIZE *size, D3D12DDI_HRESOURCE hbuf,
				     UINT64 offset, D3D12DDI_TILE_COPY_FLAGS flags)
{
	static volatile LONG texture_logged;
	UMD12_RESOURCE *r = hres.pDrvPrivate;
	UMD12_RESOURCE *buf = hbuf.pDrvPrivate;
	D3D12DDIARG_BUFFER_PLACEMENT tiled, linear;
	UINT64 first, bytes;

	if (!r || !buf || !start || !size || buf->desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER)
		return;
	if (r->desc.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER) {
		umd12_first(UMD12_ST_TEXTURE_TILES, "CopyTiles format, flags", r->desc.Format, flags);
		umd12_count(UMD12_ST_TEXTURE_TILES, 1);
		if (!copy_texture_tiles(hcl, hres, start, size, hbuf, offset, flags)) {
			LENS_FAULT(LENS_LEFT_OUT, "CopyTiles for textures");
			if (!InterlockedExchange(&texture_logged, 1))
				umd_logf("umd12 CopyTiles for textures left out");
		}
		return;
	}
	umd12_first(UMD12_ST_BUFFER_TILES, "CopyTiles start, flags", start->X, flags);
	umd12_count(UMD12_ST_BUFFER_TILES, 1);
	first = (UINT64)start->X * D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES;
	bytes = (UINT64)(size->UseBox ? size->Width : size->NumTiles) * D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES;
	if (!bytes || first >= r->desc.Width || offset >= buf->desc.Width)
		return;
	// A committed buffer may end partway through its last tile.
	if (bytes > r->desc.Width - first) {
		if (bytes - (r->desc.Width - first) >= D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES)
			return;
		bytes = r->desc.Width - first;
	}
	if (bytes > buf->desc.Width - offset)
		return;
	tiled.BaseAddress.UMD.hResource = hres;
	tiled.BaseAddress.UMD.Offset = first;
	linear.BaseAddress.UMD.hResource = hbuf;
	linear.BaseAddress.UMD.Offset = offset;
	switch (flags & ~D3D12DDI_TILE_COPY_FLAG_NO_HAZARD) {
	case D3D12DDI_TILE_COPY_FLAG_LINEAR_BUFFER_TO_SWIZZLED_TILED_RESOURCE:
		cl_copy_buf12(hcl, tiled, linear, bytes);
		break;
	case D3D12DDI_TILE_COPY_FLAG_SWIZZLED_TILED_RESOURCE_TO_LINEAR_BUFFER:
		cl_copy_buf12(hcl, linear, tiled, bytes);
		break;
	}
}
