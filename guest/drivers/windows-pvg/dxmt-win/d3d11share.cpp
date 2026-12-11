// SPDX-License-Identifier: MIT
// d3d11share.exe: check two processes on the installed Kosmodrom DXMT stack.
#include <windows.h>
#include <dxgi1_6.h>
#include <d3d11_4.h>
#include <wrl/client.h>
#include <cstdio>
#include <cstdlib>
#include <initializer_list>
#include <cstdint>
#include <cwchar>
using Microsoft::WRL::ComPtr;

#ifdef _WIN64
#define SHARE_UMD L"ruxnumd.dll"
#define SHARE_WINEMETAL L"winemetal.dll"
#define SHARE_DXGI L"ruxndxgi.dll"
#define SHARE_D3D11 L"ruxnd3d11.dll"
#else
#define SHARE_UMD L"ruxnumd32.dll"
#define SHARE_WINEMETAL L"winemetal32.dll"
#define SHARE_DXGI L"ruxndxgi32.dll"
#define SHARE_D3D11 L"ruxnd3d11_32.dll"
#endif

static constexpr UINT width = 32, height = 16;
struct OpenAdapter { LUID luid; UINT adapter; };
struct CloseAdapter { UINT adapter; };

static void check(HRESULT hr, const char *what) {
    if (FAILED(hr)) {
        printf("%s failed hr=%08lx\n", what, (unsigned long)hr);
        exit(1);
    }
}
static void require(bool ok, const char *what) {
    if (!ok) {
        printf("%s failed (win32=%lu)\n", what, GetLastError());
        exit(1);
    }
}

