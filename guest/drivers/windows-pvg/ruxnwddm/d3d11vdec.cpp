// SPDX-License-Identifier: MIT
// One adapter and one D3D11 device per process. Exercise decoder output
// views, staging readback and both ways of submitting the decoder buffers.
#define NOMINMAX
#include <windows.h>
#include <d3d11_1.h>
#include <initguid.h>
#include <dxva.h>
#include <wrl/client.h>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>
#include "vdec_request.h"

using Microsoft::WRL::ComPtr;
static_assert(sizeof(DXVA_PicParams_AV1) == 912 && sizeof(DXVA_Tile_AV1) == 16);
static_assert(sizeof(DXVA_PicParams_VP9) == 208 && sizeof(DXVA_Slice_VPx_Short) == 10);

static void check(HRESULT hr, const char *what)
{
	if (FAILED(hr)) {
		fprintf(stderr, "%lu: %s failed: %08lx\n", GetCurrentProcessId(), what, hr);
		exit(1);
	}
}
#define CHECK(call) check((call), #call)

static void require(bool condition, const char *what)
{
	if (!condition) {
		fprintf(stderr, "%lu: %s\n", GetCurrentProcessId(), what);
		exit(1);
	}
}

static double now()
{
	LARGE_INTEGER q, freq;
	QueryPerformanceCounter(&q);
	QueryPerformanceFrequency(&freq);
	return 1000. * q.QuadPart / freq.QuadPart;
}

static constexpr UINT slices = 16;

struct Video {
	ComPtr<ID3D11Device> device;
	ComPtr<ID3D11DeviceContext> context;
	ComPtr<ID3D11VideoDevice1> vd;
	ComPtr<ID3D11VideoContext1> vc;
	ComPtr<ID3D11VideoDecoder> decoder;
	ComPtr<ID3D11Texture2D> array, staging;
	ComPtr<ID3D11VideoDecoderOutputView> views[slices];
	UINT width, height;

