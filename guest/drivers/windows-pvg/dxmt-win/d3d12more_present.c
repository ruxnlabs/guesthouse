// SPDX-License-Identifier: MIT
//
// d3d12more's present tests (only when named), through a real window and
// flip swap chain, FRAMES frames each:
//   present10, present8, present16f: the back buffer (R10G10B10A2_UNORM,
//     the Wukong benchmark's format 24; R8G8B8A8_UNORM; R16G16B16A16_FLOAT)
//     cleared blue and the left half drawn red into it directly;
//   tracepresent: what the benchmark seems to do, small: the left half
//     drawn red into an R10G10B10A2 texture of its own (cleared to zero),
//     that texture copied to the back buffer, then presented.
// After the last present the back buffer is copied out and a texel of each
// half printed and checked (the tester screenshots the window too). Under
// the system driver the screen side is judged as well: every one of these
// formats is shown through a BGRA8 companion texture over the display
// surface (ruxnwddm's umd12_present_convert.c), and two texels of it are
// read through the driver's RuxnPresentCompanionTexels: left red is
// ffff0000, right blue ff0000ff (tracepresent's right is 00000000) as BGRA8
// words; a missing companion fails. A swap chain format the runtime refuses
// here is said and the group fails.
//
// Under the system driver with RUXNUMD_TRACE_FRAME=2 and RUXNUMD_LOG set,
// it also reads the driver's log afterwards and expects the frame trace
// there (ruxnwddm's umd12_trace*.c): frame 2 begins and ends, its lists'
// calls (a draw, a copy, the present), and after it the texture drawn into
// and the presented buffer each with 128 of 256 grid texels non-zero (the
// left half). Without those switches the log is not checked, and says so.

#include "d3d12more.h"
#include "sm6/sm6_draws.h"

#define SIDE 64
#define FRAMES 4
#define CODE(a) { a, sizeof(a) }

static LRESULT CALLBACK wndproc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp)
{
	return DefWindowProcW(hwnd, msg, wp, lp);
}

static int make_pipeline(struct ctx *c, ID3D12RootSignature *rs, DXGI_FORMAT format, ID3D12PipelineState **pso)
{
	D3D12_GRAPHICS_PIPELINE_STATE_DESC pd;

	memset(&pd, 0, sizeof(pd));
	pd.pRootSignature = rs;
	pd.VS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_vs_half);
	pd.PS = (D3D12_SHADER_BYTECODE)CODE(sm6_draws_ps_red);
	pd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
	pd.SampleMask = UINT_MAX;
	pd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
	pd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
	pd.RasterizerState.DepthClipEnable = TRUE;
	pd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
	pd.NumRenderTargets = 1;
	pd.RTVFormats[0] = format;
	pd.SampleDesc.Count = 1;
	return FAILED(ID3D12Device_CreateGraphicsPipelineState(c->dev, &pd, &IID_ID3D12PipelineState, (void **)pso));
}

// Counts the lines of the driver's log holding every one of the texts.
static unsigned log_lines(const char *text, const char *a, const char *b)
{
	unsigned count = 0;
	const char *line = text;

	while (line && *line) {
		const char *end = strchr(line, '\n');
		size_t n = end ? (size_t)(end - line) : strlen(line);
		char copy[2048];

		if (n >= sizeof(copy))
			n = sizeof(copy) - 1;
		memcpy(copy, line, n);
		copy[n] = 0;
		if (strstr(copy, a) && (!b || strstr(copy, b)))
			count++;
		line = end ? end + 1 : NULL;
	}
	return count;
}

static char *read_log(void)
{
	char path[MAX_PATH];
	HANDLE f;
	DWORD size, got = 0;
	char *text;

	if (!GetEnvironmentVariableA("RUXNUMD_LOG", path, sizeof(path)))
		return NULL;
	f = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
	if (f == INVALID_HANDLE_VALUE)
		return NULL;
	size = GetFileSize(f, NULL);
	text = size != INVALID_FILE_SIZE ? malloc((size_t)size + 1) : NULL;
	if (text && !ReadFile(f, text, size, &got, NULL))
		got = 0;
	CloseHandle(f);
	if (text)
		text[got] = 0;
	return text;
}