struct Device {
    ComPtr<ID3D11Device> system;
    ComPtr<ID3D11Device5> device;
    ComPtr<ID3D11DeviceContext4> context;
    LUID luid{};
    bool matched = false;
    Device() {
        ComPtr<IDXGIFactory1> factory;
        check(CreateDXGIFactory1(IID_PPV_ARGS(&factory)), "system DXGI");
        ComPtr<IDXGIAdapter1> adapter;
        DXGI_ADAPTER_DESC1 desc{};
        for (UINT i = 0;; ++i) {
            check(factory->EnumAdapters1(i, adapter.ReleaseAndGetAddressOf()), "enumerate Kosm");
            check(adapter->GetDesc1(&desc), "system GetDesc1");
            if (desc.VendorId == 0x1af4 && desc.DeviceId == 0x10f1 && !(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE)) break;
        }
        check(D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr, 0, nullptr, 0,
            D3D11_SDK_VERSION, &system, nullptr, nullptr), "system D3D11 hardware");
        for (auto name : {SHARE_UMD, SHARE_WINEMETAL, SHARE_DXGI, SHARE_D3D11}) {
            WCHAR path[MAX_PATH]{};
            HMODULE module = GetModuleHandleW(name);
            require(module && GetModuleFileNameW(module, path, MAX_PATH), "installed module");
            printf("pid=%lu %ls\n", GetCurrentProcessId(), path);
        }
        auto create = reinterpret_cast<decltype(&D3D11CreateDevice)>(
            GetProcAddress(GetModuleHandleW(SHARE_D3D11), "D3D11CreateDevice"));
        require(create != nullptr, "DXMT entry");
        ComPtr<ID3D11Device> inner;
        ComPtr<ID3D11DeviceContext> immediate;
        check(create(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, 0, nullptr, 0,
            D3D11_SDK_VERSION, &inner, nullptr, &immediate), "installed DXMT D3D11");
        check(inner.As(&device), "ID3D11Device5");
        check(immediate.As(&context), "ID3D11DeviceContext4");
        ComPtr<IDXGIDevice> dxgi;
        ComPtr<IDXGIAdapter> dxmtAdapter;
        DXGI_ADAPTER_DESC innerDesc{};
        check(inner.As(&dxgi), "IDXGIDevice");
        check(dxgi->GetAdapter(&dxmtAdapter), "inner adapter");
        check(dxmtAdapter->GetDesc(&innerDesc), "inner GetDesc");
        luid = desc.AdapterLuid;
        HMODULE gdi = GetModuleHandleW(L"gdi32.dll");
        auto open = reinterpret_cast<LONG (WINAPI *)(OpenAdapter*)>(GetProcAddress(gdi, "D3DKMTOpenAdapterFromLuid"));
        auto close = reinterpret_cast<LONG (WINAPI *)(CloseAdapter*)>(GetProcAddress(gdi, "D3DKMTCloseAdapter"));
        require(open && close, "gdi thunks");
        OpenAdapter req{innerDesc.AdapterLuid, 0};
        LONG status = open(&req);
        printf("pid=%lu physical=%08lx:%08lx DXMT=%08lx:%08lx open=%08lx handle=%08x\n",
            GetCurrentProcessId(), luid.HighPart, luid.LowPart, req.luid.HighPart, req.luid.LowPart, status, req.adapter);
        matched = status >= 0 && req.adapter && !memcmp(&luid, &req.luid, sizeof(luid));
        if (status >= 0) { CloseAdapter c{req.adapter}; require(close(&c) >= 0, "KMT close"); }
    }
    void clear(ID3D11Texture2D *t, bool green) {
        ComPtr<ID3D11RenderTargetView> view;
        check(device->CreateRenderTargetView(t, nullptr, &view), "RTV");
        float color[] = {0, green ? 1.f : 0.f, green ? 0.f : 1.f, 1};
        context->ClearRenderTargetView(view.Get(), color);
    }
    void verify(ID3D11Texture2D *t, uint32_t expected, HANDLE submitted = nullptr) {
        D3D11_TEXTURE2D_DESC desc{};
        t->GetDesc(&desc);
        require(desc.Width == width && desc.Height == height, "shared dimensions");
        desc.Usage = D3D11_USAGE_STAGING;
        desc.MiscFlags = desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        ComPtr<ID3D11Texture2D> staging;
        check(device->CreateTexture2D(&desc, nullptr, &staging), "staging texture");
        context->CopyResource(staging.Get(), t);
        if (submitted) {
            context->Flush();
            require(SetEvent(submitted), "consumer copy queued behind fence");
        }
        D3D11_MAPPED_SUBRESOURCE map{};
        check(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &map), "map GPU copy");
        UINT wrong = 0;
        for (UINT y = 0; y < height; ++y) {
            auto row = reinterpret_cast<const uint32_t*>(static_cast<const BYTE*>(map.pData) + y * map.RowPitch);
            for (UINT x = 0; x < width; ++x) wrong += row[x] != expected;
        }
        context->Unmap(staging.Get(), 0);
        printf("pid=%lu color=%08x mismatches=%u/%u\n", GetCurrentProcessId(), expected, wrong, width * height);
        require(!wrong, "GPU readback");
    }
};

