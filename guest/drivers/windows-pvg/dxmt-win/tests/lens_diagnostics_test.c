// SPDX-License-Identifier: MIT
#include <assert.h>
#include <stdio.h>
#include "../../ruxnwddm/umd_lens.h"

#define FAILED(hr) ((hr) < 0)
#define E_PENDING ((HRESULT)0x8000000a)
#define D3DDDIERR_DEVICEREMOVED ((HRESULT)0x88760870)
#define umd_logf(...) ((void)0)
typedef int64_t LONG64;
ULONG lens_keywords = LENS_LIGHT;
static bool creating;
static unsigned seen;
static char text[121];

void lens_fault(unsigned kind, const void *place, const char *detail)
{
	assert(place && !seen);
	seen = kind;
	snprintf(text, sizeof(text), "%s", detail);
}

static unsigned forced;
void umd_flush_faults(BOOL all) { forced += all; }

#include "diagnostics.inc"

static void expect(unsigned kind)
{
	assert(seen == kind);
	seen = 0;
}

int main(void)
{
	lens_keywords = 0;
	umd_lens_device(TRUE);
	lens_keywords = LENS_LIGHT;
	for (unsigned i = 0; i < 100; ++i) {
		umd_lens_device(TRUE);
		umd_lens_device(FALSE);
	}
	assert(!forced);
	umd_lens_device(FALSE);
	assert(forced == 1);

	const HRESULT failed = (HRESULT)0x8007000e;
	const char *const calls[] = {"CreateDevice", "OpenAdapter12", "OpenHeapAndResource", "MapHeap",
		"ResetCommandList", "MakeResident", "SerializeLibrary", "inner device: DLLs not loaded"};
	for (unsigned i = 0; i < sizeof(calls) / sizeof(*calls); ++i) {
		assert(umd12_ret(calls[i], failed) == failed);
		expect(LENS_CALL_FAILED);
		assert(!strcmp(strstr(text, "hr="), "hr=0x8007000e"));
	}
	umd12_ret("MakeResident", E_PENDING);
	umd12_ret("GetCaps", failed);
	expect(0);
	umd12_ret("CreatePipelineState (mesh shaders are not reported)", failed);
	expect(LENS_CALL_FAILED);
	umd12_ret("CreatePipelineState", failed);
	expect(LENS_PIPELINE_FAILED);
	umd_lens_error("D3D12 Close", (HRESULT)0x887a0020);
	expect(LENS_DEVICE_LOST);

#define DXMT(msg, kind) do { RuxnLensFault(LENS_DXMT_ERROR, msg, msg); expect(kind); } while (0)
	DXMT("CreatePipelineState: the geometry shader does not fold (vs 10 bytes)", 0);
	DXMT("CreatePipelineState: geometry shader copies to 4 layers but the input layout has per-instance data; the compute path for geometry shaders is needed", 0);
	DXMT("CreatePipelineState: unsupported MS", LENS_DXMT_ERROR);
	DXMT("unrecognized failure", LENS_DXMT_ERROR);
	DXMT("3D UAV with WSlice unsupported", LENS_UNSUPPORTED);
	DXMT("Failed to create PSO: no device", LENS_PIPELINE_FAILED);
	DXMT("Failed to create compute library: rejected", LENS_PIPELINE_FAILED);
	DXMT("a draw; left out", LENS_LEFT_OUT);
	DXMT("some commands are left out", LENS_LEFT_OUT);
	DXMT("tessellation: LEFT OUT", LENS_LEFT_OUT);
#define WM(msg, kind) do { lens_failed(msg, "FAILED: " msg); expect(kind); } while (0)
	WM("kosm wait_region_ready", LENS_CALL_FAILED);
	WM("kosm wait_value id=12", LENS_CALL_FAILED);
	WM("kosm newHeap private", LENS_CALL_FAILED);
	WM("kosm region import", LENS_CALL_FAILED);
	WM("surface_import: wrong dimensions", LENS_CALL_FAILED);
	WM("control submit: status 0xc00000a3", LENS_DEVICE_LOST);
	WM("newComputePipelineState: missing function", LENS_PIPELINE_FAILED);
	puts("Lens: DDI selection, HRESULTs, retries and failure kinds passed");
}