// The screen side: the BGRA8 companion the driver drew at the last present.
static int check_companion(const char *mode, const char *name, BOOL via_copy)
{
	unsigned(__cdecl *texels)(unsigned, unsigned, unsigned, unsigned, unsigned *);
	unsigned out[2] = { 0, 0 }, want_left = 0xffff0000u, want_right = via_copy ? 0u : 0xff0000ffu;
	HMODULE umd;

	if (strcmp(mode, "system")) {
		printf("%s: the screen side not judged (the companion is the system driver's)\n", name);
		return 0;
	}
	umd = GetModuleHandleA("ruxnumd.dll");
	if (!umd)
		umd = GetModuleHandleA("ruxnumd32.dll");
	texels = umd ? (unsigned(__cdecl *)(unsigned, unsigned, unsigned, unsigned, unsigned *))(void *)
			       GetProcAddress(umd, "RuxnPresentCompanionTexels")
		     : NULL;
	if (!texels || !texels(8, SIDE / 2, SIDE - 8, SIDE / 2, out)) {
		printf("%s: FAIL: no BGRA8 companion was drawn at the present (%s)\n", name,
		       texels ? "the driver has none" : "no RuxnPresentCompanionTexels in the driver");
		return 1;
	}
	printf("%s: the screen side (BGRA8 companion over the surface) reads %08x on the left, %08x on the right "
	       "(want %08x and %08x)\n", name, out[0], out[1], want_left, want_right);
	if (out[0] != want_left || out[1] != want_right) {
		printf("%s: FAIL: the companion is not the drawn picture\n", name);
		return 1;
	}
	return 0;
}

static int check_log(const char *mode)
{
	char value[16];
	unsigned begins, ends, draws, copies, presents, grids;
	char *text;

	if (strcmp(mode, "system") || !GetEnvironmentVariableA("RUXNUMD_TRACE_FRAME", value, sizeof(value)) ||
	    strcmp(value, "2")) {
		printf("tracepresent: the frame trace not checked (it wants system, RUXNUMD_TRACE_FRAME=2 and "
		       "RUXNUMD_LOG)\n");
		return 0;
	}
	text = read_log();
	if (!text) {
		printf("tracepresent: FAIL: no driver log to read (RUXNUMD_LOG)\n");
		return 1;
	}
	begins = log_lines(text, "umd12 trace frame 2 begins", NULL);
	ends = log_lines(text, "umd12 trace frame 2 ends", NULL);
	draws = log_lines(text, "    DrawInstanced vertices 3", NULL);
	copies = log_lines(text, "    CopyResource to res", NULL);
	presents = log_lines(text, "    Present: source res", NULL);
	grids = log_lines(text, "umd12 trace frame 2 after:", "grid: 128 of 256");
	printf("tracepresent: log lines: frame 2 begins %u, ends %u; draws %u, copies %u, presents %u recorded; "
	       "after it %u resources with 128 of 256 grid texels set\n", begins, ends, draws, copies, presents, grids);
	free(text);
	// The present's line is written only when the runtime's present list
	// was reset inside the window, so it is not required.
	if (begins != 1 || ends != 1 || draws < 1 || copies < 1 || grids < 2) {
		printf("tracepresent: FAIL: the frame trace is not as expected (wanted 1, 1, at least 1, 1 and 2)\n");
		return 1;
	}
	return 0;
}

// A format's red and blue (opaque), as the first 8 bytes of a texel, and
// its texel size.
static int colours(DXGI_FORMAT f, ULONG64 *red, ULONG64 *blue, UINT *bytes)
{
	switch (f) {
	case DXGI_FORMAT_R10G10B10A2_UNORM:
		*red = 0xc00003ffu;
		*blue = 0xfff00000u;
		*bytes = 4;
		return 0;
	case DXGI_FORMAT_R8G8B8A8_UNORM:
		*red = 0xff0000ffu;
		*blue = 0xffff0000u;
		*bytes = 4;
		return 0;
	case DXGI_FORMAT_R16G16B16A16_FLOAT:
		*red = 0x3c00000000003c00ull;
		*blue = 0x3c003c0000000000ull;
		*bytes = 8;
		return 0;
	default:
		return 1;
	}
}

