// SPDX-License-Identifier: LGPL-2.1-or-later
// Included by d3d11_texture_device.cpp after DeviceTexture is defined.
#include "ruxnwddm_umd.h"

extern "C" __declspec(dllimport) BOOL WINAPI RuxnSurfaceNext(UINT, UINT);
extern "C" __declspec(dllimport) BOOL WINAPI RuxnSurfaceImportNext(UINT64, UINT, UINT);
extern "C" __declspec(dllimport) UINT64 WINAPI RuxnSurfaceToken();

struct SharedTextureDescription {
  UINT magic = RUXNWDDM_UMD_MAGIC;
  D3D11_TEXTURE2D_DESC1 desc{};
};

static bool supportedSharedTexture(const D3D11_TEXTURE2D_DESC1 &desc) {
  return desc.MipLevels == 1 && desc.ArraySize == 1 && desc.SampleDesc.Count == 1 &&
         desc.Usage == D3D11_USAGE_DEFAULT && !desc.CPUAccessFlags &&
         !(desc.MiscFlags & (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX | D3D11_RESOURCE_MISC_TEXTURECUBE));
}

// VidMm keeps the surface alive by its token for the lifetime of the allocation.
// Each opener gets its own device-local resource and Kosm texture view.
static HRESULT createSharedTexture(MTLD3D11Device *device, const D3D11_TEXTURE2D_DESC1 &desc,
                                   UINT64 token, D3DKMT_HANDLE &local, D3DKMT_HANDLE &global) {
  SharedTextureDescription runtime{RUXNWDDM_UMD_MAGIC, desc};
  ruxnwddm_alloc_info driver{};
  driver.magic = RUXNWDDM_UMD_MAGIC;
  driver.kind = RUXNWDDM_ALLOC_TEXTURE;
  driver.flags = RUXNWDDM_ALLOC_SHARED | RUXNWDDM_ALLOC_SURFACE;
  driver.width = desc.Width;
  driver.height = desc.Height;
  driver.format = desc.Format;
  bool singleByte = desc.Format == DXGI_FORMAT_A8_UNORM || desc.Format == DXGI_FORMAT_R8_UNORM;
  UINT bpp = desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT ? 8 : 4;
  driver.pitch = singleByte ? RUXNWDDM_SURFACE_WIDTH_ONE_BYTE(desc.Width) * 4 : RUXNWDDM_SURFACE_WIDTH(desc.Width) * bpp;
  driver.size = UINT64(driver.pitch) * desc.Height;
  driver.surface_token = token;
  D3DDDI_ALLOCATIONINFO2 ai{};
  ai.pPrivateDriverData = &driver;
  ai.PrivateDriverDataSize = sizeof(driver);
  D3DKMT_CREATEALLOCATION req{};
  req.hDevice = device->GetLocalD3DKMT();
  req.pAllocationInfo2 = &ai;
  req.NumAllocations = 1;
  req.pPrivateRuntimeData = &runtime;
  req.PrivateRuntimeDataSize = sizeof(runtime);
  req.Flags.CreateResource = req.Flags.CreateShared = 1;
  req.Flags.NtSecuritySharing = !!(desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_NTHANDLE);
  NTSTATUS status = D3DKMTCreateAllocation2(&req);
  if (status < 0) {
    ERR("D3D11 shared surface allocation failed: ", str::format(std::hex, UINT(status)));
    return E_FAIL;
  }
  local = req.hResource;
  global = req.hGlobalShare;
  return S_OK;
}

template<bool nt>
static HRESULT openSharedTexture(MTLD3D11Device *device, HANDLE handle, REFIID iid, void **out) {
  InitReturnPtr(out);
  if (!handle) return E_INVALIDARG;
  if (!out) return S_FALSE;
  using Query = std::conditional_t<nt, D3DKMT_QUERYRESOURCEINFOFROMNTHANDLE, D3DKMT_QUERYRESOURCEINFO>;
  using Open = std::conditional_t<nt, D3DKMT_OPENRESOURCEFROMNTHANDLE, D3DKMT_OPENRESOURCE>;
  Query query{};
  Open open{};
  query.hDevice = open.hDevice = device->GetLocalD3DKMT();
  NTSTATUS status;
  if constexpr (nt) {
    query.hNtHandle = open.hNtHandle = handle;
    status = D3DKMTQueryResourceInfoFromNtHandle(&query);
  } else {
    query.hGlobalShare = open.hGlobalShare = UINT(reinterpret_cast<uintptr_t>(handle));
    status = D3DKMTQueryResourceInfo(&query);
  }
  if (status < 0 || query.NumAllocations != 1 || query.ResourcePrivateDriverDataSize ||
      query.PrivateRuntimeDataSize != sizeof(SharedTextureDescription) ||
      query.TotalPrivateDriverDataSize != sizeof(ruxnwddm_alloc_info))
    return E_INVALIDARG;

  SharedTextureDescription runtime{};
  ruxnwddm_alloc_info driver{};
  D3DDDI_OPENALLOCATIONINFO2 ai{};
  open.NumAllocations = 1;
  open.pOpenAllocationInfo2 = &ai;
  open.pPrivateRuntimeData = &runtime;
  open.PrivateRuntimeDataSize = sizeof(runtime);
  open.pTotalPrivateDriverDataBuffer = &driver;
  open.TotalPrivateDriverDataBufferSize = sizeof(driver);
  if constexpr (nt) status = D3DKMTOpenResourceFromNtHandle(&open);
  else status = D3DKMTOpenResource2(&open);
  if (status < 0) return E_INVALIDARG;
  if constexpr (nt) {
    if (open.hKeyedMutex) {
      D3DKMT_DESTROYKEYEDMUTEX destroy{open.hKeyedMutex};
      D3DKMTDestroyKeyedMutex(&destroy);
    }
    if (open.hSyncObject) {
      D3DKMT_DESTROYSYNCHRONIZATIONOBJECT destroy{open.hSyncObject};
      D3DKMTDestroySynchronizationObject(&destroy);
    }
  }
  auto &desc = runtime.desc;
  D3D11_TEXTURE2D_DESC1 finalDesc{};
  WMTTextureInfo info{};
  if (runtime.magic == RUXNWDDM_UMD_MAGIC && driver.magic == RUXNWDDM_UMD_MAGIC &&
      driver.surface_token && driver.width == desc.Width && driver.height == desc.Height &&
      driver.format == UINT(desc.Format) && supportedSharedTexture(desc) &&
      SUCCEEDED(CreateMTLTextureDescriptor(device, &desc, &finalDesc, &info)) &&
      RuxnSurfaceImportNext(driver.surface_token, desc.Width, desc.Height)) {
    Rc<Texture> texture = new Texture(info, device->GetMTLDevice());
    Flags<TextureAllocationFlag> flags;
    flags.set(TextureAllocationFlag::GpuPrivate);
    auto allocation = texture->allocate(flags);
    if (RuxnSurfaceToken() == driver.surface_token && allocation && allocation->texture()) {
      texture->rename(std::move(allocation));
      Com<DeviceTexture<tag_texture_2d>> resource = new DeviceTexture<tag_texture_2d>(
          &finalDesc, std::move(texture), open.hResource, nt ? 0u : UINT(reinterpret_cast<uintptr_t>(handle)), {}, device);
      return resource->QueryInterface(iid, out);
    }
  }
  D3DKMT_DESTROYALLOCATION destroy{open.hDevice, open.hResource, nullptr, 0};
  D3DKMTDestroyAllocation(&destroy);
  return E_INVALIDARG;
}