	void open()
	{
		ComPtr<IDXGIFactory1> factory;
		ComPtr<IDXGIAdapter1> adapter;
		CHECK(CreateDXGIFactory1(IID_PPV_ARGS(&factory)));
		for (UINT i = 0;; i++) {
			CHECK(factory->EnumAdapters1(i, adapter.ReleaseAndGetAddressOf()));
			DXGI_ADAPTER_DESC1 desc;
			CHECK(adapter->GetDesc1(&desc));
			if (desc.VendorId == 0x1af4 && desc.DeviceId == 0x10f1) break;
		}
		D3D_FEATURE_LEVEL level;
		const D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
		CHECK(D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
					D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
					levels, ARRAYSIZE(levels), D3D11_SDK_VERSION, &device, &level, &context));
		CHECK(device.As(&vd));
		CHECK(context.As(&vc));
		UINT mask;
		CHECK(device->CheckFormatSupport(DXGI_FORMAT_NV12, &mask));
		UINT n = vd->GetVideoDecoderProfileCount();
		printf("%lu: feature level %x, NV12 %08x, decoder output %u, %u profiles\n",
		       GetCurrentProcessId(), level, mask, !!(mask & D3D11_FORMAT_SUPPORT_DECODER_OUTPUT), n);
		for (UINT i = 0; i < n; ++i) {
			GUID g;
			CHECK(vd->GetVideoDecoderProfile(i, &g));
			BOOL nv12 = FALSE, p010 = FALSE;
			CHECK(vd->CheckVideoDecoderFormat(&g, DXGI_FORMAT_NV12, &nv12));
			CHECK(vd->CheckVideoDecoderFormat(&g, DXGI_FORMAT_P010, &p010));
			WCHAR guid[40];
			StringFromGUID2(g, guid, ARRAYSIZE(guid));
			printf("  %ls NV12=%d P010=%d\n", guid, nv12, p010);
			const UINT sizes[][2] = {{1920,1080}, {3840,2160}, {8192,4352}, {8192,8192}};
			for (const auto &size : sizes) {
				D3D11_VIDEO_DECODER_DESC d = {g, size[0], size[1], DXGI_FORMAT_NV12};
				UINT count = 0, caps = 0;
				HRESULT hr = vd->GetVideoDecoderConfigCount(&d, &count);
				DXGI_RATIONAL rate = {60,1};
				HRESULT caps_hr = vd->GetVideoDecoderCaps(&g, size[0], size[1], &rate, 0, nullptr, &caps);
				printf("    %ux%u configs=%u (%08lx) caps=%x (%08lx)\n",
				       size[0], size[1], count, hr, caps, caps_hr);
				for (UINT k = 0; k < count; ++k) {
					D3D11_VIDEO_DECODER_CONFIG cfg;
					CHECK(vd->GetVideoDecoderConfig(&d, k, &cfg));
					printf("      raw=%u min=%u specific=%04x clear=%d\n", cfg.ConfigBitstreamRaw,
					       cfg.ConfigMinRenderTargetBuffCount, cfg.ConfigDecoderSpecific,
					       cfg.guidConfigBitstreamEncryption == DXVA_NoEncrypt);
				}
			}
		}
	}

	void create(bool av1, UINT w, UINT h)
	{
		width = w;
		height = h;
		GUID g = av1 ? DXVA_ModeAV1_VLD_Profile0 : DXVA_ModeVP9_VLD_Profile0;
		D3D11_VIDEO_DECODER_DESC desc = {g, w, h, DXGI_FORMAT_NV12};
		D3D11_VIDEO_DECODER_CONFIG cfg;
		CHECK(vd->GetVideoDecoderConfig(&desc, 0, &cfg));
		require(cfg.ConfigBitstreamRaw == 1 && !(cfg.ConfigDecoderSpecific & 0x4000) &&
			cfg.guidConfigBitstreamEncryption == DXVA_NoEncrypt, "unexpected decoder configuration");
		CHECK(vd->CreateVideoDecoder(&desc, &cfg, &decoder));
		D3D11_TEXTURE2D_DESC t = {};
		t.Width = (w + 15) & ~15u;
		t.Height = (h + 15) & ~15u;
		t.MipLevels = t.SampleDesc.Count = 1;
		t.ArraySize = slices;
		t.Format = DXGI_FORMAT_NV12;
		t.BindFlags = D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE;
		t.MiscFlags = D3D11_RESOURCE_MISC_SHARED;
		CHECK(device->CreateTexture2D(&t, nullptr, &array));
		for (UINT i = 0; i < slices; ++i) {
			D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC v = {};
			v.DecodeProfile = g;
			v.ViewDimension = D3D11_VDOV_DIMENSION_TEXTURE2D;
			v.Texture2D.ArraySlice = i;
			CHECK(vd->CreateVideoDecoderOutputView(array.Get(), &v, &views[i]));
		}
		t.ArraySize = 1;
		t.Usage = D3D11_USAGE_STAGING;
		t.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
		t.BindFlags = t.MiscFlags = 0;
		CHECK(device->CreateTexture2D(&t, nullptr, &staging));
	}

	void decode(UINT slice, const void *pp, UINT params, const void *control, UINT ctrl,
		    const BYTE *stream, UINT bytes, bool submit1, bool die)
	{
		CHECK(vc->DecoderBeginFrame(decoder.Get(), views[slice].Get(), 0, nullptr));
		const D3D11_VIDEO_DECODER_BUFFER_TYPE types[] = {
			D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
			D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
			D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
		};
		const void *data[] = {pp, control, stream};
		const UINT sizes[] = {params, ctrl, bytes};
		D3D11_VIDEO_DECODER_BUFFER_DESC desc[3] = {};
		D3D11_VIDEO_DECODER_BUFFER_DESC1 d1[3] = {};
		for (UINT i = 0; i < 3; i++) {
			UINT cap;
			void *p;
			CHECK(vc->GetDecoderBuffer(decoder.Get(), types[i], &cap, &p));
			require(p && sizes[i] <= cap, "decoder buffer too small");
			memcpy(p, data[i], sizes[i]);
			CHECK(vc->ReleaseDecoderBuffer(decoder.Get(), types[i]));
			desc[i].BufferType = d1[i].BufferType = types[i];
			desc[i].DataSize = d1[i].DataSize = sizes[i];
		}
		if (die) {
			printf("terminating during submit without closing the decoder (exit 77)\n");
			fflush(stdout);
			HANDLE killer = CreateThread(nullptr, 0, [](void *) -> DWORD {
				Sleep(1);
				TerminateProcess(GetCurrentProcess(), 77);
				return 0;
			}, nullptr, 0, nullptr);
			require(killer != nullptr, "CreateThread failed");
			CloseHandle(killer);
		}
		if (submit1) CHECK(vc->SubmitDecoderBuffers1(decoder.Get(), 3, d1));
		else CHECK(vc->SubmitDecoderBuffers(decoder.Get(), 3, desc));
		if (die) TerminateProcess(GetCurrentProcess(), 77);
		CHECK(vc->DecoderEndFrame(decoder.Get()));
	}

	uint64_t read(UINT slice)
	{
		context->CopySubresourceRegion(staging.Get(), 0, 0, 0, 0, array.Get(), slice, nullptr);
		D3D11_MAPPED_SUBRESOURCE map;
		CHECK(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &map));
		require(map.pData && map.RowPitch >= width, "bad NV12 pitch");
		uint64_t hash = 14695981039346656037ull;
		for (UINT row = 0; row < height + height / 2; ++row) {
			UINT y = row < height ? row : ((height + 15) & ~15u) + row - height;
			const BYTE *p = (BYTE *)map.pData + (size_t)y * map.RowPitch;
			for (UINT col = 0; col < width; ++col) hash = (hash ^ p[col]) * 1099511628211ull;
		}
		context->Unmap(staging.Get(), 0);
		return hash;
	}
};