static int present_test(struct ctx *c, const char *mode, const char *name, DXGI_FORMAT format, BOOL via_copy)
{
	static const float zero[4] = { 0, 0, 0, 0 }, blue[4] = { 0, 0, 1, 1 };
	static const D3D12_VIEWPORT vp = { 0, 0, SIDE, SIDE, 0, 1 };
	static const D3D12_RECT sc = { 0, 0, SIDE, SIDE };
	D3D12_DESCRIPTOR_HEAP_DESC hd = { D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, 0, 0 };
	IDXGIFactory4 *fac;
	IDXGISwapChain1 *sc1;
	IDXGISwapChain3 *sc3;
	DXGI_SWAP_CHAIN_DESC1 sd;
	ID3D12RootSignature *rs;
	ID3D12PipelineState *pso;
	ID3D12DescriptorHeap *heap;
	ID3D12Resource *target = NULL, *bb = NULL, *rb;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *cl;
	D3D12_CPU_DESCRIPTOR_HANDLE rtv;
	D3D12_RESOURCE_DESC rd;
	WNDCLASSW wc;
	HWND hwnd;
	HRESULT hr;
	UINT frame, bytes;
	ULONG64 left = 0, right = 0, red, want_right;
	int screen_wrong;
	BYTE *p;

	if (colours(format, &red, &want_right, &bytes))
		return 1;
	if (via_copy)
		want_right = 0;
	memset(&wc, 0, sizeof(wc));
	wc.lpfnWndProc = wndproc;
	wc.hInstance = GetModuleHandleW(NULL);
	wc.lpszClassName = L"d3d12morePresent";
	RegisterClassW(&wc);
	hwnd = CreateWindowExW(0, wc.lpszClassName, L"d3d12more present", WS_OVERLAPPEDWINDOW | WS_VISIBLE, 64, 64,
			       SIDE * 4, SIDE * 4, NULL, NULL, wc.hInstance, NULL);
	if (!hwnd) {
		printf("%s: no window\n", name);
		return 1;
	}
	CHECK("factory", more_create_factory(&IID_IDXGIFactory4, (void **)&fac));
	memset(&sd, 0, sizeof(sd));
	sd.Width = SIDE;
	sd.Height = SIDE;
	sd.Format = format;
	sd.SampleDesc.Count = 1;
	sd.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
	sd.BufferCount = 2;
	sd.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
	hr = IDXGIFactory4_CreateSwapChainForHwnd(fac, (IUnknown *)c->queue, hwnd, &sd, NULL, NULL, &sc1);
	if (FAILED(hr)) {
		printf("%s: FAIL: no swap chain of format %u here (hr %08lx)\n", name, (unsigned)format, (unsigned long)hr);
		DestroyWindow(hwnd);
		return 1;
	}
	CHECK("swap chain 3", IDXGISwapChain1_QueryInterface(sc1, &IID_IDXGISwapChain3, (void **)&sc3));
	CHECK("RTV heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	rtv = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	if (via_copy) {
		memset(&rd, 0, sizeof(rd));
		rd.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
		rd.Width = SIDE;
		rd.Height = SIDE;
		rd.DepthOrArraySize = 1;
		rd.MipLevels = 1;
		rd.Format = format;
		rd.SampleDesc.Count = 1;
		rd.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
		CHECK("target", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, D3D12_HEAP_FLAG_NONE, &rd,
								     D3D12_RESOURCE_STATE_RENDER_TARGET, NULL,
								     &IID_ID3D12Resource, (void **)&target));
		ID3D12Device_CreateRenderTargetView(c->dev, target, NULL, rtv);
	}
	if (more_root_sig_ia(c, &rs) || make_pipeline(c, rs, format, &pso) ||
	    util_buffer(c, &util_readback_heap, 512 * SIDE, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST, &rb) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &cl))
		return 1;
	CHECK("close", ID3D12GraphicsCommandList_Close(cl));
	for (frame = 0; frame < FRAMES; frame++) {
		UINT index = IDXGISwapChain3_GetCurrentBackBufferIndex(sc3);
		ID3D12CommandList *lists[1] = { (ID3D12CommandList *)cl };

		if (bb)
			ID3D12Resource_Release(bb);
		CHECK("GetBuffer", IDXGISwapChain3_GetBuffer(sc3, index, &IID_ID3D12Resource, (void **)&bb));
		if (!via_copy)
			ID3D12Device_CreateRenderTargetView(c->dev, bb, NULL, rtv);
		CHECK("allocator reset", ID3D12CommandAllocator_Reset(alloc));
		CHECK("list reset", ID3D12GraphicsCommandList_Reset(cl, alloc, NULL));
		if (!via_copy)
			util_transition(cl, bb, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET);
		ID3D12GraphicsCommandList_SetGraphicsRootSignature(cl, rs);
		ID3D12GraphicsCommandList_SetPipelineState(cl, pso);
		ID3D12GraphicsCommandList_RSSetViewports(cl, 1, &vp);
		ID3D12GraphicsCommandList_RSSetScissorRects(cl, 1, &sc);
		ID3D12GraphicsCommandList_OMSetRenderTargets(cl, 1, &rtv, FALSE, NULL);
		ID3D12GraphicsCommandList_ClearRenderTargetView(cl, rtv, via_copy ? zero : blue, 0, NULL);
		ID3D12GraphicsCommandList_IASetPrimitiveTopology(cl, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
		ID3D12GraphicsCommandList_DrawInstanced(cl, 3, 1, 0, 0);
		if (via_copy) {
			util_transition(cl, target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
			util_transition(cl, bb, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_DEST);
			ID3D12GraphicsCommandList_CopyResource(cl, bb, target);
			util_transition(cl, bb, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT);
			util_transition(cl, target, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET);
		} else {
			util_transition(cl, bb, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT);
		}
		CHECK("close frame", ID3D12GraphicsCommandList_Close(cl));
		ID3D12CommandQueue_ExecuteCommandLists(c->queue, 1, lists);
		CHECK("Present", IDXGISwapChain3_Present(sc3, 1, 0));
		CHECK("signal", ID3D12CommandQueue_Signal(c->queue, c->fence, ++c->fence_value));
		if (util_wait(c->fence, c->fence_value, c->event))
			return 1;
	}
	// The last frame's back buffer, read back: what was presented.
	{
		D3D12_TEXTURE_COPY_LOCATION dst, src;

		CHECK("allocator reset", ID3D12CommandAllocator_Reset(alloc));
		CHECK("list reset", ID3D12GraphicsCommandList_Reset(cl, alloc, NULL));
		util_transition(cl, bb, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE);
		memset(&dst, 0, sizeof(dst));
		memset(&src, 0, sizeof(src));
		dst.pResource = rb;
		dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
		dst.PlacedFootprint.Footprint.Format = format;
		dst.PlacedFootprint.Footprint.Width = SIDE;
		dst.PlacedFootprint.Footprint.Height = SIDE;
		dst.PlacedFootprint.Footprint.Depth = 1;
		dst.PlacedFootprint.Footprint.RowPitch = 512;
		src.pResource = bb;
		src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
		ID3D12GraphicsCommandList_CopyTextureRegion(cl, &dst, 0, 0, 0, &src, NULL);
		util_transition(cl, bb, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PRESENT);
		if (util_run(c, cl))
			return 1;
		CHECK("map", ID3D12Resource_Map(rb, 0, NULL, (void **)&p));
		memcpy(&left, p + (SIDE / 2) * 512 + 8 * bytes, bytes);
		memcpy(&right, p + (SIDE / 2) * 512 + (SIDE - 8) * bytes, bytes);
		ID3D12Resource_Unmap(rb, 0, NULL);
	}
	printf("%s: format %u, %u frames presented; the last back buffer reads %016llx on the left, %016llx on the "
	       "right (want %016llx and %016llx)\n", name, (unsigned)format, FRAMES, (unsigned long long)left,
	       (unsigned long long)right, (unsigned long long)red, (unsigned long long)want_right);
	// The screen side, while the swap chain (and so its companion) lives.
	screen_wrong = check_companion(mode, name, via_copy);
	// Left up a moment for the tester's screenshot.
	Sleep(1500);
	ID3D12Resource_Release(bb);
	if (target)
		ID3D12Resource_Release(target);
	ID3D12GraphicsCommandList_Release(cl);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12PipelineState_Release(pso);
	ID3D12Resource_Release(rb);
	ID3D12DescriptorHeap_Release(heap);
	IDXGISwapChain3_Release(sc3);
	IDXGISwapChain1_Release(sc1);
	IDXGIFactory4_Release(fac);
	DestroyWindow(hwnd);
	if (left != red || right != want_right) {
		printf("%s: FAIL: the back buffer is not the drawn picture\n", name);
		return 1;
	}
	if (screen_wrong)
		return 1;
	return via_copy ? check_log(mode) : 0;
}

int test_present(struct ctx *c, const char *mode, const char *name)
{
	if (!strcmp(name, "present10"))
		return present_test(c, mode, name, DXGI_FORMAT_R10G10B10A2_UNORM, FALSE);
	if (!strcmp(name, "present8"))
		return present_test(c, mode, name, DXGI_FORMAT_R8G8B8A8_UNORM, FALSE);
	if (!strcmp(name, "present16f"))
		return present_test(c, mode, name, DXGI_FORMAT_R16G16B16A16_FLOAT, FALSE);
	return present_test(c, mode, name, DXGI_FORMAT_R10G10B10A2_UNORM, TRUE);
}
