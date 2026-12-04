// SPDX-License-Identifier: MIT
//
// The video device's sub-object table entry.
// Advertising ID3D11VideoDevice without a working video processor causes
// Chromium/Edge to enable DComp video overlays and fail in
// CreateVideoProcessorEnumerator, crashing its GPU process. Refuse video
// sub-objects until a real video processor exists so callers fall back
// cleanly without DComp overlay faults.

#include "umd.h"

static HRESULT APIENTRY retrieve_sub_object(D3D10DDI_HDEVICE device, UINT32 id, SIZE_T in_bytes, void *in,
					    SIZE_T out_bytes, void *out)
{
	(void)device;
	(void)in_bytes;
	(void)in;
	(void)out_bytes;
	(void)out;
	umd_log("video: sub-object refused", id);
	return E_NOTIMPL;
}

// At CreateDevice: where the runtime asks for the video tables.
void umd_video_init(D3D10DDIARG_CREATEDEVICE *args)
{
	if (args->ppfnRetrieveSubObject)
		*args->ppfnRetrieveSubObject = retrieve_sub_object;
}