static void play(Video &video, bool av1, const wchar_t *path, UINT limit, bool submit1, bool die)
{
	FILE *file = _wfopen(path, L"rb");
	std::wstring side = std::wstring(path) + (av1 ? L".dxva" : L".idx");
	FILE *idx = _wfopen(side.c_str(), L"rb");
	require(file && idx, "cannot open stream or index");
	if (av1) {
		UINT header[3];
		require(fread(header, sizeof(header), 1, idx) && header[0] == 0x31415844u &&
			header[1] == video.width && header[2] == video.height, "bad AV1 index");
	}
	std::vector<BYTE> stream;
	bool valid[slices] = {};
	UINT shown = 0, decoded = 0;
	double sum = 0;
	while (shown < limit) {
		UINT bytes, slice;
		unsigned long long offset;
		DXVA_PicParams_AV1 p = {};
		if (av1) {
			UINT at;
			size_t got = fread(&at, 1, sizeof(at), idx);
			if (!got && feof(idx)) break;
			require(got == sizeof(at), "short AV1 offset");
			offset = at;
			require(fread(&bytes, sizeof(bytes), 1, idx) && fread(&p, sizeof(p), 1, idx), "short AV1 record");
			slice = p.CurrPicTextureIndex;
			require(slice < slices && (bytes || valid[slice]), "invalid AV1 slice");
		} else {
			unsigned long long pts;
			int n = fscanf(idx, "%llu %u %llu", &offset, &bytes, &pts);
			if (n == EOF && feof(idx)) break;
			require(n == 3 && bytes, "bad VP9 index");
			slice = decoded % slices;
		}
		double ms = 0;
		if (bytes) {
			require(bytes <= VDEC_MAX_AU && offset <= INT64_MAX &&
				!_fseeki64(file, offset, SEEK_SET), "bad frame range");
			stream.resize((bytes + 127) & ~127u);
			require(fread(stream.data(), 1, bytes, file) == bytes, "short frame");
			memset(stream.data() + bytes, 0, stream.size() - bytes);
			double start = now();
			bool kill = die && decoded == 2;
			if (av1) {
				DXVA_Tile_AV1 tile = {0, bytes, 0, 0, 0, 255, 0};
				video.decode(slice, &p, sizeof(p), &tile, sizeof(tile), stream.data(), stream.size(), submit1, kill);
			} else {
				DXVA_PicParams_VP9 v = {};
				v.width = video.width;
				v.height = video.height;
				v.CurrPic.Index7Bits = slice;
				v.subsampling_x = v.subsampling_y = 1;
				v.frame_type = (stream[0] >> 2) & 1;
				v.show_frame = (stream[0] >> 1) & 1;
				v.StatusReportFeedbackNumber = decoded + 1;
				DXVA_Slice_VPx_Short control = {0, (UINT)stream.size(), 0};
				video.decode(slice, &v, sizeof(v), &control, sizeof(control), stream.data(), stream.size(), submit1, kill);
			}
			ms = now() - start;
			sum += ms;
			decoded++;
			valid[slice] = true;
			if (av1 && !p.format.show_frame) continue;
		}
		double start = now();
		uint64_t hash = video.read(slice);
		printf("%lu picture=%u slice=%u fnv1a=%016llx decode_ms=%.3f read_hash_ms=%.3f\n",
		       GetCurrentProcessId(), shown++, slice, hash, ms, now() - start);
	}
	require(shown && decoded && !die, "input ended too soon");
	printf("%lu: %u decoded, %u shown, %.3f ms/decode excluding readback\n",
	       GetCurrentProcessId(), decoded, shown, sum / decoded);
	fclose(idx);
	fclose(file);
}