static HANDLE parse(const wchar_t *s) { return reinterpret_cast<HANDLE>((uintptr_t)wcstoull(s, nullptr, 16)); }
static void waitfor(HANDLE h, DWORD ms, DWORD result, const char *what) {
    DWORD got = WaitForSingleObject(h, ms);
    printf("%s ms=%lu result=%lu\n", what, ms, got);
    require(got == result, what);
}
int wmain(int argc, wchar_t **argv) {
    setvbuf(stdout, nullptr, _IONBF, 0);
    Device d;
    ComPtr<ID3D11Texture2D> t;
    ComPtr<ID3D11Fence> f;
    bool nt = argc >= 2 && !wcscmp(argv[1], L"nt");
    if (argc == 6) {
        require(d.matched, "consumer adapter LUID");
        auto expectedLuid = wcstoull(argv[5], nullptr, 16);
        require(!memcmp(&expectedLuid, &d.luid, sizeof(d.luid)), "same physical adapter");
        if (nt) check(d.device->OpenSharedResource1(parse(argv[2]), IID_PPV_ARGS(&t)), "OpenSharedResource1");
        else check(d.device->OpenSharedResource(parse(argv[2]), IID_PPV_ARGS(&t)), "OpenSharedResource");
        check(d.device->OpenSharedFence(parse(argv[3]), IID_PPV_ARGS(&f)), "OpenSharedFence");
        HANDLE event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        require(event != nullptr, "completion event");
        check(f->SetEventOnCompletion(1, event), "completion registration");
        waitfor(event, 150, WAIT_TIMEOUT, "unsignaled fence");
        check(d.context->Wait(f.Get(), 1), "consumer queue wait");
        d.verify(t.Get(), 0xff00ff00, parse(argv[4]));
        waitfor(event, 5000, WAIT_OBJECT_0, "shared fence reached 1");
        d.clear(t.Get(), false);
        check(d.context->Signal(f.Get(), 2), "consumer queue signal");
        d.context->Flush();
        check(f->SetEventOnCompletion(2, event), "consumer completion");
        waitfor(event, 5000, WAIT_OBJECT_0, "shared fence reached 2");
        CloseHandle(event);
        return 0;
    }
    require(argc == 1 || (nt && argc == 2), "argument count");
    D3D11_TEXTURE2D_DESC desc{};
    desc.Width = width; desc.Height = height; desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED | (nt ? D3D11_RESOURCE_MISC_SHARED_NTHANDLE : 0);
    HRESULT textureHr = d.device->CreateTexture2D(&desc, nullptr, &t);
    printf("CreateTexture2D(SHARED)=%08lx\n", textureHr);
    HRESULT fenceHr = d.device->CreateFence(0, D3D11_FENCE_FLAG_SHARED, IID_PPV_ARGS(&f));
    printf("CreateFence(SHARED)=%08lx\n", fenceHr);
    check(textureHr, "producer texture"); check(fenceHr, "producer fence");
    require(d.matched, "producer LUID");
    ComPtr<IDXGIResource> resource;
    check(t.As(&resource), "IDXGIResource");
    HANDLE tex = nullptr, fence = nullptr;
    if (nt) {
        ComPtr<IDXGIResource1> r1;
        check(t.As(&r1), "IDXGIResource1");
        SECURITY_ATTRIBUTES attr{sizeof(attr), nullptr, TRUE};
        check(r1->CreateSharedHandle(&attr, DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE, nullptr, &tex), "NT texture share handle");
    } else check(resource->GetSharedHandle(&tex), "legacy texture share handle");
    check(f->CreateSharedHandle(nullptr, GENERIC_ALL, nullptr, &fence), "fence share handle");
    require(SetHandleInformation(fence, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT), "inherit shared fence");
    SECURITY_ATTRIBUTES sa{sizeof(sa), nullptr, TRUE};
    HANDLE ready = CreateEventW(&sa, TRUE, FALSE, nullptr);
    require(ready != nullptr, "ready event");
    WCHAR exe[MAX_PATH], cmd[2 * MAX_PATH];
    require(GetModuleFileNameW(nullptr, exe, MAX_PATH) != 0, "executable");
    uint64_t luid;
    memcpy(&luid, &d.luid, sizeof(luid));
    swprintf(cmd, 2 * MAX_PATH, L"\"%ls\" %ls %llx %llx %llx %llx", exe, nt ? L"nt" : L"legacy", (unsigned long long)(uintptr_t)tex,
        (unsigned long long)(uintptr_t)fence, (unsigned long long)(uintptr_t)ready, (unsigned long long)luid);
    STARTUPINFOW si{sizeof(si)};
    PROCESS_INFORMATION pi{};
    require(CreateProcessW(exe, cmd, nullptr, nullptr, TRUE, 0, nullptr, nullptr, &si, &pi), "start consumer");
    HANDLE startup[]{ready, pi.hProcess};
    require(WaitForMultipleObjects(2, startup, FALSE, 10000) == WAIT_OBJECT_0, "consumer ready before exit");
    d.clear(t.Get(), true);
    check(d.context->Signal(f.Get(), 1), "producer queue signal");
    d.context->Flush();
    waitfor(pi.hProcess, 12000, WAIT_OBJECT_0, "consumer exit");
    DWORD code;
    require(GetExitCodeProcess(pi.hProcess, &code) && code == 0, "consumer result");
    check(d.context->Wait(f.Get(), 2), "producer queue wait");
    d.verify(t.Get(), 0xffff0000);
    require(f->GetCompletedValue() == 2, "shared completed value");
    if (nt) CloseHandle(tex);
    CloseHandle(pi.hThread); CloseHandle(pi.hProcess); CloseHandle(ready); CloseHandle(fence);
    return 0;
}