int wmain(int argc, wchar_t **argv)
{
	bool two = false, die = false, submit1 = false;
	std::wstring child;
	int arg = 1;
	while (arg < argc && !wcsncmp(argv[arg], L"--", 2)) {
		if (!wcscmp(argv[arg], L"--two")) two = true;
		else if (!wcscmp(argv[arg], L"--exit")) die = true;
		else if (!wcscmp(argv[arg], L"--submit1")) submit1 = true;
		else if (!wcscmp(argv[arg], L"--child") && arg + 1 < argc) child = argv[++arg];
		else if (wcscmp(argv[arg], L"--list")) return 2;
		arg++;
	}
	Video v;
	v.open();
	if (arg == argc) return 0;
	require(argc - arg == 4 || argc - arg == 5,
		"d3d11vdec [--two] [--exit] [--submit1] vp9|av1 FILE WIDTH HEIGHT [SHOWN]");
	bool av1 = !wcscmp(argv[arg], L"av1");
	require(av1 || !wcscmp(argv[arg], L"vp9"), "unknown codec");
	UINT w = _wtoi(argv[arg+2]), h = _wtoi(argv[arg+3]);
	UINT limit = argc - arg == 5 ? (UINT)_wtoi(argv[arg+4]) : UINT_MAX;
	require(video_size(w, h) && !((w | h) & 1), "expected even NV12 size");
	v.create(av1, w, h);
	PROCESS_INFORMATION pi = {};
	if (two && child.empty()) {
		std::wstring name = L"Local\\d3d11vdec-" + std::to_wstring(GetCurrentProcessId());
		HANDLE ready = CreateEventW(nullptr, TRUE, FALSE, name.c_str());
		require(ready && GetLastError() != ERROR_ALREADY_EXISTS, "CreateEvent failed");
		WCHAR exe[32768];
		DWORD length = GetModuleFileNameW(nullptr, exe, ARRAYSIZE(exe));
		require(length && length < ARRAYSIZE(exe), "cannot get executable path");
		std::wstring cmd = std::wstring(L"\"") + exe + L"\" --child " + name + L" --submit1";
		for (int i = arg; i < argc; ++i) cmd += std::wstring(L" \"") + argv[i] + L"\"";
		STARTUPINFOW si = {};
		si.cb = sizeof(si);
		require(CreateProcessW(exe, cmd.data(), nullptr, nullptr, FALSE, 0, nullptr, nullptr, &si, &pi),
			"child did not start");
		CloseHandle(pi.hThread);
		HANDLE handles[] = {ready, pi.hProcess};
		require(WaitForMultipleObjects(2, handles, FALSE, 30000) == WAIT_OBJECT_0, "child decoder did not open");
		CloseHandle(ready);
	} else if (!child.empty()) {
		HANDLE ready = OpenEventW(EVENT_MODIFY_STATE, FALSE, child.c_str());
		require(ready && SetEvent(ready), "parent vanished");
		CloseHandle(ready);
	}
	play(v, av1, argv[arg+1], limit, submit1, die);
	if (pi.hProcess) {
		DWORD code;
		require(WaitForSingleObject(pi.hProcess, 120000) == WAIT_OBJECT_0 &&
			GetExitCodeProcess(pi.hProcess, &code) && !code, "child decode failed");
		CloseHandle(pi.hProcess);
	}
	return 0;
}
